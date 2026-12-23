// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! oj's dev server as a static library, for an app that embeds it: a phone
//! app that shows a project in a WebView and serves it from inside the app,
//! over the loopback interface. The C ABI below is what the app links
//! (`include/oj_mobile.h` declares it); the Rust API behind it is
//! [`server`] and [`archive`].
//!
//! One server per process. The app unpacks the workspace it was handed
//! (`oj_mobile_unpack`), starts the server on it (`oj_mobile_start`), points
//! its WebView at `http://127.0.0.1:<port>/`, and tells the server of the
//! files it writes afterwards (`oj_mobile_files_changed`): on a phone the
//! edits come over the network, not from an editor the watcher sees, and the
//! app knows what it wrote. A restart the server asks for (a config file
//! changed) is a stop and a start in this process, on the same port.
//!
//! Every entry point catches a panic and reports it as an error: an app
//! survives what `oj dev` would have exited on. Strings in are UTF-8 and NUL
//! terminated; strings out are the caller's to free with `oj_mobile_free`.
//! A negative return is an error, and `oj_mobile_last_error` names it.

pub mod archive;
pub mod server;

use std::cell::RefCell;
use std::ffi::{c_char, CStr, CString};
use std::path::Path;

thread_local! {
    // errno's shape: the error of the last call made on this thread, so a
    // host polling the status on one thread never reads another's failure.
    static LAST_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn set_error(message: Option<String>) {
    LAST_ERROR.with(|slot| *slot.borrow_mut() = message);
}

/// Runs `f`, turning a panic or an error into -1 with the message kept for
/// `oj_mobile_last_error`; a call that succeeds clears the last error.
fn guarded(f: impl FnOnce() -> anyhow::Result<i32>) -> i32 {
    // The supervisor keeps its own state consistent under a panic (a boot
    // panics on its own thread and fails that start); the closures here
    // only write locals of their entry point.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(Ok(value)) => {
            set_error(None);
            value
        }
        Ok(Err(err)) => {
            set_error(Some(format!("{err:#}")));
            -1
        }
        Err(panic) => {
            let message = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".to_string());
            set_error(Some(format!("oj panicked: {message}")));
            -1
        }
    }
}

/// # Safety
/// `ptr` is null or a NUL-terminated string that outlives the call.
unsafe fn text<'a>(ptr: *const c_char, what: &str) -> anyhow::Result<&'a str> {
    if ptr.is_null() {
        anyhow::bail!("{what} is null");
    }
    // SAFETY: the caller promises a NUL-terminated string.
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| anyhow::anyhow!("{what} is not UTF-8"))
}

fn into_c(text: String) -> *mut c_char {
    match CString::new(text) {
        Ok(c) => c.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// The library's version, oj's; a static string, never freed.
#[no_mangle]
pub extern "C" fn oj_mobile_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr() as *const c_char
}

/// Starts the dev server on `root` and returns the port it listens on, or
/// -1. `port` 0 takes the config's port, then 5199, moving up while busy.
/// `options_json` may be null or a JSON object: `host`, `mode`, `lazy`,
/// `sourceTags`. Only one server runs at a time.
///
/// # Safety
/// `root` and `options_json` are null or NUL-terminated strings.
#[no_mangle]
pub unsafe extern "C" fn oj_mobile_start(
    root: *const c_char,
    port: u16,
    options_json: *const c_char,
) -> i32 {
    guarded(|| {
        // SAFETY: forwarded from the caller's promise.
        let root = unsafe { text(root, "root") }?;
        let mut options: server::StartOptions = if options_json.is_null() {
            Default::default()
        } else {
            // SAFETY: as above.
            serde_json::from_str(unsafe { text(options_json, "options") }?)
                .map_err(|e| anyhow::anyhow!("options: {e}"))?
        };
        if port != 0 {
            options.port = port;
        }
        let port = server::start(Path::new(root), options)?;
        Ok(i32::from(port))
    })
}

/// Stops the server, if one runs; 0 once it is gone.
#[no_mangle]
pub extern "C" fn oj_mobile_stop() -> i32 {
    guarded(|| server::stop().map(|()| 0))
}

/// The server's status as a JSON object (see [`server::status`]), freed
/// with `oj_mobile_free`.
#[no_mangle]
pub extern "C" fn oj_mobile_status() -> *mut c_char {
    let mut out = std::ptr::null_mut();
    guarded(|| {
        out = into_c(server::status().to_string());
        Ok(0)
    });
    out
}

/// Tells the running server of files the app changed itself:
/// `{"created":[...],"modified":[...],"removed":[...]}`, paths absolute or
/// relative to the root. 0 once they are queued.
///
/// # Safety
/// `changes_json` is a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn oj_mobile_files_changed(changes_json: *const c_char) -> i32 {
    guarded(|| {
        // SAFETY: forwarded from the caller's promise.
        let json = unsafe { text(changes_json, "changes") }?;
        #[derive(serde::Deserialize, Default)]
        #[serde(default)]
        struct Changes {
            created: Vec<std::path::PathBuf>,
            modified: Vec<std::path::PathBuf>,
            removed: Vec<std::path::PathBuf>,
        }
        let changes: Changes =
            serde_json::from_str(json).map_err(|e| anyhow::anyhow!("changes: {e}"))?;
        server::files_changed(&server::FileChanges {
            created: changes.created,
            modified: changes.modified,
            removed: changes.removed,
        })?;
        Ok(0)
    })
}

/// Unpacks a tar archive, gzip-compressed or plain, under `dest`, which is
/// created when missing; entries that would land outside it are left out.
/// The number of entries written, or -1.
///
/// # Safety
/// `archive` and `dest` are NUL-terminated strings.
#[no_mangle]
pub unsafe extern "C" fn oj_mobile_unpack(archive: *const c_char, dest: *const c_char) -> i32 {
    guarded(|| {
        // SAFETY: forwarded from the caller's promise.
        let archive = unsafe { text(archive, "archive") }?;
        // SAFETY: as above.
        let dest = unsafe { text(dest, "dest") }?;
        let done = archive::unpack(Path::new(archive), Path::new(dest))?;
        Ok(i32::try_from(done.entries).unwrap_or(i32::MAX))
    })
}

/// The last error of a call made on this thread, freed with
/// `oj_mobile_free`; null when that call succeeded or none was made.
#[no_mangle]
pub extern "C" fn oj_mobile_last_error() -> *mut c_char {
    LAST_ERROR.with(|slot| match slot.borrow().as_ref() {
        Some(message) => into_c(message.clone()),
        None => std::ptr::null_mut(),
    })
}

/// Frees a string this library returned.
///
/// # Safety
/// `s` is null or a string returned by this library, freed once.
#[no_mangle]
pub unsafe extern "C" fn oj_mobile_free(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: the caller promises a string from `into_c`.
        drop(unsafe { CString::from_raw(s) });
    }
}
