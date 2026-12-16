//! The env vars that say which shell, terminal, editor or agent session
//! launched oj, and nothing about the app: a cached config evaluation is not
//! keyed on them.

/// Session bookkeeping a shell, a terminal, a multiplexer, an editor, a coding
/// agent or a login rewrites from one prompt, pane, window or session to the
/// next. A config that copies the whole env, or spawns a child that inherits
/// it, takes these too, and the libraries a config loads read some by name
/// (`TERM` for colour, `TERM_PROGRAM` for escape support), so keying a cached
/// config evaluation on them would miss on every launch from another
/// directory, shell, pane, editor window or agent session.
pub const SHELL_SESSION_VARS: &[&str] = &[
    // The shell's own.
    "_",
    "OLDPWD",
    "PWD",
    "SHLVL",
    "COLUMNS",
    "LINES",
    // The terminal's identity and per-tab or per-window handles.
    "TERM",
    "COLORTERM",
    "TERM_SESSION_ID",
    "ITERM_SESSION_ID",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "TERMINAL_EMULATOR",
    "WINDOWID",
    "WT_SESSION",
    "WT_PROFILE_ID",
    // A multiplexer's.
    "TMUX",
    "TMUX_PANE",
    "STY",
    // A login's, an agent socket's, a service manager's.
    "SECURITYSESSIONID",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "SSH_CLIENT",
    "SSH_CONNECTION",
    "SSH_TTY",
    "GPG_TTY",
    "XPC_SERVICE_NAME",
    "XPC_FLAGS",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_SESSION_ID",
    "INVOCATION_ID",
    "JOURNAL_STREAM",
    // A coding agent's per-session handles. `CLAUDECODE` and `CLAUDE_CODE`
    // are not here: tools detect an agent by them (`AGENT_ENV_VARS`).
    "CLAUDE_PID",
    "CLAUDE_EFFORT",
];

/// Families of the same kind, by prefix: an editor's per-window IPC handles,
/// a terminal emulator's or multiplexer's per-window handles, a coding
/// agent's per-session ids and sockets (`CLAUDE_CODE_SESSION_ID`).
pub const SHELL_SESSION_PREFIXES: &[&str] = &[
    "VSCODE_",
    "KITTY_",
    "WEZTERM_",
    "ALACRITTY_",
    "KONSOLE_DBUS_",
    "GNOME_TERMINAL_",
    "ZELLIJ",
    "CLAUDE_CODE_",
];

/// The two a config can mean to read: `process.env.PWD ?? process.cwd()` for
/// a root or an output dir (the extractor pins `cwd`, not `PWD`), and the
/// shell's last argv. Read by name they key the entry; a copied or listed
/// env leaves them out with the rest.
const SESSION_VARS_A_CONFIG_MAY_MEAN: &[&str] = &["PWD", "_"];

/// Whether `k` is a session var a listed or copied env leaves out of a cached
/// config evaluation's key.
pub fn session_var(k: &str) -> bool {
    SHELL_SESSION_VARS.contains(&k) || SHELL_SESSION_PREFIXES.iter().any(|p| k.starts_with(p))
}

/// Whether `k` is a session var a read by name (or a probe) leaves out too:
/// the libraries a config loads read these on their own, and the config's
/// output does not depend on them, apart from colour in what it printed.
pub fn session_var_read(k: &str) -> bool {
    session_var(k) && !SESSION_VARS_A_CONFIG_MAY_MEAN.contains(&k)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knobs::AGENT_ENV_VARS;

    // A var tools detect an agent by changes the resolved config (Vite's
    // `determineAgent` sets defaults from it), so none of them may be a
    // session var, whatever the prefix list grows into.
    #[test]
    fn no_agent_identity_var_is_a_session_var() {
        let identity = AGENT_ENV_VARS.iter().copied().chain([
            "CLAUDECODE",
            "CLAUDE_CODE",
            "CODEX_THREAD_ID",
            "CURSOR_AGENT",
            "CURSOR_TRACE_ID",
            "GEMINI_CLI",
            "REPL_ID",
            "TERM_PROGRAM",
            "EDITOR",
            "PATH",
        ]);
        for k in identity {
            assert!(
                !session_var(k),
                "{k} is agent or tool identity, not session bookkeeping"
            );
        }
    }

    #[test]
    fn a_read_of_pwd_counts_and_a_copy_of_it_does_not() {
        for k in ["PWD", "_"] {
            assert!(session_var(k) && !session_var_read(k));
        }
        for k in [
            "OLDPWD",
            "TERM",
            "CLAUDE_PID",
            "CLAUDE_CODE_SESSION_ID",
            "KITTY_WINDOW_ID",
            "VSCODE_IPC_HOOK_CLI",
        ] {
            assert!(session_var(k) && session_var_read(k), "{k}");
        }
        for k in ["HOME", "CI", "DEBUG", "VITE_API_URL", "NEMO_SESSION"] {
            assert!(!session_var(k), "{k}");
        }
    }
}
