//! The dev server's terminal output: one banner shape and one line shape.
//!
//! Every line a running server prints is `HH:MM:SS [oj] (scope) message`,
//! Vite's line with the scope where Vite names the environment: the time
//! dim, `[oj]` bold in oj's blue, yellow for a warning and red for an error,
//! the scope dim. The text is the same when stdout is not a terminal or
//! `NO_COLOR` is set; only the escapes go. The banner is Vite's too: the
//! `oj` cell, the version, the mode, `ready in`, then the `➜  Local:` block.

use oj_env::log::styled_stdout as styled;
pub use oj_env::log::{emit, line_text, took, truncated_list, Level};
pub use oj_env::{log_error, log_info, log_warn};

const BLUE: &str = "\x1b[1;38;2;42;51;212m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";

#[inline]
pub fn cobalt(s: &str) -> String {
    if styled() {
        format!("{BLUE}{s}{RESET}")
    } else {
        s.to_string()
    }
}

#[inline]
pub fn cell(s: &str) -> String {
    if styled() {
        format!("\x1b[48;2;255;255;255m{BLUE} {s} {RESET}")
    } else {
        s.to_string()
    }
}

#[inline]
pub fn oj_brand() -> String {
    cell("oj")
}

pub fn link(url: &str, text: &str) -> String {
    if styled() {
        format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\")
    } else {
        text.to_string()
    }
}

/// The banner once a server listens: a blank line, `oj v<version>`, the mode
/// (`tanstack start`, `preview`), `ready in`, a blank line, then the URL and
/// the other facts aligned under Vite's arrow.
pub fn banner(mode: Option<&str>, ready_in: Option<std::time::Duration>, facts: &[(&str, String)]) {
    let version = env!("CARGO_PKG_VERSION");
    let mut head = format!("  {} v{version}", oj_brand());
    if let Some(mode) = mode {
        head.push_str(&format!("  {mode}"));
    }
    if let Some(d) = ready_in {
        let took = took(d);
        if styled() {
            head.push_str(&format!("  {DIM}ready in{RESET} {BOLD}{took}{RESET}"));
        } else {
            head.push_str(&format!("  ready in {took}"));
        }
    }
    println!();
    println!("{head}");
    println!();
    for (label, value) in facts {
        let label = format!("{label}:");
        if styled() {
            println!("  \x1b[32m➜{RESET}  {BOLD}{label:<9}{RESET}{value}");
        } else {
            println!("  ➜  {label:<9}{value}");
        }
    }
}

/// The `Local:` fact of a banner: the URL, a link and in oj's color on a terminal.
pub fn local_url(url: &str) -> (&'static str, String) {
    ("Local", link(url, &cobalt(url)))
}

/// When this process started, for the banner's `ready in`.
pub fn boot_started() -> std::time::Instant {
    static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *STARTED.get_or_init(std::time::Instant::now)
}
pub fn boot_phase(label: &str) {
    if !oj_env::get().knobs.boot_phases {
        return;
    }
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    eprintln!("[oj-phase] {ms} {label}");
}

/// Vite's `server.open`: launch the browser once bound. `BROWSER=none` disables,
/// any other `BROWSER` value names the command (the `open` package's convention).
pub fn open_browser(url: &str) {
    let browser = oj_env::get().knobs.browser.clone();
    if browser.as_deref() == Some("none") {
        return;
    }
    let mut cmd = match browser {
        Some(b) => std::process::Command::new(b),
        None if cfg!(target_os = "macos") => std::process::Command::new("open"),
        None if cfg!(target_os = "windows") => {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "start", ""]);
            c
        }
        None => std::process::Command::new("xdg-open"),
    };
    cmd.arg(url)
        // The launcher takes a URL, not a path, and the process cwd may be a
        // since-deleted app root (host boot chdir), which fails the spawn.
        .current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Err(err) = cmd.spawn() {
        crate::log_error!("", "could not open the browser: {err}");
    }
}

/// A `lovable:boot-progress` custom HMR frame (editor boot narration).
/// ssrModules + clientModules must be non-negative ints or the editor drops the frame.
pub fn boot_progress_frame(
    ssr_modules: usize,
    client_modules: usize,
    client_idle_ms: Option<u64>,
) -> String {
    serde_json::json!({
        "type": "custom",
        "event": "lovable:boot-progress",
        "data": {
            "ssrModules": ssr_modules,
            "clientModules": client_modules,
            "ssrIdleMs": serde_json::Value::Null,
            "clientIdleMs": client_idle_ms,
            "buildError": serde_json::Value::Null,
        },
    })
    .to_string()
}

/// The editor's `lovable:update-progress` narration as state: the newest
/// batch's latest frame. A socket whose receiver lagged hears it once the
/// frames it kept are through, so the editor's view converges on the
/// server's whatever frames the lag dropped; told the edges alone, a client
/// whose socket skipped a done frame kept its "Applying changes" pill up
/// until that socket reconnected. A batch whose rebundle never finishes ends
/// when the editor gate lets its hold go ([`UpdateProgress::hold_let_go`]).
#[derive(Default)]
pub struct UpdateProgress {
    latest: std::sync::Mutex<Option<Latest>>,
}

struct Latest {
    batch: u64,
    trigger: String,
    done: bool,
    frame: String,
}

impl UpdateProgress {
    /// The frame for `batch`, recorded as the state unless a newer batch's
    /// frame is: the worker's done for a run that a later edit superseded
    /// lands after that edit's own open frame.
    pub fn frame(
        &self,
        batch: u64,
        trigger: &str,
        ssr_modules: usize,
        client_modules: usize,
        idle_ms: Option<u64>,
        done: bool,
    ) -> String {
        let frame =
            update_progress_frame(batch, trigger, ssr_modules, client_modules, idle_ms, done);
        let mut latest = self
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if latest.as_ref().is_none_or(|l| l.batch <= batch) {
            *latest = Some(Latest {
                batch,
                trigger: trigger.to_string(),
                done,
                frame: frame.clone(),
            });
        }
        frame
    }

    /// The state for a socket that lagged; None before any batch.
    pub fn latest(&self) -> Option<String> {
        self.latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|l| l.frame.clone())
    }

    /// The editor gate let a hold go on its own: the open batch, if there is
    /// one, ends as done, since what held it (a rebundle that hung or died)
    /// will not say so. The done frame to broadcast; None with no open batch.
    pub fn hold_let_go(&self) -> Option<String> {
        let mut latest = self
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let open = latest.as_mut().filter(|l| !l.done)?;
        let frame = update_progress_frame(open.batch, &open.trigger, 0, 0, None, true);
        open.done = true;
        open.frame = frame.clone();
        Some(frame)
    }
}

/// A `lovable:update-progress` custom HMR frame (editor narration).
/// batch is monotonic; trigger is one of "flush" | "watch" | "restart".
fn update_progress_frame(
    batch: u64,
    trigger: &str,
    ssr_modules: usize,
    client_modules: usize,
    idle_ms: Option<u64>,
    done: bool,
) -> String {
    serde_json::json!({
        "type": "custom",
        "event": "lovable:update-progress",
        "data": {
            "batch": batch,
            "trigger": trigger,
            "ssrModules": ssr_modules,
            "clientModules": client_modules,
            "idleMs": idle_ms,
            "done": done,
            "buildError": serde_json::Value::Null,
        },
    })
    .to_string()
}
