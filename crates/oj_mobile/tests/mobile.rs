// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The C ABI, driven as an app drives it: unpack a workspace, start the
//! server, read pages, tell it of an edit, let a config change restart it in
//! process, stop it. One server runs per process, so the lifecycle is one
//! test; the archive's own rules have their own.

use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use oj_mobile::{
    oj_mobile_files_changed, oj_mobile_free, oj_mobile_last_error, oj_mobile_start,
    oj_mobile_status, oj_mobile_stop, oj_mobile_unpack, oj_mobile_version,
};

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}

fn last_error() -> String {
    let ptr = oj_mobile_last_error();
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: a string the library returned, freed once below.
    let text = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { oj_mobile_free(ptr) };
    text
}

fn status() -> serde_json::Value {
    let ptr = oj_mobile_status();
    assert!(!ptr.is_null(), "status is null: {}", last_error());
    // SAFETY: a string the library returned, freed once below.
    let text = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { oj_mobile_free(ptr) };
    serde_json::from_str(&text).unwrap()
}

/// A plain HTTP/1.1 GET over a socket: the status and the body as text (a
/// chunked body keeps its chunk sizes; the assertions only look for text).
fn get(port: u16, path: &str) -> (u16, String) {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A tar.gz of `entries` (path, body); a path ending in `/` is a directory,
/// a `-> target` suffix makes a symlink.
fn tar_gz(entries: &[(&str, &str)]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for (path, body) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_mtime(1_700_000_000);
        if let Some((link, target)) = path.split_once(" -> ") {
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            header.set_cksum();
            tar.append_link(&mut header, link, target).unwrap();
        } else if let Some(dir) = path.strip_suffix('/') {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, dir, std::io::empty()).unwrap();
        } else if path.starts_with("../") {
            // The builder refuses to write such a path; an archive from
            // elsewhere may carry one, so it goes in as raw header bytes.
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            let name = &mut header.as_gnu_mut().unwrap().name;
            name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_cksum();
            tar.append(&header, body.as_bytes()).unwrap();
        } else {
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, path, body.as_bytes()).unwrap();
        }
    }
    tar.into_inner().unwrap().finish().unwrap()
}

#[test]
fn the_version_is_ojs() {
    // SAFETY: a static string.
    let version = unsafe { CStr::from_ptr(oj_mobile_version()) }
        .to_str()
        .unwrap();
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
}

#[test]
fn an_archive_unpacks_inside_its_destination_and_nowhere_else() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = tmp.path().join("ws.tar.gz");
    std::fs::write(
        &archive,
        tar_gz(&[
            ("app/", ""),
            ("app/index.html", "<p>hi</p>"),
            ("app/node_modules/.bin/", ""),
            ("app/node_modules/.bin/tool -> ../pkg/tool.js", ""),
            ("app/node_modules/pkg/tool.js", "ok"),
            ("../escape.txt", "no"),
            ("app/outside -> ../../etc", ""),
        ]),
    )
    .unwrap();
    let dest = tmp.path().join("dest");
    let written = unsafe {
        oj_mobile_unpack(
            c(archive.to_str().unwrap()).as_ptr(),
            c(dest.to_str().unwrap()).as_ptr(),
        )
    };
    assert_eq!(written, 5, "{}", last_error());
    assert_eq!(
        std::fs::read_to_string(dest.join("app/index.html")).unwrap(),
        "<p>hi</p>"
    );
    assert_eq!(
        std::fs::read_link(dest.join("app/node_modules/.bin/tool")).unwrap(),
        Path::new("../pkg/tool.js")
    );
    assert!(!tmp.path().join("escape.txt").exists());
    assert!(!dest.join("app/outside").exists());
    assert!(std::fs::symlink_metadata(dest.join("app/outside")).is_err());
}

#[test]
fn a_plain_tar_unpacks_too_and_a_missing_archive_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(2);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, "a.txt", "ok".as_bytes())
        .unwrap();
    let archive = tmp.path().join("ws.tar");
    std::fs::write(&archive, tar.into_inner().unwrap()).unwrap();
    let dest = tmp.path().join("dest");
    let written = unsafe {
        oj_mobile_unpack(
            c(archive.to_str().unwrap()).as_ptr(),
            c(dest.to_str().unwrap()).as_ptr(),
        )
    };
    assert_eq!(written, 1, "{}", last_error());
    assert_eq!(std::fs::read_to_string(dest.join("a.txt")).unwrap(), "ok");

    let missing = tmp.path().join("none.tar.gz");
    let code = unsafe {
        oj_mobile_unpack(
            c(missing.to_str().unwrap()).as_ptr(),
            c(dest.to_str().unwrap()).as_ptr(),
        )
    };
    assert_eq!(code, -1);
    assert!(last_error().contains("cannot open"), "{}", last_error());
}

#[test]
fn the_server_lifecycle_an_app_drives() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = tmp.path().join("ws.tar.gz");
    std::fs::write(
        &archive,
        tar_gz(&[
            ("app/", ""),
            (
                "app/index.html",
                "<!doctype html><div id=app></div><script type=\"module\" src=\"/src/main.ts\"></script>",
            ),
            ("app/src/", ""),
            (
                "app/src/main.ts",
                "const greeting: string = 'hello from the archive';\ndocument.querySelector('#app')!.textContent = greeting;\n",
            ),
            ("app/.env", "VITE_GREETING=one\n"),
        ]),
    )
    .unwrap();
    let dest = tmp.path().join("ws");
    let written = unsafe {
        oj_mobile_unpack(
            c(archive.to_str().unwrap()).as_ptr(),
            c(dest.to_str().unwrap()).as_ptr(),
        )
    };
    assert!(written > 0, "{}", last_error());
    let root = dest.join("app");
    let root_c = c(root.to_str().unwrap());

    assert_eq!(status()["state"], "stopped");
    // Nothing runs: a change can go nowhere.
    assert_eq!(
        unsafe { oj_mobile_files_changed(c(r#"{"modified":["src/main.ts"]}"#).as_ptr()) },
        -1
    );
    assert!(
        last_error().contains("no server is running"),
        "{}",
        last_error()
    );

    let port = unsafe { oj_mobile_start(root_c.as_ptr(), 0, c(r#"{"lazy":true}"#).as_ptr()) };
    assert!(port > 0, "start failed: {}", last_error());
    let port = port as u16;
    let st = status();
    assert_eq!(st["state"], "running", "{st}");
    assert_eq!(st["port"], port, "{st}");
    assert_eq!(st["generation"], 1, "{st}");

    // A second start is refused while one runs; the first keeps serving.
    assert_eq!(
        unsafe { oj_mobile_start(root_c.as_ptr(), 0, std::ptr::null()) },
        -1
    );
    assert!(last_error().contains("already running"), "{}", last_error());

    let (code, page) = get(port, "/");
    assert_eq!(code, 200, "{page}");
    assert!(page.contains("/src/main.ts"), "{page}");
    let (code, module) = get(port, "/src/main.ts");
    assert_eq!(code, 200, "{module}");
    assert!(module.contains("hello from the archive"), "{module}");
    assert!(
        !module.contains(": string"),
        "TypeScript stripped: {module}"
    );

    // The app writes an edit it received and tells the server: the module
    // serves the new text.
    std::fs::write(
        root.join("src/main.ts"),
        "document.querySelector('#app')!.textContent = 'edited on the phone';\n",
    )
    .unwrap();
    assert_eq!(
        unsafe { oj_mobile_files_changed(c(r#"{"modified":["src/main.ts"]}"#).as_ptr()) },
        0,
        "{}",
        last_error()
    );
    wait_until("the edited module", || {
        get(port, "/src/main.ts").1.contains("edited on the phone")
    });

    // A file the app creates resolves once told of.
    std::fs::write(
        root.join("src/extra.ts"),
        "export const extra = 'new file';\n",
    )
    .unwrap();
    assert_eq!(
        unsafe { oj_mobile_files_changed(c(r#"{"created":["src/extra.ts"]}"#).as_ptr()) },
        0,
        "{}",
        last_error()
    );
    wait_until("the created module", || {
        let (code, body) = get(port, "/src/extra.ts");
        code == 200 && body.contains("new file")
    });

    // A config file change restarts the server in this process, on the same
    // port: `oj dev` would exec itself, which an app cannot. The platform's
    // watcher may see the write first and start the restart before the app
    // tells the server; the telling is then taken as done, and the new
    // server may be told once more and restart again.
    std::fs::write(root.join(".env"), "VITE_GREETING=two\n").unwrap();
    assert_eq!(
        unsafe { oj_mobile_files_changed(c(r#"{"modified":[".env"]}"#).as_ptr()) },
        0,
        "{}",
        last_error()
    );
    wait_until("the restart", || {
        let st = status();
        st["state"] == "running" && st["generation"].as_u64().unwrap_or(0) >= 2
    });
    let st = status();
    assert_eq!(st["port"], port, "{st}");
    assert!(
        st["restartReason"].as_str().unwrap_or("").contains(".env"),
        "{st}"
    );
    let (code, page) = get(port, "/");
    assert_eq!(code, 200, "{page}");

    assert_eq!(oj_mobile_stop(), 0, "{}", last_error());
    assert_eq!(status()["state"], "stopped");
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    // Stopping again is nothing.
    assert_eq!(oj_mobile_stop(), 0);

    // A start on a root that is not there fails and says so.
    let gone = c(tmp.path().join("nowhere").to_str().unwrap());
    assert_eq!(
        unsafe { oj_mobile_start(gone.as_ptr(), 0, std::ptr::null()) },
        -1
    );
    assert!(
        last_error().contains("app root not found"),
        "{}",
        last_error()
    );
    let st = status();
    assert_eq!(st["state"], "failed", "{st}");
    assert!(
        st["error"].as_str().unwrap().contains("app root not found"),
        "{st}"
    );

    // Malformed input never reaches the server.
    assert_eq!(
        unsafe { oj_mobile_start(std::ptr::null(), 0, std::ptr::null()) },
        -1
    );
    assert!(last_error().contains("root is null"), "{}", last_error());
    assert_eq!(
        unsafe { oj_mobile_start(root_c.as_ptr(), 0, c("{not json").as_ptr()) },
        -1
    );
    assert!(last_error().starts_with("options:"), "{}", last_error());
    assert_eq!(
        unsafe { oj_mobile_files_changed(c("\"nope\"").as_ptr()) },
        -1
    );
    assert!(last_error().starts_with("changes:"), "{}", last_error());
}
