//! The env vars that say which shell, terminal, editor or agent session
//! launched oj, and nothing about the app: a cached config evaluation is not
//! keyed on them.

/// Session bookkeeping a shell, a terminal, a multiplexer, an editor, a coding
/// agent or a login rewrites from one prompt, pane, window or session to the
/// next. A config that spawns a child inheriting the env takes these too, and
/// the libraries a config loads read some by name (`TERM` for colour), so
/// keying a cached config evaluation on them would miss on every launch from
/// another directory, shell, pane, editor window or agent session.
const SESSION_VARS: &[&str] = &[
    // The shell's own.
    "_",
    "OLDPWD",
    "PWD",
    "SHLVL",
    "COLUMNS",
    "LINES",
    // The terminal's identity and per-tab or per-window handles.
    // `TERM_PROGRAM` is not here: Vite's agent detection reads it (kiro).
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
    "ZELLIJ",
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
/// agent's per-session ids and sockets (`CLAUDE_CODE_SESSION_ID`). A prefix
/// takes a family's settings with its handles (`VSCODE_CWD`,
/// `KITTY_INSTALLATION_DIR`, `CLAUDE_CODE_USE_BEDROCK`): a config that reads
/// one of those by name to shape its output is not keyed on it.
const SESSION_PREFIXES: &[&str] = &[
    "VSCODE_",
    "KITTY_",
    "WEZTERM_",
    "ALACRITTY_",
    "KONSOLE_DBUS_",
    "GNOME_TERMINAL_",
    "ZELLIJ_",
    "CLAUDE_CODE_",
];

/// The session vars a config can mean to read: `process.env.PWD ??
/// process.cwd()` for a root or an output dir (the extractor pins `cwd`, not
/// `PWD`), and the shell's last argv. Read by name or probed they key the
/// entry, beside a copy of the env or not; the copy itself (a child
/// inherited it, a spread, `loadEnv`) leaves them out with the rest.
const SESSION_VARS_A_CONFIG_MAY_MEAN: &[&str] = &["PWD", "_"];

/// The session vars a config can mean to test, never to use: whether the
/// shell is an SSH login (`open: !process.env.SSH_CONNECTION`). Their values
/// change with every login (the client's port, the pty), and a library reads
/// them at module scope (`is-in-ssh`, under `open`), so a read by name keys
/// the entry on their presence, as a probe does, not their value.
const SESSION_VARS_A_CONFIG_MAY_TEST: &[&str] = &["SSH_CLIENT", "SSH_CONNECTION", "SSH_TTY"];

/// Whether `k` is a session var an env a child inherited whole, or a listing
/// of the env's names, leaves out of a cached config evaluation's key.
pub fn session_var(k: &str) -> bool {
    SESSION_VARS.contains(&k) || SESSION_PREFIXES.iter().any(|p| k.starts_with(p))
}

/// Whether `k` is a session var a read by name (or a probe) leaves out too:
/// the libraries a config loads read these on their own, and the config's
/// output does not depend on them, apart from colour in what it printed.
pub fn session_var_read(k: &str) -> bool {
    session_var(k)
        && !SESSION_VARS_A_CONFIG_MAY_MEAN.contains(&k)
        && !SESSION_VARS_A_CONFIG_MAY_TEST.contains(&k)
}

/// Whether a read by name of `k` keys the entry on its presence alone.
pub fn session_var_tested(k: &str) -> bool {
    SESSION_VARS_A_CONFIG_MAY_TEST.contains(&k)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knobs::AGENT_ENV_VARS;

    // A var tools detect an agent by is identity, not bookkeeping: a config
    // or plugin that branches on it means it, and oj's own agent default
    // (the forwarded console) reads it live. None of them may be a session
    // var, whatever the prefix list grows into: oj's list, std-env 4.3's as
    // Vite 8 bundles it (`static_config::coding_agent`), and the vars that
    // detection reads a substring of.
    #[test]
    fn no_agent_identity_var_is_a_session_var() {
        let identity = AGENT_ENV_VARS.iter().copied().chain([
            "CURSOR_EXTENSION_HOST_ROLE",
            "OPENCODE",
            "GOOSE_PROVIDER",
            "JUNIE_DATA",
            "JUNIE_SHIM_PATH",
            "COPILOT_AGENT",
            "COPILOT_CLI",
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
    fn a_read_of_a_var_a_config_may_mean_counts_and_an_inherited_copy_of_it_does_not() {
        for k in ["PWD", "_", "SSH_CONNECTION"] {
            assert!(session_var(k) && !session_var_read(k), "{k}");
        }
        for k in ["SSH_CLIENT", "SSH_CONNECTION", "SSH_TTY"] {
            assert!(session_var_tested(k), "{k}");
        }
        for k in ["PWD", "_", "SSH_AUTH_SOCK", "HOME"] {
            assert!(!session_var_tested(k), "{k}");
        }
        for k in [
            "OLDPWD",
            "TERM",
            "SSH_AUTH_SOCK",
            "CLAUDE_PID",
            "CLAUDE_CODE_SESSION_ID",
            "KITTY_WINDOW_ID",
            "VSCODE_IPC_HOOK_CLI",
            "ZELLIJ",
            "ZELLIJ_SESSION_NAME",
        ] {
            assert!(session_var(k) && session_var_read(k), "{k}");
        }
        for k in [
            "HOME",
            "CI",
            "DEBUG",
            "VITE_API_URL",
            "TERM_PROGRAM_VERSION",
            "ZELLIJAPP",
        ] {
            assert!(!session_var(k), "{k}");
        }
    }
}
