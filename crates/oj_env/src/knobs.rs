//! oj's own settings read from the environment, parsed once.

use std::ffi::OsStr;
use std::path::PathBuf;

/// The variables an AI agent sets in its environment, per Vite's
/// `determineAgent` (`CURSOR_EXTENSION_HOST_ROLE=agent-exec` counts too):
/// any one non-empty makes `agent_env`. Public so a test can clear them.
pub const AGENT_ENV_VARS: &[&str] = &[
    "AI_AGENT",
    "CURSOR_TRACE_ID",
    "CURSOR_AGENT",
    "GEMINI_CLI",
    "CODEX_SANDBOX",
    "CODEX_CI",
    "CODEX_THREAD_ID",
    "ANTIGRAVITY_AGENT",
    "AUGMENT_AGENT",
    "OPENCODE_CLIENT",
    "CLAUDECODE",
    "CLAUDE_CODE",
    "REPL_ID",
    "COPILOT_MODEL",
    "COPILOT_ALLOW_ALL",
    "COPILOT_GITHUB_TOKEN",
];

/// Every `OJ_*` (and related) variable oj reads, parsed with the rules its
/// consumer used before. Raw strings are kept where the consumer parses them
/// itself (the `*_from` timeout helpers).
#[derive(Debug, Clone, Default)]
pub struct Knobs {
    /// The shell's `NODE_ENV`, when set and non-empty.
    pub node_env: Option<String>,
    /// The shell's `VITE_USER_NODE_ENV`, as set (an empty value counts as
    /// set): Vite's loadEnv writes the `.env` files' NODE_ENV into it only
    /// when the shell left it undefined, so a shell value stands in for
    /// the files' (config.ts reads it after loadEnv).
    pub vite_user_node_env: Option<String>,
    /// The shell's `BABEL_ENV`, when set and non-empty (StyleX's `dev` default).
    pub babel_env: Option<String>,
    /// `NODE_OPTIONS`, for its `--max-old-space-size`.
    pub node_options: Option<String>,
    /// `NO_COLOR` set to anything (even empty).
    pub no_color: bool,
    /// `BROWSER`, when not blank; `none` disables opening.
    pub browser: Option<String>,
    /// `DEBUG` names `oj:boot` (`--debug boot`): `[oj-phase]` timing logs.
    pub boot_phases: bool,

    /// `OJ_CACHE_DIR`, when non-empty: the cache base instead of `<app>/.oj-cache`.
    pub cache_dir: Option<PathBuf>,

    /// `OJ_HMR_GATE` or `LOVABLE_DEV_SERVER` is `1` / `true`.
    pub hmr_gate: bool,
    /// `OJ_ASSETS_ORIGIN`, when not blank: the origin (`https://host`) that
    /// serves the project's uploaded assets, which `oj dev` forwards to it.
    /// Else `LOVABLE_PREVIEW_HOST`, the host a Lovable sandbox names, over
    /// https (a value that carries a scheme is taken as it is, so one that
    /// is no URL is reported, not dropped), as the hmr gate reads
    /// `LOVABLE_DEV_SERVER` beside `OJ_HMR_GATE`.
    pub assets_origin: Option<String>,
    /// `OJ_ASSETS_TOKEN`, else `LOVABLE_PREVIEW_TOKEN`, when not blank: the
    /// token that forward carries.
    pub assets_token: Option<String>,
    /// `OJ_HMR_FULL_RELOAD` (else `LOVABLE_HMR_FULL_RELOAD`) is not `false`.
    pub hmr_full_reload: bool,
    /// `OJ_HMR_PING_MS` as an integer: how often Start dev's page socket
    /// sends a keepalive frame (`0` = never; unset = the consumer's default).
    pub hmr_ping_ms: Option<u64>,
    /// `OJ_MEMORY_CACHE_MB` as an integer (`0` = unlimited, the consumer's rule).
    pub memory_cache_mb: Option<usize>,
    /// `OJ_CODE_CACHE_MAX_BYTES` as an integer (`0` = unbounded; unset = the
    /// consumer's default budget).
    pub code_cache_max_bytes: Option<u64>,
    /// `OJ_LOG_JSON` truthy: diagnostics print as NDJSON lines on stderr.
    pub log_json: bool,
    /// `OJ_OTEL` truthy: diagnostics and request spans export over OTLP,
    /// configured by the standard `OTEL_EXPORTER_OTLP_*` variables.
    pub otel: bool,
    /// `OJ_FORWARD_CONSOLE` as an override for `server.forwardConsole`:
    /// `1`/`true` on, `0`/`false` off, anything else unset.
    pub forward_console: Option<bool>,
    /// `OJ_FORWARD_CONSOLE_FILE`, when non-empty: where `oj dev
    /// --forward-console-log` writes when the flag names no file. On its own
    /// it turns nothing on.
    pub forward_console_file: Option<PathBuf>,
    /// An AI-agent environment, per the env variables Vite's `determineAgent`
    /// checks (`server.forwardConsole` defaults on under one).
    pub agent_env: bool,
    /// `DEBUG` names `oj:mem` (`--debug mem`): the `/@oj/debug` endpoints.
    pub debug_mem: bool,
    /// `DEBUG` names `oj:hook-gate` (`--debug hook-gate`): gated-out RPC logs.
    pub debug_hook_gate: bool,

    /// `OJ_START_MAX_BODY` bytes.
    pub start_max_body: Option<usize>,
    /// `OJ_START_RESPAWN_STALE`: how many stale module instances the Start
    /// dev runner accumulates across reloads before it is respawned (500).
    pub start_respawn_stale: Option<usize>,

    /// `OJ_STYLEX_NATIVE_SCOPE=0`: StyleX binding analysis from oxc_semantic
    /// instead of oj_stylex's own walk.
    pub stylex_native_scope_off: bool,
    /// `STYLEX_STAGE_TIMINGS=1`: per-stage StyleX compile timers.
    pub stylex_stage_timings: bool,
    /// `STYLEX_CACHE_DIR`, when non-empty: the `oj stylex` compile cache.
    pub stylex_cache_dir: Option<PathBuf>,
    /// `STYLEX_CACHE=0`: the `oj stylex` compile cache off, over any dir.
    pub stylex_cache_off: bool,

    /// `OJ_RUNTIME_ENV_KEYS`, as written: the `import.meta.env` keys a dev
    /// server serves at request time ([`crate::parse_runtime_env_keys`]).
    pub runtime_env_keys: Option<String>,
    /// `OJ_RUNTIME_ENV_SET`: the values set over `POST /@oj/env`, as a JSON
    /// object, handed by a dev server to the image it restarts as (a config
    /// or `.env` edit), so a set value outlives the restart. Not for a user
    /// to set.
    pub runtime_env_set: Option<String>,
}

impl Knobs {
    pub(crate) fn parse<'a>(get: impl Fn(&str) -> Option<&'a OsStr>) -> Self {
        let var = |key: &str| get(key).and_then(OsStr::to_str).map(str::to_owned);
        // Set, non-empty and not "0".
        let truthy = |key: &str| var(key).is_some_and(|v| !v.is_empty() && v != "0");
        let one_or_true = |key: &str| matches!(var(key).as_deref(), Some("1") | Some("true"));
        let trimmed = |key: &str| var(key).and_then(|v| v.trim().parse::<u64>().ok());
        let non_blank = |key: &str| {
            var(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let debug = var("DEBUG").unwrap_or_default();
        Knobs {
            node_env: var("NODE_ENV").filter(|v| !v.is_empty()),
            vite_user_node_env: var("VITE_USER_NODE_ENV"),
            babel_env: var("BABEL_ENV").filter(|v| !v.is_empty()),
            node_options: var("NODE_OPTIONS"),
            no_color: get("NO_COLOR").is_some(),
            browser: var("BROWSER").filter(|v| !v.trim().is_empty()),
            boot_phases: debug_enabled(&debug, "oj:boot"),
            cache_dir: get("OJ_CACHE_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            hmr_gate: one_or_true("OJ_HMR_GATE") || one_or_true("LOVABLE_DEV_SERVER"),
            assets_origin: non_blank("OJ_ASSETS_ORIGIN").or_else(|| {
                non_blank("LOVABLE_PREVIEW_HOST").map(|host| {
                    if host.contains("://") {
                        host
                    } else {
                        format!("https://{host}")
                    }
                })
            }),
            assets_token: non_blank("OJ_ASSETS_TOKEN")
                .or_else(|| non_blank("LOVABLE_PREVIEW_TOKEN")),
            hmr_full_reload: var("OJ_HMR_FULL_RELOAD")
                .or_else(|| var("LOVABLE_HMR_FULL_RELOAD"))
                .as_deref()
                != Some("false"),
            hmr_ping_ms: trimmed("OJ_HMR_PING_MS"),
            memory_cache_mb: var("OJ_MEMORY_CACHE_MB").and_then(|v| v.trim().parse().ok()),
            code_cache_max_bytes: var("OJ_CODE_CACHE_MAX_BYTES")
                .and_then(|v| v.trim().parse().ok()),
            log_json: truthy("OJ_LOG_JSON"),
            otel: truthy("OJ_OTEL"),
            forward_console: match var("OJ_FORWARD_CONSOLE").as_deref() {
                Some("1") | Some("true") => Some(true),
                Some("0") | Some("false") => Some(false),
                _ => None,
            },
            forward_console_file: var("OJ_FORWARD_CONSOLE_FILE")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            agent_env: AGENT_ENV_VARS
                .iter()
                .any(|key| var(key).is_some_and(|v| !v.trim().is_empty()))
                || var("CURSOR_EXTENSION_HOST_ROLE").as_deref() == Some("agent-exec"),
            debug_mem: debug_enabled(&debug, "oj:mem"),
            debug_hook_gate: debug_enabled(&debug, "oj:hook-gate"),
            start_max_body: var("OJ_START_MAX_BODY").and_then(|v| v.trim().parse().ok()),
            start_respawn_stale: var("OJ_START_RESPAWN_STALE")
                .and_then(|v| v.trim().parse().ok())
                .filter(|v| *v > 0),
            stylex_native_scope_off: var("OJ_STYLEX_NATIVE_SCOPE").as_deref() == Some("0"),
            stylex_stage_timings: var("STYLEX_STAGE_TIMINGS").as_deref() == Some("1"),
            stylex_cache_dir: get("STYLEX_CACHE_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            stylex_cache_off: var("STYLEX_CACHE").as_deref() == Some("0"),
            runtime_env_keys: var("OJ_RUNTIME_ENV_KEYS").filter(|v| !v.trim().is_empty()),
            runtime_env_set: var("OJ_RUNTIME_ENV_SET").filter(|v| !v.is_empty()),
        }
    }
}

/// Whether `DEBUG` enables `scope`, as the `debug` package Vite logs through
/// reads it: names split on commas and whitespace, `*` matches any run, and a
/// `-` prefixed name excludes whatever it matches.
fn debug_enabled(debug: &str, scope: &str) -> bool {
    let names = debug
        .split([',', ' ', '\t', '\n'])
        .filter(|n| !n.is_empty());
    let (skips, names): (Vec<&str>, Vec<&str>) = names.partition(|n| n.starts_with('-'));
    !skips.iter().any(|n| matches_template(scope, &n[1..]))
        && names.iter().any(|n| matches_template(scope, n))
}

/// `debug`'s `matchesTemplate`: `*` matches any run of characters.
fn matches_template(scope: &str, template: &str) -> bool {
    let mut parts = template.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = scope.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

#[cfg(test)]
mod tests {
    use crate::Env;

    fn knobs(vars: &[(&str, &str)]) -> super::Knobs {
        Env::from_vars(vars.iter().map(|(k, v)| (*k, *v))).knobs
    }

    #[test]
    fn flags_follow_their_consumers_rules() {
        let k = knobs(&[]);
        assert!(!k.no_color && !k.boot_phases && !k.hmr_gate);
        assert!(k.hmr_full_reload, "full reload is the default");
        assert_eq!(k.node_env, None);

        // Truthy: set, non-empty and not "0".
        assert!(knobs(&[("OJ_LOG_JSON", "yes")]).log_json);
        assert!(!knobs(&[("OJ_LOG_JSON", "")]).log_json);
        assert!(knobs(&[("OJ_LOG_JSON", "1")]).log_json);
        assert!(!knobs(&[("OJ_LOG_JSON", "0")]).log_json);
        assert!(!knobs(&[]).log_json);
        assert_eq!(knobs(&[]).forward_console, None);
        assert_eq!(knobs(&[]).forward_console_file, None);
        assert_eq!(
            knobs(&[("OJ_FORWARD_CONSOLE_FILE", " /tmp/browser.jsonl ")]).forward_console_file,
            Some(std::path::PathBuf::from("/tmp/browser.jsonl"))
        );
        assert_eq!(
            knobs(&[("OJ_FORWARD_CONSOLE_FILE", "  ")]).forward_console_file,
            None
        );
        assert_eq!(
            knobs(&[("OJ_FORWARD_CONSOLE", "true")]).forward_console,
            Some(true)
        );
        assert_eq!(
            knobs(&[("OJ_FORWARD_CONSOLE", "0")]).forward_console,
            Some(false)
        );
        assert_eq!(
            knobs(&[("OJ_FORWARD_CONSOLE", "yes")]).forward_console,
            None
        );
        // Vite's determineAgent env list; an empty value does not count.
        assert!(!knobs(&[]).agent_env);
        assert!(knobs(&[("AI_AGENT", "lovable")]).agent_env);
        assert!(knobs(&[("CLAUDECODE", "1")]).agent_env);
        assert!(!knobs(&[("AI_AGENT", " ")]).agent_env);
        assert!(knobs(&[("CURSOR_EXTENSION_HOST_ROLE", "agent-exec")]).agent_env);
        assert!(!knobs(&[("CURSOR_EXTENSION_HOST_ROLE", "ui")]).agent_env);
        // Presence: any value, even empty.
        assert!(knobs(&[("NO_COLOR", "")]).no_color);
        // Exactly "1" or "true".
        assert!(knobs(&[("LOVABLE_DEV_SERVER", "true")]).hmr_gate);
        assert!(!knobs(&[("OJ_HMR_GATE", "yes")]).hmr_gate);
        // The assets origin and token: trimmed, blank is unset.
        assert_eq!(knobs(&[]).assets_origin, None);
        assert_eq!(
            knobs(&[("OJ_ASSETS_ORIGIN", " https://p.example.test ")]).assets_origin,
            Some("https://p.example.test".into())
        );
        assert_eq!(knobs(&[("OJ_ASSETS_ORIGIN", "  ")]).assets_origin, None);
        assert_eq!(
            knobs(&[("OJ_ASSETS_TOKEN", "tok")]).assets_token,
            Some("tok".into())
        );
        assert_eq!(knobs(&[("OJ_ASSETS_TOKEN", "")]).assets_token, None);
        // The sandbox's own names stand in, the host as an https origin; a
        // value with a scheme goes as written (the server judges it); oj's
        // names win over them.
        assert_eq!(
            knobs(&[("LOVABLE_PREVIEW_HOST", " id-preview--p.lovable.app ")]).assets_origin,
            Some("https://id-preview--p.lovable.app".into())
        );
        assert_eq!(
            knobs(&[("LOVABLE_PREVIEW_HOST", "p.lovable.app:8443")]).assets_origin,
            Some("https://p.lovable.app:8443".into())
        );
        assert_eq!(
            knobs(&[("LOVABLE_PREVIEW_HOST", "ftp://p.lovable.app")]).assets_origin,
            Some("ftp://p.lovable.app".into())
        );
        assert_eq!(knobs(&[("LOVABLE_PREVIEW_HOST", " ")]).assets_origin, None);
        assert_eq!(
            knobs(&[
                ("OJ_ASSETS_ORIGIN", "https://own.test"),
                ("LOVABLE_PREVIEW_HOST", "p.lovable.app")
            ])
            .assets_origin,
            Some("https://own.test".into())
        );
        assert_eq!(
            knobs(&[("LOVABLE_PREVIEW_TOKEN", " tok ")]).assets_token,
            Some("tok".into())
        );
        assert_eq!(
            knobs(&[("OJ_ASSETS_TOKEN", "own"), ("LOVABLE_PREVIEW_TOKEN", "tok")]).assets_token,
            Some("own".into())
        );
        // The first full-reload variable wins; only "false" turns it off.
        assert!(!knobs(&[("OJ_HMR_FULL_RELOAD", "false")]).hmr_full_reload);
        assert!(
            knobs(&[
                ("OJ_HMR_FULL_RELOAD", ""),
                ("LOVABLE_HMR_FULL_RELOAD", "false")
            ])
            .hmr_full_reload
        );
        assert!(!knobs(&[("LOVABLE_HMR_FULL_RELOAD", "false")]).hmr_full_reload);
        // The keepalive interval: a number, 0 included; anything else unset.
        assert_eq!(knobs(&[]).hmr_ping_ms, None);
        assert_eq!(knobs(&[("OJ_HMR_PING_MS", " 250 ")]).hmr_ping_ms, Some(250));
        assert_eq!(knobs(&[("OJ_HMR_PING_MS", "0")]).hmr_ping_ms, Some(0));
        assert_eq!(knobs(&[("OJ_HMR_PING_MS", "soon")]).hmr_ping_ms, None);
        // StyleX: only "0" turns the native scope walk off, and only "0"
        // kills the CLI cache.
        assert!(!knobs(&[]).stylex_native_scope_off);
        assert!(knobs(&[("OJ_STYLEX_NATIVE_SCOPE", "0")]).stylex_native_scope_off);
        assert!(!knobs(&[("OJ_STYLEX_NATIVE_SCOPE", "1")]).stylex_native_scope_off);
        assert!(!knobs(&[("OJ_STYLEX_NATIVE_SCOPE", "false")]).stylex_native_scope_off);
        assert!(!knobs(&[("FRU_NATIVE_SCOPES", "0")]).stylex_native_scope_off);
        assert!(knobs(&[("STYLEX_CACHE", "0")]).stylex_cache_off);
        assert!(!knobs(&[("STYLEX_CACHE", "false")]).stylex_cache_off);
        assert_eq!(knobs(&[("STYLEX_CACHE_DIR", "")]).stylex_cache_dir, None);
        // Runtime env: the key spec stays raw (its parser reports errors),
        // blank is unset.
        assert_eq!(knobs(&[]).runtime_env_keys, None);
        assert_eq!(
            knobs(&[("OJ_RUNTIME_ENV_KEYS", "  ")]).runtime_env_keys,
            None
        );
        assert_eq!(
            knobs(&[("OJ_RUNTIME_ENV_KEYS", "VITE_A, VITE_B")])
                .runtime_env_keys
                .as_deref(),
            Some("VITE_A, VITE_B")
        );
        assert_eq!(knobs(&[]).runtime_env_set, None);
        assert_eq!(knobs(&[("OJ_RUNTIME_ENV_SET", "")]).runtime_env_set, None);
        assert_eq!(
            knobs(&[("OJ_RUNTIME_ENV_SET", "{\"A\":\"1\"}")])
                .runtime_env_set
                .as_deref(),
            Some("{\"A\":\"1\"}")
        );
    }

    #[test]
    fn values_parse_like_their_consumers() {
        assert_eq!(knobs(&[("NODE_ENV", "")]).node_env, None);
        assert_eq!(
            knobs(&[("NODE_ENV", "production")]).node_env.as_deref(),
            Some("production")
        );
        assert_eq!(knobs(&[("BROWSER", "  ")]).browser, None);
        assert_eq!(knobs(&[("OJ_CACHE_DIR", "")]).cache_dir, None);
        assert_eq!(
            knobs(&[("OJ_START_RESPAWN_STALE", " 1 ")]).start_respawn_stale,
            Some(1)
        );
        assert_eq!(
            knobs(&[("OJ_START_RESPAWN_STALE", "0")]).start_respawn_stale,
            None
        );
        assert_eq!(
            knobs(&[("OJ_START_RESPAWN_STALE", "many")]).start_respawn_stale,
            None
        );
        assert_eq!(knobs(&[]).start_respawn_stale, None);
        assert_eq!(
            knobs(&[("OJ_MEMORY_CACHE_MB", " 0 ")]).memory_cache_mb,
            Some(0)
        );
        assert_eq!(knobs(&[]).code_cache_max_bytes, None);
        assert_eq!(
            knobs(&[("OJ_CODE_CACHE_MAX_BYTES", " 1048576 ")]).code_cache_max_bytes,
            Some(1_048_576)
        );
        assert_eq!(
            knobs(&[("OJ_CODE_CACHE_MAX_BYTES", "0")]).code_cache_max_bytes,
            Some(0)
        );
    }

    // `DEBUG` as the `debug` package reads it (Vite's `--debug` sets it).
    #[test]
    fn debug_scopes_follow_the_debug_packages_rules() {
        let k = |v: &str| knobs(&[("DEBUG", v)]);
        assert!(!knobs(&[]).boot_phases);
        assert!(k("oj:boot").boot_phases && !k("oj:boot").debug_mem);
        assert!(k("oj:*").boot_phases && k("oj:*").debug_mem && k("oj:*").debug_hook_gate);
        assert!(k("*").debug_hook_gate);
        assert!(k("vite:*, oj:mem").debug_mem, "comma and space separated");
        assert!(!k("vite:*").boot_phases);
        assert!(!k("oj:*,-oj:mem").debug_mem && k("oj:*,-oj:mem").boot_phases);
        assert!(!k("oj:boo").boot_phases && !k("oj:boot2").boot_phases);
        assert!(k("oj:*-gate").debug_hook_gate && !k("oj:*-gate").debug_mem);
    }
}
