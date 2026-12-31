//! oj's line on the terminal: `HH:MM:SS [oj] (scope) message`.
//!
//! Vite's line with the scope where Vite names the environment: the time
//! dim, `[oj]` bold in oj's blue, yellow for a warning and red for an error,
//! the scope dim. Info goes to stdout, a warning or an error to stderr, and
//! the text is the same when that stream is not a terminal or `NO_COLOR` is
//! set: only the escapes go. Every crate prints through [`log_info!`],
//! [`log_warn!`] and [`log_error!`]; the dev server's banner is in oj_server.

use std::io::IsTerminal;

pub(crate) const BLUE: &str = "\x1b[1;38;2;42;51;212m";
const YELLOW: &str = "\x1b[1;33m";
const RED: &str = "\x1b[1;31m";
pub(crate) const DIM: &str = "\x1b[2m";
pub(crate) const RESET: &str = "\x1b[0m";

/// The severity of a line: what colors `[oj]` and where the line goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Info,
    Warn,
    Error,
}

/// Styled output only on a terminal, and never with `NO_COLOR` set.
pub fn styled_stdout() -> bool {
    !crate::get().knobs.no_color && std::io::stdout().is_terminal()
}

/// The same for stderr, where warnings and errors go.
pub fn styled_stderr() -> bool {
    !crate::get().knobs.no_color && std::io::stderr().is_terminal()
}

/// The local wall clock as `HH:MM:SS`.
pub fn clock() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (h, m, s) = local_hms(now);
    format!("{h:02}:{m:02}:{s:02}")
}

#[cfg(unix)]
fn local_hms(epoch: u64) -> (u32, u32, u32) {
    let t = epoch as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r reads `t` and writes only `tm`; both outlive the call.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return utc_hms(epoch);
    }
    (tm.tm_hour as u32, tm.tm_min as u32, tm.tm_sec as u32)
}

#[cfg(not(unix))]
fn local_hms(epoch: u64) -> (u32, u32, u32) {
    utc_hms(epoch)
}

fn utc_hms(epoch: u64) -> (u32, u32, u32) {
    let day = (epoch % 86_400) as u32;
    (day / 3600, day % 3600 / 60, day % 60)
}

/// `HH:MM:SS [oj] (scope) message` as printed; an empty `scope` leaves the
/// parenthesis out. Pure, so a test can read it.
pub fn line_text(time: &str, level: Level, scope: &str, msg: &str, styled: bool) -> String {
    let tag = if styled {
        let color = match level {
            Level::Info => BLUE,
            Level::Warn => YELLOW,
            Level::Error => RED,
        };
        format!("{DIM}{time}{RESET} {color}[oj]{RESET}")
    } else {
        format!("{time} [oj]")
    };
    if scope.is_empty() {
        format!("{tag} {msg}")
    } else if styled {
        format!("{tag} {DIM}({scope}){RESET} {msg}")
    } else {
        format!("{tag} ({scope}) {msg}")
    }
}

/// Prints one line: info on stdout, a warning or an error on stderr.
pub fn emit(level: Level, scope: &str, msg: std::fmt::Arguments<'_>) {
    let msg = msg.to_string();
    match level {
        Level::Info => println!(
            "{}",
            line_text(&clock(), level, scope, &msg, styled_stdout())
        ),
        _ => eprintln!(
            "{}",
            line_text(&clock(), level, scope, &msg, styled_stderr())
        ),
    }
}

/// `HH:MM:SS [oj] (scope) message` on stdout.
#[macro_export]
macro_rules! log_info {
    ($scope:expr, $($arg:tt)*) => {
        $crate::log::emit($crate::log::Level::Info, $scope, format_args!($($arg)*))
    };
}

/// The same line with a yellow `[oj]`, on stderr.
#[macro_export]
macro_rules! log_warn {
    ($scope:expr, $($arg:tt)*) => {
        $crate::log::emit($crate::log::Level::Warn, $scope, format_args!($($arg)*))
    };
}

/// The same line with a red `[oj]`, on stderr.
#[macro_export]
macro_rules! log_error {
    ($scope:expr, $($arg:tt)*) => {
        $crate::log::emit($crate::log::Level::Error, $scope, format_args!($($arg)*))
    };
}

/// Vite's duration: milliseconds under ten seconds, else seconds with one decimal.
pub fn took(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    if ms < 10_000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", d.as_secs_f64())
    }
}

/// A list no longer than Vite's file lists (500 characters), the rest counted.
pub fn truncated_list(items: &[String]) -> String {
    const LIMIT: usize = 500;
    let mut out = String::new();
    for (i, item) in items.iter().enumerate() {
        if !out.is_empty() && out.len() + item.len() + 2 > LIMIT {
            let more = items.len() - i;
            out.push_str(&format!(" and {more} more"));
            return out;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(item);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_the_time_the_tag_the_scope_and_the_message() {
        assert_eq!(
            line_text("12:03:07", Level::Info, "start", "hot updated", false),
            "12:03:07 [oj] (start) hot updated"
        );
        assert_eq!(
            line_text("12:03:07", Level::Warn, "", "port 5173 is in use", false),
            "12:03:07 [oj] port 5173 is in use"
        );
    }

    #[test]
    fn styling_colors_the_tag_by_level_and_keeps_the_text() {
        let plain = line_text("12:03:07", Level::Error, "hmr", "update failed", false);
        let styled = line_text("12:03:07", Level::Error, "hmr", "update failed", true);
        assert!(styled.contains(&format!("{RED}[oj]{RESET}")));
        assert!(styled.contains(&format!("{DIM}(hmr){RESET}")));
        let stripped: String = {
            let mut out = String::new();
            let mut in_escape = false;
            for c in styled.chars() {
                if c == '\x1b' {
                    in_escape = true;
                } else if in_escape {
                    if c == 'm' {
                        in_escape = false;
                    }
                } else {
                    out.push(c);
                }
            }
            out
        };
        assert_eq!(stripped, plain);
        assert!(line_text("12:03:07", Level::Info, "", "x", true).contains(BLUE));
        assert!(line_text("12:03:07", Level::Warn, "", "x", true).contains(YELLOW));
    }

    #[test]
    fn a_duration_reads_as_vite_prints_it() {
        assert_eq!(took(std::time::Duration::from_micros(14)), "0 ms");
        assert_eq!(took(std::time::Duration::from_millis(1378)), "1378 ms");
        assert_eq!(took(std::time::Duration::from_millis(12_340)), "12.3 s");
    }

    #[test]
    fn a_long_list_is_cut_at_vites_width_and_the_rest_counted() {
        let short = vec!["a".to_string(), "b".to_string()];
        assert_eq!(truncated_list(&short), "a, b");
        let long: Vec<String> = (0..100).map(|i| format!("plugin-number-{i:03}")).collect();
        let text = truncated_list(&long);
        assert!(text.len() <= 500 + " and 99 more".len(), "{}", text.len());
        assert!(text.ends_with(" more"), "{text}");
        let shown = text.split(", ").count();
        let more: usize = text
            .rsplit(" and ")
            .next()
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(shown + more, 100);
        assert_eq!(utc_hms(45_296), (12, 34, 56));
    }
}
