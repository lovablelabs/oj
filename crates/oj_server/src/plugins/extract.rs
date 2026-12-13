use super::*;

#[derive(Debug, Default)]
pub struct ViteValues {
    pub base: Option<String>,
    /// `publicDir`: a path, or `false` (no public directory).
    pub public_dir: Option<oj_config::BoolOrString>,
    /// `cacheDir` as Vite resolved it (absolute): the optimizer's dir, whose
    /// dep URLs a page may name.
    pub cache_dir: Option<String>,
    pub port: Option<u16>,
    pub host: Option<String>,
    pub origin: Option<String>,
    pub hmr_disabled: bool,
    pub fs_allow: Option<Vec<String>>,
    pub fs_strict: Option<bool>,
    /// `server.watch.ignored` string globs from the RESOLVED config: plugin
    /// `config` hooks add their own (vite-plugin-cloudflare ignores
    /// `**/.wrangler/**`, whose miniflare state writes would otherwise feed
    /// every request back into the watcher), and only the resolved list
    /// carries them.
    pub watch_ignored: Option<Vec<String>>,
    pub define: Option<serde_json::Map<String, serde_json::Value>>,
    pub alias: Option<serde_json::Map<String, serde_json::Value>>,
    pub headers: Option<serde_json::Map<String, serde_json::Value>>,
    pub rollup_options: Option<serde_json::Value>,
    /// Vite 8's top-level `input`: the build's entries when
    /// `rolldownOptions.input` names none (a string, list or object).
    pub input: Option<serde_json::Value>,
    /// Each environment's resolved `build` values and `input`
    /// (`{ <name>: { build: { sourcemap, minify, outDir, ... }, input } }`;
    /// see `extractEnvironments` in vite-extract.mjs).
    pub environments: Option<serde_json::Map<String, serde_json::Value>>,
    /// `json` (`namedExports`, `stringify`) as resolved.
    pub json: Option<serde_json::Value>,
    pub assets_inline_limit: Option<u64>,
    /// `build.assetsInlineLimit` is a function (kept in the plugin host).
    pub assets_inline_limit_fn: bool,
    /// `experimental.renderBuiltUrl` is a function (kept in the plugin host).
    pub render_built_url_fn: bool,
    /// Each environment's own `build.assetsInlineLimit`: a number, or "fn".
    pub assets_inline_limit_envs: Option<serde_json::Map<String, serde_json::Value>>,
    pub proxy: Option<serde_json::Value>,
    pub dedupe: Option<Vec<String>>,
    /// The client environment's resolved `resolve.dedupe`, whole.
    pub client_dedupe: Option<Vec<String>>,
    /// The ssr environment's resolved `resolve.dedupe`, whole.
    pub ssr_dedupe: Option<Vec<String>>,
    pub optimize_deps: Option<serde_json::Value>,
    /// The `build` block as the extractor normalized it; see `extractBuild` in vite-extract.mjs.
    pub build: Option<serde_json::Value>,
    /// `worker.format`: "iife" (Vite's default) or "es".
    pub worker_format: Option<String>,
    /// `worker.rolldownOptions` as written (functions marked).
    pub worker_rolldown_options: Option<serde_json::Value>,
    /// `oxc.jsx` as normalized by the extractor (`{ jsx: { runtime, importSource,
    /// pragma, pragmaFrag } }`), and the `esbuild.jsx*` fields for older configs.
    pub oxc: Option<serde_json::Value>,
    pub esbuild: Option<serde_json::Value>,
    /// `ssr` block as normalized by the extractor (`noExternal`/`external`
    /// lists of names, globs or `{ regex }`, or `true`; `target`).
    pub ssr: Option<serde_json::Value>,
    /// A `mode` the config file itself names (resolved only when the CLI gave none).
    pub mode: Option<String>,
    /// `resolve.{extensions,mainFields,conditions,preserveSymlinks}`.
    pub resolve: Option<serde_json::Value>,
    /// RAW config's top-level `resolve` (the resolved one carries client-env
    /// conditions); consulted by Node SSR consumers when ssr is runner-backed.
    pub raw_resolve: Option<serde_json::Value>,
    /// `server.{strictPort,open}` normalized to booleans (`cors` is its own field).
    pub server_flags: Option<serde_json::Value>,
    /// `css.preprocessorOptions.<lang>.additionalData` (string form).
    pub css: Option<serde_json::Value>,
    pub env_prefix: Option<Vec<String>>,
    /// `envDir`: a directory, or `false` for no env files at all.
    pub env_dir: Option<oj_config::BoolOrString>,
    /// `server.cors` (bool or options object) and `server.allowedHosts` (true or list).
    pub cors: Option<serde_json::Value>,
    pub allowed_hosts: Option<serde_json::Value>,
    /// `preview.*` (port, host, strictPort, open, cors, allowedHosts, headers, proxy).
    pub preview: Option<serde_json::Value>,
    /// `appType` (`spa` | `mpa` | `custom`).
    pub app_type: Option<String>,
    /// `html` block (`cspNonce`).
    pub html: Option<serde_json::Value>,
    /// `assetsInclude`: string globs and `{ regex, flags }` objects.
    pub assets_include: Option<Vec<serde_json::Value>>,
    /// The config's plugins the plugin host would run (none of oj's native
    /// set); an over-count. None when extraction could not read the list.
    pub active_plugins: Option<usize>,
    /// The config's `@stylexjs/unplugin` (`{ options }`), which oj runs natively.
    pub stylex: Option<serde_json::Value>,
    /// The config has an editor's HMR gate plugin: oj's native gate stands
    /// in for it.
    pub editor_hmr_gate: bool,
    /// The config has a source-tags plugin (TanStack Devtools', or
    /// lovable-tagger's), and what it ignores (`sourceTags`): oj tags the
    /// elements itself in a serve.
    pub source_tags: Option<oj_config::SourceTagsFact>,
    /// The config lists `@vitejs/plugin-react` (`reactRefresh`): a Start dev
    /// bundle on no plugin host wires Fast Refresh itself.
    pub react_refresh: bool,
    /// The routes directory, route tree and options TanStack Start's router
    /// generator ran with (`startRouter`).
    pub start_router: Option<oj_config::StartRouterPaths>,
    /// The import protection options Start was validated with
    /// (`startImportProtection`).
    pub start_import_protection: Option<serde_json::Value>,
    /// Why the app's Vite failed to resolve the config (a throwing plugin
    /// hook), which fails Vite's createServer.
    pub resolve_error: Option<String>,
}

/// The oj executable one-shot engine jobs run in, set once by the binary's main.
/// A child per job isolates native addons that crash on re-init (napi-rs before 3.10).
pub(crate) static ENGINE_JOB_EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn engine_jobs_via_subprocess(exe: PathBuf) {
    let _ = ENGINE_JOB_EXE.set(exe);
}

/// Spawner's pid for a one-shot child's parent-death reaper (see
/// `reap_on_parent_death` in the `oj` binary). Every spawner sets it.
pub const PARENT_PID_ENV: &str = "OJ_PARENT_PID";

/// Runs one export of an oj-owned module on a short-lived JS engine: in a child
/// `oj engine-job` process when [`engine_jobs_via_subprocess`] ran, in-process otherwise.
/// `deadline: None` runs the job unbounded, the Vite shape for config loading
/// and the dep pre-bundle (neither has a timeout there): the wait just logs
/// progress, and only child death fails it. Tests pass a bound.
pub(crate) fn run_engine_job(
    root: &Path,
    module: &Path,
    export: &str,
    payload: serde_json::Value,
    deadline: Option<std::time::Duration>,
) -> Result<serde_json::Value, oj_js::EngineError> {
    match ENGINE_JOB_EXE.get() {
        Some(exe) => run_engine_job_subprocess(exe, root, module, export, &payload, deadline),
        None => run_engine_job_in_process(root, module, export, payload, deadline),
    }
}

/// One isolate per run: caches and hook-started timers die with the engine.
/// Blocks; inside a tokio runtime it uses a scoped thread so no runtime worker parks in block_on.
pub fn run_engine_job_in_process(
    root: &Path,
    module: &Path,
    export: &str,
    payload: serde_json::Value,
    deadline: Option<std::time::Duration>,
) -> Result<serde_json::Value, oj_js::EngineError> {
    let run = move || {
        let mut config = oj_js::EngineConfig::new(root);
        config.default_deadline = deadline;
        config.code_cache_dir = Some(crate::engine_code_cache_dir(root));
        let engine = oj_js::JsEngine::spawn(config, None, None)?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| oj_js::EngineError::Boot(e.to_string()))?;
        rt.block_on(engine.call(
            module.to_string_lossy().into_owned(),
            export,
            vec![payload],
            None,
        ))
        // Dropping the engine joins its thread; pending JS work dies with the isolate.
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|s| {
            s.spawn(run)
                .join()
                .expect("engine job thread must not panic")
        })
    } else {
        run()
    }
}

/// The plugin host's engine, started ahead of its host, offered to this
/// boot's config extraction: a fresh evaluation runs there and the host takes
/// the run over (the config evaluated and its hooks run once, as Vite's one
/// `resolveConfig` serves its server). By app root, as is the command line's
/// inline config: one process may boot several apps (the tests do).
static HOST_ENGINE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<oj_js::JsEngine>>>,
> = std::sync::LazyLock::new(Default::default);

/// The command line's inline config an app resolves under (`--port`,
/// `--host`): Vite's config hooks see it, so an evaluation under it is
/// stored apart from one without.
static CLI_INLINE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, serde_json::Value>>,
> = std::sync::LazyLock::new(Default::default);

pub fn set_cli_inline(root: &Path, cli: serde_json::Value) {
    let mut map = CLI_INLINE.lock().unwrap_or_else(|e| e.into_inner());
    if cli.as_object().is_some_and(|o| !o.is_empty()) {
        map.insert(root.to_path_buf(), cli);
    } else {
        map.remove(root);
    }
}

/// The command line's inline config an app's hosts and extraction run
/// under, `{}` when none was set.
pub fn cli_inline_config(root: &Path) -> serde_json::Value {
    cli_inline(root).unwrap_or_else(|| serde_json::json!({}))
}

fn cli_inline(root: &Path) -> Option<serde_json::Value> {
    CLI_INLINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(root)
        .cloned()
}

pub(crate) fn offer_host_engine(root: &Path, engine: std::sync::Arc<oj_js::JsEngine>) {
    HOST_ENGINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(root.to_path_buf(), engine);
}

/// Ends the offer for `root` (its config is read): an engine the boot drops
/// is not kept alive here.
pub fn withdraw_host_engine(root: &Path) {
    HOST_ENGINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(root);
}

/// Per root, what the extraction left on the offered engine: `Some` when the
/// host may take the run over (for that command and mode), `None` when the
/// config ran there without a run to take (it failed, or was cut off).
/// What a run the host takes over stored, by root: its values are read
/// before the host runs the configResolved hooks, so the host's reading
/// after them replaces them (see [`store_resolved_values`]).
struct KeptRun {
    vite: PathBuf,
    command: String,
    keys: Vec<String>,
    json: serde_json::Value,
    stderr: String,
}

type KeptRuns = std::collections::HashMap<PathBuf, KeptRun>;
static KEPT_RUNS: std::sync::LazyLock<std::sync::Mutex<KeptRuns>> =
    std::sync::LazyLock::new(Default::default);

/// The engines whose kept run no host took over, by root (see
/// [`park_kept_run_engine`]).
static PARKED_ENGINES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<oj_js::JsEngine>>>,
> = std::sync::LazyLock::new(Default::default);

/// Parks the engine whose kept run for `root` its host cannot take over
/// (a host that stands in for the Start plugin package the run evaluated
/// boots on a fresh engine, see `PluginHost::spawn_dev`). The run stays
/// kept: its stored values were read with the configResolved hooks hidden,
/// and the host of its own resolve, which runs them, hands their edits back
/// for [`kept_run_values_after_config_resolved`] to read the values again
/// on this engine. Whether there was a run to park.
pub fn park_kept_run_engine(root: &Path, engine: std::sync::Arc<oj_js::JsEngine>) -> bool {
    if !KEPT_RUNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(root)
    {
        return false;
    }
    PARKED_ENGINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(root.to_path_buf(), engine);
    true
}

/// The kept run's values read again after the configResolved hooks, which a
/// host of its own resolve ran: `edits`, what those hooks changed on the
/// resolved config (the host's `resolvedValues`), applied to the run's
/// resolved config on the parked engine, and the values read off that
/// (`keptRunValues` in vite-extract.mjs). None when no engine is parked for
/// `root` or the read fails: the caller forgets the run.
pub fn kept_run_values_after_config_resolved(
    root: &Path,
    edits: &serde_json::Value,
) -> Option<serde_json::Value> {
    let engine = PARKED_ENGINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(root)?;
    let script = materialize_extract_script(&oj_cache::cache_root(root))?;
    let values = run_on_engine(
        &engine,
        &script,
        "keptRunValues",
        serde_json::json!({ "edits": edits }),
        Some(std::time::Duration::from_secs(60)),
    )
    .ok()
    .filter(|v| v.is_object())?;
    crate::boot_phase("vite config values read again on the kept run's engine");
    Some(values)
}

/// A run the host engine kept that no host took over (a fresh host ran its
/// own resolve): the values it stored were read with configResolved hidden,
/// so they go, and the next start reads the config again.
pub fn forget_kept_run(root: &Path) {
    PARKED_ENGINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(root);
    let Some(run) = KEPT_RUNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(root)
    else {
        return;
    };
    let store = extraction_store(root);
    for key in &run.keys {
        store.forget(&run.vite, &run.command, key);
    }
}

/// Drops what [`store_resolved_values`] holds for `root` in this process,
/// so its next read is the store's (tests of the stored copy).
#[doc(hidden)]
pub fn forget_resolved_values(root: &Path) {
    RESOLVED_VALUES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(r, _, _), _| r != root);
}

/// The config's values as its host read them after the configResolved hooks
/// (Vite runs those on the resolved config it then serves from), over what
/// the run it took over stored: stored again under the same keys. Whether
/// they changed, so the caller reads its config again.
pub fn store_resolved_values(root: &Path, values: &serde_json::Value) -> bool {
    let Some(run) = KEPT_RUNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(root)
    else {
        return false;
    };
    let (Some(stored), Some(fresh)) = (run.json.as_object(), values.as_object()) else {
        return false;
    };
    let mut merged = stored.clone();
    for (key, value) in fresh {
        if !key.starts_with("__") {
            merged.insert(key.clone(), value.clone());
        }
    }
    if &merged == stored {
        return false;
    }
    let json = serde_json::Value::Object(merged);
    let store = extraction_store(root);
    let mut held = RESOLVED_VALUES.lock().unwrap_or_else(|e| e.into_inner());
    for key in &run.keys {
        store_extraction(&store, &run.vite, &run.command, key, &json, &run.stderr);
        // Read from here this start, a store that declined the entry included.
        held.insert(
            (root.to_path_buf(), run.command.clone(), key.clone()),
            json.clone(),
        );
    }
    true
}

/// [`store_resolved_values`]' values, for this process's next read of the
/// same config (by root, command and store key).
type HeldValues = std::collections::HashMap<(PathBuf, String, String), serde_json::Value>;
static RESOLVED_VALUES: std::sync::LazyLock<std::sync::Mutex<HeldValues>> =
    std::sync::LazyLock::new(Default::default);

/// A static read the boot's plugin count took, held for the config load that
/// follows it, keyed like [`RESOLVED_VALUES`] on (root, command, mode). Taken
/// once: a load after it reads afresh, as a restart's must.
type StaticHandoff = std::collections::HashMap<(PathBuf, String, String), serde_json::Value>;
static STATIC_HANDOFF: std::sync::LazyLock<std::sync::Mutex<StaticHandoff>> =
    std::sync::LazyLock::new(Default::default);

fn handoff_key(root: &Path, command: &str, mode: &str) -> (PathBuf, String, String) {
    (root.to_path_buf(), command.to_string(), mode.to_string())
}

/// The static read [`cached_active_plugins`] held for this (root, command,
/// mode), if one is waiting.
fn take_static_handoff(root: &Path, command: &str, mode: &str) -> Option<serde_json::Value> {
    STATIC_HANDOFF
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&handoff_key(root, command, mode))
}

type EngineRuns = std::collections::HashMap<PathBuf, Option<(String, String)>>;
static ENGINE_RUN: std::sync::LazyLock<std::sync::Mutex<EngineRuns>> =
    std::sync::LazyLock::new(Default::default);

/// Whether the host engine offered for `root` may become its host for
/// `command` and `mode`: untouched by the extraction, or holding a run for
/// exactly those. A realm the config already ran in otherwise gets no host
/// (its module state would see the config twice); the caller starts a fresh
/// engine.
pub fn host_engine_reusable(root: &Path, command: &str, mode: &str) -> bool {
    match ENGINE_RUN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(root)
    {
        None => true,
        Some(Some((c, m))) => c == command && m == mode,
        Some(None) => false,
    }
}

fn take_host_engine(root: &Path) -> Option<std::sync::Arc<oj_js::JsEngine>> {
    HOST_ENGINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(root)
}

/// `export` of `module` on `engine`, blocking (a scoped thread inside tokio).
fn run_on_engine(
    engine: &oj_js::JsEngine,
    module: &Path,
    export: &str,
    payload: serde_json::Value,
    deadline: Option<std::time::Duration>,
) -> Result<serde_json::Value, oj_js::EngineError> {
    let run = move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| oj_js::EngineError::Boot(e.to_string()))?;
        rt.block_on(engine.call(
            module.to_string_lossy().into_owned(),
            export,
            vec![payload],
            deadline,
        ))
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|s| {
            s.spawn(run)
                .join()
                .expect("extraction thread must not panic")
        })
    } else {
        run()
    }
}

/// The `--result` file of an `oj engine-job` run, encoding the exact [`oj_js::EngineError`].
/// A file, not stdout, so job code that prints cannot corrupt the channel.
pub fn engine_job_envelope(
    outcome: &Result<serde_json::Value, oj_js::EngineError>,
) -> serde_json::Value {
    match outcome {
        Ok(value) => serde_json::json!({ "ok": true, "value": value }),
        Err(e) => {
            let (kind, message) = match e {
                oj_js::EngineError::Boot(m) => ("boot", m.clone()),
                oj_js::EngineError::Js(m) => ("js", m.clone()),
                oj_js::EngineError::MemoryLimit => ("memory", String::new()),
                oj_js::EngineError::Deadline => ("deadline", String::new()),
                oj_js::EngineError::Interrupted(m) => ("interrupted", m.clone()),
                oj_js::EngineError::Closed => ("closed", String::new()),
            };
            serde_json::json!({ "ok": false, "kind": kind, "message": message })
        }
    }
}

pub(crate) fn engine_job_outcome(
    envelope: serde_json::Value,
) -> Result<serde_json::Value, oj_js::EngineError> {
    if envelope.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        return Ok(envelope
            .get("value")
            .cloned()
            .unwrap_or(serde_json::Value::Null));
    }
    let message = envelope
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    Err(match envelope.get("kind").and_then(|v| v.as_str()) {
        Some("js") => oj_js::EngineError::Js(message),
        Some("memory") => oj_js::EngineError::MemoryLimit,
        Some("deadline") => oj_js::EngineError::Deadline,
        Some("interrupted") => oj_js::EngineError::Interrupted(message),
        Some("closed") => oj_js::EngineError::Closed,
        _ => oj_js::EngineError::Boot(message),
    })
}

pub(crate) fn run_engine_job_subprocess(
    exe: &Path,
    root: &Path,
    module: &Path,
    export: &str,
    payload: &serde_json::Value,
    deadline: Option<std::time::Duration>,
) -> Result<serde_json::Value, oj_js::EngineError> {
    static JOB_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = JOB_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let result_file =
        std::env::temp_dir().join(format!("oj-engine-job-{}-{seq}.json", std::process::id()));
    let boot = |m: String| oj_js::EngineError::Boot(m);
    // Inheriting the parent's cwd fails the spawn with ENOENT when that dir was
    // deleted (hosts chdir at boot); a missing root falls back to the temp dir.
    let job_cwd = if root.is_dir() {
        root.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    let mut child = std::process::Command::new(exe)
        .arg("engine-job")
        .current_dir(&job_cwd)
        .arg(module)
        .arg("--root")
        .arg(root)
        .arg("--export")
        .arg(export)
        .arg("--timeout-secs")
        // 0 = unbounded; a bounded job's child enforces the deadline itself.
        .arg(deadline.map_or(0, |t| t.as_secs().max(1)).to_string())
        .arg("--result")
        .arg(&result_file)
        .env(PARENT_PID_ENV, std::process::id().to_string())
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| {
            boot(format!(
                "could not run the engine job child (cwd {}): {e}",
                job_cwd.display()
            ))
        })?;
    // Vite loads the config and runs the optimizer in-process, so neither
    // outlives the server. Registered, the child dies in the dev server's
    // shutdown or restart sweep; unregistered, it ran until its parent poll
    // noticed, up to 200ms of writes into the app's code cache.
    let _registered = RegisteredChild::new(child.id());
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let sent = serde_json::to_string(payload)
            .map_err(|e| boot(format!("engine job payload: {e}")))
            .map(|json| stdin.write_all(json.as_bytes()));
        // Dropping closes the pipe; the child's read_to_string completes.
        drop(stdin);
        let failed = match sent {
            Ok(Ok(())) => None,
            // The pipe broke: the child is gone, or going, before it read its
            // payload. How it ended says more than the write's error does, so
            // a child that was killed or crashed is classified below like one
            // that ended after reading; its pipe closes just before it can be
            // reaped, hence the short wait.
            Ok(Err(e)) => match exited_within(&mut child, PAYLOAD_EXIT_GRACE) {
                Some(status) if !status.success() => None,
                _ => Some(boot(format!("engine job payload: {e}"))),
            },
            Err(e) => Some(e),
        };
        if let Some(e) = failed {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&result_file);
            return Err(e);
        }
    }
    // A bounded job's child enforces the deadline itself; the grace covers
    // spawn and result writing, then a wedged child is killed. An unbounded
    // job waits however long the work takes (Vite's shape for config loading
    // and the pre-bundle) and logs progress so a hang is visible.
    let started = std::time::Instant::now();
    let kill_at = deadline.map(|t| started + t + std::time::Duration::from_secs(15));
    let mut next_log = started + std::time::Duration::from_secs(30);
    let exited = child_exit_signal(&child);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if kill_at.is_some_and(|at| std::time::Instant::now() >= at) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&result_file);
                return Err(oj_js::EngineError::Deadline);
            }
            Ok(None) => {
                let now = std::time::Instant::now();
                if kill_at.is_none() && now >= next_log {
                    eprintln!(
                        "oj: the {export} engine job is still running ({}s)…",
                        started.elapsed().as_secs()
                    );
                    next_log += std::time::Duration::from_secs(30);
                }
                let wake = kill_at.map_or(next_log, |at| at.min(next_log));
                let _ = exited.recv_timeout(wake.saturating_duration_since(now).min(EXIT_NAP));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&result_file);
                return Err(boot(format!(
                    "could not wait for the engine job child: {e}"
                )));
            }
        }
    };
    let envelope = std::fs::read_to_string(&result_file);
    let _ = std::fs::remove_file(&result_file);
    if let Some(signal) = killed_by(&status) {
        // A signal sent from outside the job: the kernel's memory killer, a
        // supervisor stopping the process group, a sweep. The job itself did
        // nothing wrong, so the caller may run it again. A fault the child
        // raised on itself (SIGSEGV, SIGABRT, ...) is a crash, below.
        return Err(oj_js::EngineError::Interrupted(format!(
            "the engine job child was killed by {}",
            signal_name(signal)
        )));
    }
    if !status.success() {
        // A crash means an addon or engine took the child down instead of the caller.
        return Err(boot(format!("the engine job child died: {status}")));
    }
    let envelope = envelope.map_err(|e| boot(format!("engine job result: {e}")))?;
    let envelope: serde_json::Value =
        serde_json::from_str(&envelope).map_err(|e| boot(format!("engine job result: {e}")))?;
    engine_job_outcome(envelope)
}

/// How long a child whose payload pipe broke gets to finish exiting.
const PAYLOAD_EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// The exit status of `child` if it ends within `grace`, reaping it.
fn exited_within(
    child: &mut std::process::Child,
    grace: std::time::Duration,
) -> Option<std::process::ExitStatus> {
    let until = std::time::Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if std::time::Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            _ => return None,
        }
    }
}

/// An engine job child in the shutdown sweep's registry until it is reaped.
struct RegisteredChild(u32);

impl RegisteredChild {
    fn new(pid: u32) -> Self {
        crate::register_child(pid);
        Self(pid)
    }
}

impl Drop for RegisteredChild {
    fn drop(&mut self) {
        crate::unregister_child(self.0);
    }
}

/// The signal that ended `status`, if it is one other processes send to end
/// a process: SIGHUP, SIGINT, SIGKILL, SIGTERM (the same numbers on every
/// unix). The rest are faults a process raises on itself (SIGSEGV, SIGBUS,
/// SIGILL, SIGABRT, SIGTRAP, ...): an addon or the engine crashing, which
/// running the job again would only repeat.
#[cfg(unix)]
fn killed_by(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status
        .signal()
        .filter(|signal| matches!(signal, 1 | 2 | 9 | 15))
}

#[cfg(not(unix))]
fn killed_by(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

/// `SIGKILL (signal 9)`: the name a reader knows, with the number for the rest.
pub(crate) fn signal_name(signal: i32) -> String {
    let name = match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => return format!("signal {signal}"),
    };
    format!("{name} (signal {signal})")
}

/// Longest sleep between exit checks. Unix wakes on exit itself, so it only
/// bounds how late the deadline and progress checks run.
#[cfg(unix)]
const EXIT_NAP: std::time::Duration = std::time::Duration::MAX;
#[cfg(not(unix))]
const EXIT_NAP: std::time::Duration = std::time::Duration::from_millis(25);

/// Fires once `child` has exited, without reaping it: the zombie keeps the pid,
/// so the caller can still kill and `wait` the `Child` it owns.
fn child_exit_signal(child: &std::process::Child) -> std::sync::mpsc::Receiver<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    #[cfg(unix)]
    {
        let pid = child.id();
        let _ = std::thread::Builder::new()
            .name("oj-job-wait".into())
            .spawn(move || {
                loop {
                    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                    let rc = unsafe {
                        libc::waitid(
                            libc::P_PID,
                            pid as libc::id_t,
                            &mut info,
                            libc::WEXITED | libc::WNOWAIT,
                        )
                    };
                    if rc == 0
                        || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                    {
                        break;
                    }
                }
                let _ = tx.send(());
            });
    }
    #[cfg(not(unix))]
    {
        let _ = child;
        std::mem::forget(tx);
    }
    rx
}

/// Evaluate the app's `vite.config` for `command` ("serve" | "build") and `mode`.
/// Function configs branch on both, so a build must be extracted as a build.
pub fn extract_vite_values(
    root: &Path,
    config: Option<&Path>,
    command: &str,
    mode: &str,
) -> Option<ViteValues> {
    extract_vite_values_with(root, config, command, mode, true)
}

/// `mode_explicit`: false when `mode` is only the command's default (no CLI
/// `--mode`), which lets a `mode` named in the config file win, as in Vite.
pub(crate) fn extract_vite_values_with(
    root: &Path,
    config: Option<&Path>,
    command: &str,
    mode: &str,
    mode_explicit: bool,
) -> Option<ViteValues> {
    // Unbounded, as Vite's own config load is: a slow config evaluation
    // delays boot (with progress logged) instead of losing its values.
    extract_vite_values_timed(root, config, command, mode, mode_explicit, None)
}

/// Keyed per (config, command, mode); a default-mode evaluation gets its own
/// key. `worker` options reach only a build's worker bundles, which an SPA
/// build makes without them (the Start build applies them, dev bundles none),
/// so only an SPA build warns; its stderr is cached apart.
fn extraction_mode_key(root: &Path, mode: &str, mode_explicit: bool, spa_build: bool) -> String {
    let mut key = if mode_explicit {
        mode.to_string()
    } else {
        format!("{mode}@default")
    };
    if let Some(cli) = cli_inline(root) {
        key.push_str(&format!("@cli={cli}"));
    }
    if spa_build {
        format!("{key}@spa-build")
    } else {
        key
    }
}

/// The active plugin count the last dev extraction of this config recorded,
/// while its inputs are unchanged: known before the config is evaluated
/// again, so a boot that needs no plugin host never starts its engine.
pub(crate) fn cached_active_plugins(
    root: &Path,
    config: Option<&Path>,
    mode: &str,
) -> Option<usize> {
    if plugins_file(root).is_some() {
        return None;
    }
    let vite = vite_config_file(root, config)?;
    if let Some(json) = super::static_config::static_extraction(root, &vite, "serve", mode) {
        let active = json.get("activePlugins")?.as_u64().map(|n| n as usize);
        STATIC_HANDOFF
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(handoff_key(root, "serve", mode), json);
        return active;
    }
    let hit = extraction_store(root).lookup(
        &vite,
        "serve",
        &extraction_mode_key(root, mode, true, false),
    )?;
    let json: serde_json::Value = serde_json::from_str(&hit.output).ok()?;
    json.get("activePlugins")?.as_u64().map(|n| n as usize)
}

/// Why an evaluation of the config produced no values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExtractionError {
    /// The config failed: it threw, hit its bound, or could not be read. Its
    /// cause is already printed. Running it again changes nothing.
    Failed,
    /// The process evaluating it was killed by a signal before it finished:
    /// the kernel's memory killer, a supervisor stopping a process group, a
    /// sweep. Says what killed it. The config itself did not fail.
    Interrupted(String),
}

impl std::fmt::Display for ExtractionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed => f.write_str("the config failed to evaluate"),
            Self::Interrupted(why) => write!(f, "the config evaluation was interrupted: {why}"),
        }
    }
}

/// [`extract_vite_values_with`] with the evaluation bound explicit (tests).
pub(crate) fn extract_vite_values_timed(
    root: &Path,
    config: Option<&Path>,
    command: &str,
    mode: &str,
    mode_explicit: bool,
    timeout: Option<std::time::Duration>,
) -> Option<ViteValues> {
    extraction(root, config, command, mode, mode_explicit, timeout, false)
        .ok()
        .map(|(v, _)| v)
}

/// A restart's evaluation: always fresh, as Vite's restartServer resolves the
/// config again whatever it read, and stored for the next boot. With whether
/// its output differs from what the cache held.
pub(crate) fn reextract_vite_values(
    root: &Path,
    config: Option<&Path>,
    command: &str,
    mode: &str,
) -> Result<(ViteValues, bool), ExtractionError> {
    extraction(root, config, command, mode, true, None, true)
}

fn extraction(
    root: &Path,
    config: Option<&Path>,
    command: &str,
    mode: &str,
    mode_explicit: bool,
    timeout: Option<std::time::Duration>,
    fresh: bool,
) -> Result<(ViteValues, bool), ExtractionError> {
    if plugins_file(root).is_some() {
        return Err(ExtractionError::Failed);
    }
    let spa_build = command == "build" && !crate::is_tanstack_start_app(root);
    let mode_key = extraction_mode_key(root, mode, mode_explicit, spa_build);
    let mode_key = mode_key.as_str();
    let vite = vite_config_file(root, config).ok_or(ExtractionError::Failed)?;
    if !fresh {
        let held = RESOLVED_VALUES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(
                root.to_path_buf(),
                command.to_string(),
                mode_key.to_string(),
            ))
            .cloned();
        if let Some(json) = held {
            return Ok((parse_vite_values(&json), false));
        }
        let json = take_static_handoff(root, command, mode)
            .or_else(|| super::static_config::static_extraction(root, &vite, command, mode));
        if let Some(json) = json {
            crate::boot_phase("vite-extract static (no engine)");
            return Ok((parse_vite_values(&json), false));
        }
    }
    // Concurrent boot callers asking for one key wait on a single evaluation
    // and take its outcome, a failed one included, as Vite resolves the config
    // once per start. A caller arriving after it finished runs its own, and so
    // does a restart's.
    let flight = extraction_flight(&vite, command, mode_key);
    let seen = flight.finished.load(std::sync::atomic::Ordering::Acquire);
    let mut outcome = flight.outcome.lock().unwrap_or_else(|e| e.into_inner());
    if !fresh && flight.finished.load(std::sync::atomic::Ordering::Acquire) != seen {
        return outcome
            .as_ref()
            .map(|json| (parse_vite_values(json), false))
            .ok_or(ExtractionError::Failed);
    }
    let ran = run_extraction(
        root,
        &vite,
        command,
        mode,
        mode_explicit,
        mode_key,
        spa_build,
        timeout,
        fresh,
    );
    *outcome = ran.as_ref().ok().map(|(json, _)| json.clone());
    flight
        .finished
        .fetch_add(1, std::sync::atomic::Ordering::Release);
    ran.map(|(json, changed)| (parse_vite_values(&json), changed))
}

/// A dev boot's reading of `vite` both ways: Rust's (None when it declines
/// the config) and a fresh engine evaluation, for the parity test.
/// Rust's reading of `vite` alone (None when it declines), for tests of
/// what it declines before evaluation could run.
#[doc(hidden)]
pub fn static_extraction(root: &Path, vite: &Path) -> Option<serde_json::Value> {
    super::static_config::static_extraction(root, vite, "serve", "development")
}

/// Why Rust's reading of `vite` declines it, when it does.
#[doc(hidden)]
pub fn static_extraction_declined(root: &Path, vite: &Path) -> Option<String> {
    super::static_config::read_any(root, vite, "serve", "development").err()
}

#[doc(hidden)]
pub fn static_and_engine_extraction(
    root: &Path,
    vite: &Path,
) -> (Option<serde_json::Value>, Option<serde_json::Value>) {
    let read = super::static_config::static_extraction(root, vite, "serve", "development");
    let mode_key = extraction_mode_key(root, "development", true, false);
    let evaluated = run_extraction(
        root,
        vite,
        "serve",
        "development",
        true,
        &mode_key,
        false,
        None,
        true,
    )
    .ok()
    .map(|(json, _)| json);
    (read, evaluated)
}

/// One evaluation of the config's values: the store's copy when it has one
/// (unless `fresh`), else the extractor run in an engine (and stored), with
/// whether its output differs from the store's. `None` when the config fails
/// to evaluate.
#[allow(clippy::too_many_arguments)]
fn run_extraction(
    root: &Path,
    vite: &Path,
    command: &str,
    mode: &str,
    mode_explicit: bool,
    mode_key: &str,
    spa_build: bool,
    timeout: Option<std::time::Duration>,
    fresh: bool,
) -> Result<(serde_json::Value, bool), ExtractionError> {
    let store = extraction_store(root);
    let mut held = None;
    if let Some(hit) = store.lookup(vite, command, mode_key) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&hit.output) {
            if fresh {
                held = Some(json);
            } else {
                print_extraction_stderr(&hit.stderr);
                let _ = CONFIG_DEPS.set(hit.deps);
                crate::boot_phase("vite-extract cache hit");
                return Ok((json, false));
            }
        }
    }
    let cache = oj_cache::cache_root(root);
    let _ = std::fs::create_dir_all(&cache);
    let script = materialize_extract_script(&cache).ok_or(ExtractionError::Failed)?;
    let mut payload = serde_json::json!({
        "vite": vite.to_string_lossy(),
        "root": root.to_string_lossy(),
        "command": command,
        "mode": mode,
        "modeKind": if mode_explicit { "explicit" } else { "default" },
        "spaBuild": spa_build,
        "cacheDir": cache.to_string_lossy(),
    });
    // A fresh evaluation supersedes what this process held for the root.
    forget_resolved_values(root);
    // Vite's config hooks see the command line's values, whichever engine runs.
    payload["cliInline"] = cli_inline(root).unwrap_or_else(|| serde_json::json!({}));
    let host = take_host_engine(root);
    if host.is_some() {
        payload["keep"] = true.into();
    }
    // The result is the call's return value: config code that prints cannot corrupt it.
    let ran = match &host {
        Some(engine) => run_on_engine(engine, &script, "extract", payload, timeout),
        None => run_engine_job(root, &script, "extract", payload, timeout),
    };
    if host.is_some() {
        // What the host engine now holds: a kept run for this command and
        // mode, or a realm the config already ran in that no host may take.
        let kept = ran.as_ref().ok().and_then(|json| {
            let k = json.get("__kept")?;
            Some((
                k.get("command")?.as_str()?.to_string(),
                k.get("mode")?.as_str()?.to_string(),
            ))
        });
        ENGINE_RUN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(root.to_path_buf(), kept);
    }
    let json = match ran {
        Ok(json) => json,
        Err(oj_js::EngineError::Deadline) => {
            eprintln!(
                "oj: extracting {}: the config evaluation hit its bound and was killed",
                vite.display(),
            );
            return Err(ExtractionError::Failed);
        }
        Err(oj_js::EngineError::Interrupted(why)) => {
            eprintln!(
                "oj: extracting {}: the config evaluation was interrupted: {why}",
                vite.display(),
            );
            return Err(ExtractionError::Interrupted(why));
        }
        Err(e) => {
            eprintln!("oj: extracting {}: {e}", vite.display());
            return Err(ExtractionError::Failed);
        }
    };
    // Everything the evaluation wrote to stderr, captured inside the engine.
    let stderr = json
        .get("__stderr")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    print_extraction_stderr(&stderr);
    // `__ok: false` means the config failed to evaluate (cause already in stderr).
    // Never parse that into an empty ViteValues; return None.
    if json.get("__ok").and_then(|v| v.as_bool()) != Some(true) {
        return Err(ExtractionError::Failed);
    }
    // Whether the host took the run over is this start's alone.
    let kept = json.get("__kept").is_some();
    let mut json = json;
    if let Some(o) = json.as_object_mut() {
        o.remove("__kept");
    }
    store_extraction(&store, vite, command, mode_key, &json, &stderr);
    let mut keys = vec![mode_key.to_string()];
    // A default mode the config named itself resolved under that mode, as
    // Vite resolves once (`mode = inline.mode || config.mode`): a reload
    // under it reads this evaluation instead of running the config again.
    if !mode_explicit {
        if let Some(named) = json
            .get("mode")
            .and_then(|m| m.as_str())
            .filter(|m| *m != mode)
        {
            let key = extraction_mode_key(root, named, true, spa_build);
            store_extraction(&store, vite, command, &key, &json, &stderr);
            keys.push(key);
        }
    }
    if kept {
        KEPT_RUNS.lock().unwrap_or_else(|e| e.into_inner()).insert(
            root.to_path_buf(),
            KeptRun {
                vite: vite.to_path_buf(),
                command: command.to_string(),
                keys,
                json: json.clone(),
                stderr: stderr.clone(),
            },
        );
    }
    EXTRACTION_RAN_FRESH.store(true, std::sync::atomic::Ordering::Relaxed);
    crate::boot_phase("vite-extract cache miss (engine ran)");
    let mut output = json.clone();
    if let Some(obj) = output.as_object_mut() {
        obj.remove("__stderr");
    }
    let changed = held.as_ref() != Some(&output);
    Ok((json, changed))
}

/// One (config, command, mode) extraction key in this process: the lock its
/// evaluations run under, how many have finished, and the last one's outcome.
#[derive(Default)]
struct ExtractionFlight {
    finished: std::sync::atomic::AtomicU64,
    outcome: std::sync::Mutex<Option<serde_json::Value>>,
}

fn extraction_flight(
    vite: &Path,
    command: &str,
    mode_key: &str,
) -> std::sync::Arc<ExtractionFlight> {
    type Flights = std::collections::HashMap<String, std::sync::Arc<ExtractionFlight>>;
    static FLIGHTS: std::sync::LazyLock<std::sync::Mutex<Flights>> =
        std::sync::LazyLock::new(Default::default);
    let key = format!("{}\0{command}\0{mode_key}", vite.display());
    FLIGHTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key)
        .or_default()
        .clone()
}

/// Writes the extractor script into `cache`. Extractions run concurrently at
/// boot, so it lands via rename: a plain write truncates it under a concurrent
/// engine's import.
fn materialize_extract_script(cache: &Path) -> Option<PathBuf> {
    static EXTRACT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = EXTRACT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    super::ensure_asset(cache, "vite-config-node.mjs", super::VITE_CONFIG_NODE_JS).ok()?;
    super::ensure_asset(cache, "native-plugins.mjs", super::NATIVE_PLUGINS_JS).ok()?;
    let script = cache.join("oj-vite-extract.mjs");
    if std::fs::read(&script).ok().as_deref() != Some(VITE_EXTRACT_JS.as_bytes()) {
        let tmp = cache.join(format!(
            "oj-vite-extract-{}-{seq}.tmp.mjs",
            std::process::id()
        ));
        std::fs::write(&tmp, VITE_EXTRACT_JS).ok()?;
        std::fs::rename(&tmp, &script).ok()?;
    }
    Some(script)
}

/// Records `__deps` and caches the result under the same (config, command,
/// mode_key) the lookup uses; a default-mode evaluation must not masquerade as
/// the explicit-mode entry.
fn store_extraction(
    store: &oj_cache::config_extract::ConfigExtractStore,
    vite: &Path,
    command: &str,
    mode_key: &str,
    json: &serde_json::Value,
    stderr: &str,
) {
    let deps: Vec<PathBuf> = json
        .get("__deps")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|d| d.as_str().map(PathBuf::from))
                .collect()
        })
        .unwrap_or_default();
    let _ = CONFIG_DEPS.set(deps.clone());
    if extraction_deps_truncated(json) {
        // Read recorder hit its cap: `__deps` is incomplete, so serve the
        // result but never cache it.
        eprintln!(
            "oj: extracting {}: the config evaluation read more config-shaped files than the recorder tracks; result not cached",
            vite.display()
        );
        return;
    }
    // Stderr transcript lives in its own field, not inside the cached output.
    let mut stored = json.clone();
    if let Some(obj) = stored.as_object_mut() {
        obj.remove("__stderr");
    }
    let env_reads = env_reads_of(json);
    store.store(
        vite,
        command,
        mode_key,
        &deps,
        &env_reads,
        &stored.to_string(),
        stderr,
    );
}

/// The env the evaluation read (`__envReads`, `__envProbed`, `__envListed`,
/// `__envEnumerated`, `__envPrefixes` from vite-extract.mjs), which the
/// cache stamps: values for what was read, presence and names for what was
/// probed and listed.
fn env_reads_of(json: &serde_json::Value) -> oj_cache::config_extract::EnvReads {
    let strings = |key: &str| -> Vec<String> {
        json.get(key)
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    oj_cache::config_extract::EnvReads {
        names: strings("__envReads"),
        probed: strings("__envProbed"),
        prefixes: strings("__envPrefixes"),
        listed: json.get("__envListed").and_then(|v| v.as_bool()) == Some(true),
        enumerated: json.get("__envEnumerated").and_then(|v| v.as_bool()) == Some(true),
    }
}

/// Whether any config extraction ran the engine (cache miss): caches derived
/// from the evaluated config (the deps pre-seed stamp) must not serve either.
pub(crate) static EXTRACTION_RAN_FRESH: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn extraction_ran_fresh() -> bool {
    EXTRACTION_RAN_FRESH.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether the extractor's read recorder overflowed (`__depsTruncated`): the
/// dep list is incomplete and the extraction must not be cached under it.
pub(crate) fn extraction_deps_truncated(json: &serde_json::Value) -> bool {
    json.get("__depsTruncated").and_then(|v| v.as_bool()) == Some(true)
}

/// Extractor stderr, printed once per process: the config is loaded several
/// times per dev session, each replaying the cached stderr; Vite prints once.
pub(crate) fn print_extraction_stderr(stderr: &str) {
    let fresh = unseen_extraction_lines(stderr);
    if !fresh.is_empty() {
        eprint!("{fresh}");
    }
}

pub(crate) fn unseen_extraction_lines(stderr: &str) -> String {
    static SEEN: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
        std::sync::Mutex::new(None);
    let mut guard = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = guard.get_or_insert_with(std::collections::HashSet::new);
    let mut out = String::new();
    for line in stderr.lines() {
        if line.trim().is_empty() || seen.insert(line.to_string()) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Extraction cache key: oj version, engine marker ("deno"), the hashes of the
/// extract script and of native-plugins.mjs (which decides what counts as
/// hosted and what a source-tags plugin is), and the observable env; entries
/// from another engine era must never serve.
pub(crate) fn extraction_store(root: &Path) -> oj_cache::config_extract::ConfigExtractStore {
    oj_cache::config_extract::ConfigExtractStore::new(
        root,
        &format!(
            "{}:deno:{}:{}:{}",
            env!("CARGO_PKG_VERSION"),
            blake3::hash(VITE_EXTRACT_JS.as_bytes()).to_hex(),
            blake3::hash(super::NATIVE_PLUGINS_JS.as_bytes()).to_hex(),
            extraction_env_hash(
                oj_env::get()
                    .vars()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            )
        ),
    )
}

/// Env a vite.config can observe (`VITE_*`, `NODE_ENV`), hashed into the cache
/// key so an env change re-evaluates instead of serving stale values.
pub fn extraction_env_hash(vars: impl Iterator<Item = (String, String)>) -> String {
    let mut relevant: Vec<(String, String)> = vars
        .filter(|(k, _)| k == "NODE_ENV" || k.starts_with("VITE_"))
        .collect();
    relevant.sort();
    let mut hasher = blake3::Hasher::new();
    for (k, v) in relevant {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update(&[0]);
    }
    hasher.finalize().to_hex().to_string()
}

/// The files the config file imported, as the extractor reported them (Vite's
/// `configFileDependencies`): the dev server restarts when one changes.
pub(crate) static CONFIG_DEPS: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();

pub fn config_dependencies() -> &'static [PathBuf] {
    CONFIG_DEPS.get().map(Vec::as_slice).unwrap_or(&[])
}

fn str_field(json: &serde_json::Value, key: &str) -> Option<String> {
    json.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

fn non_null(json: &serde_json::Value, key: &str) -> Option<serde_json::Value> {
    json.get(key).filter(|v| !v.is_null()).cloned()
}

/// The string entries of an array value (non-strings skipped).
fn string_list(v: &serde_json::Value) -> Option<Vec<String>> {
    v.as_array().map(|a| {
        a.iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect()
    })
}

fn bool_or_string(v: Option<&serde_json::Value>) -> Option<oj_config::BoolOrString> {
    match v {
        Some(serde_json::Value::Bool(b)) => Some(oj_config::BoolOrString::Bool(*b)),
        Some(serde_json::Value::String(s)) => Some(oj_config::BoolOrString::Str(s.clone())),
        _ => None,
    }
}

fn string_or_list(v: Option<&serde_json::Value>) -> Option<oj_config::StringOrList> {
    match v {
        Some(serde_json::Value::String(s)) => Some(oj_config::StringOrList::One(s.clone())),
        Some(a @ serde_json::Value::Array(_)) => string_list(a).map(oj_config::StringOrList::Many),
        _ => None,
    }
}

/// `build.target` / `build.cssTarget`: engines, or `false` for no lowering.
fn build_target(v: Option<&serde_json::Value>) -> Option<oj_config::BuildTarget> {
    match v {
        Some(serde_json::Value::Bool(false)) => Some(oj_config::BuildTarget::Off),
        other => string_or_list(other).map(oj_config::BuildTarget::Targets),
    }
}

#[inline]
pub(crate) fn parse_vite_values(json: &serde_json::Value) -> ViteValues {
    ViteValues {
        base: str_field(json, "base"),
        public_dir: match json.get("publicDir") {
            Some(serde_json::Value::String(s)) => Some(oj_config::BoolOrString::Str(s.clone())),
            Some(serde_json::Value::Bool(false)) => Some(oj_config::BoolOrString::Bool(false)),
            _ => None,
        },
        cache_dir: str_field(json, "cacheDir"),
        port: json.get("port").and_then(|v| v.as_u64()).map(|p| p as u16),
        host: str_field(json, "host"),
        origin: str_field(json, "origin"),
        hmr_disabled: json.get("hmr").and_then(|v| v.as_bool()) == Some(false),
        fs_allow: json.get("fsAllow").and_then(string_list),
        fs_strict: json.get("fsStrict").and_then(|v| v.as_bool()),
        watch_ignored: json.get("watchIgnored").and_then(string_list),
        define: json.get("define").and_then(|v| v.as_object()).cloned(),
        alias: json.get("alias").and_then(|v| v.as_object()).cloned(),
        headers: json.get("headers").and_then(|v| v.as_object()).cloned(),
        rollup_options: non_null(json, "rollupOptions"),
        input: non_null(json, "input"),
        environments: json
            .get("environments")
            .and_then(|v| v.as_object())
            .cloned(),
        json: non_null(json, "json"),
        assets_inline_limit: json.get("assetsInlineLimit").and_then(|v| v.as_u64()),
        assets_inline_limit_fn: json.get("assetsInlineLimitFn").and_then(|v| v.as_bool())
            == Some(true),
        render_built_url_fn: json
            .get("experimental")
            .and_then(|e| e.get("renderBuiltUrlFn"))
            .and_then(|v| v.as_bool())
            == Some(true),
        assets_inline_limit_envs: json
            .get("assetsInlineLimitEnvs")
            .and_then(|v| v.as_object())
            .cloned(),
        proxy: non_null(json, "proxy"),
        dedupe: json.get("dedupe").and_then(string_list),
        client_dedupe: json.get("clientDedupe").and_then(string_list),
        ssr_dedupe: json.get("ssrDedupe").and_then(string_list),
        optimize_deps: non_null(json, "optimizeDeps"),
        build: non_null(json, "build"),
        worker_format: json
            .get("workerFormat")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        worker_rolldown_options: json
            .get("workerRolldownOptions")
            .filter(|v| v.is_object())
            .cloned(),
        oxc: non_null(json, "oxc"),
        esbuild: non_null(json, "esbuild"),
        ssr: non_null(json, "ssr"),
        mode: str_field(json, "mode"),
        resolve: non_null(json, "resolve"),
        raw_resolve: non_null(json, "rawResolve"),
        server_flags: non_null(json, "serverFlags"),
        css: non_null(json, "css"),
        env_prefix: json.get("envPrefix").and_then(string_list),
        env_dir: match json.get("envDir") {
            Some(serde_json::Value::String(dir)) => Some(oj_config::BoolOrString::Str(dir.clone())),
            Some(serde_json::Value::Bool(false)) => Some(oj_config::BoolOrString::Bool(false)),
            _ => None,
        },
        cors: non_null(json, "cors"),
        allowed_hosts: non_null(json, "allowedHosts"),
        preview: non_null(json, "preview"),
        app_type: str_field(json, "appType"),
        html: non_null(json, "html"),
        assets_include: json
            .get("assetsInclude")
            .and_then(|v| v.as_array().cloned()),
        active_plugins: json
            .get("activePlugins")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
        stylex: non_null(json, "stylex"),
        editor_hmr_gate: json
            .get("editorHmrGate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        source_tags: json
            .get("sourceTags")
            .filter(|v| v.is_object())
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        react_refresh: json
            .get("reactRefresh")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        start_router: json.get("startRouter").and_then(|v| {
            Some(oj_config::StartRouterPaths {
                routes_directory: v.get("routesDirectory")?.as_str()?.into(),
                generated_route_tree: v.get("generatedRouteTree")?.as_str()?.into(),
                options: v
                    .get("options")
                    .and_then(|o| o.as_object().cloned())
                    .unwrap_or_default(),
            })
        }),
        start_import_protection: non_null(json, "startImportProtection"),
        resolve_error: str_field(json, "resolveError"),
    }
}

#[inline]
pub fn adopt_vite_config_values(
    config: &mut oj_config::OjConfig,
    root: &Path,
    config_file: Option<&Path>,
    command: &str,
    mode: &str,
) -> Result<(), String> {
    let Some(v) = extract_vite_values(root, config_file, command, mode) else {
        return no_values_verdict(root, config_file);
    };
    merge_vite_values(config, v);
    install_assets_include(config, root);
    exclude_stylex_dependencies(config, root, command);
    Ok(())
}

/// Like `adopt_vite_config_values`, for a default `mode`: the config file's own
/// `mode` is honored and lands in `config.mode` so the caller can reload under it.
pub fn adopt_vite_config_values_default_mode(
    config: &mut oj_config::OjConfig,
    root: &Path,
    config_file: Option<&Path>,
    command: &str,
    mode: &str,
) -> Result<(), String> {
    let Some(v) = extract_vite_values_with(root, config_file, command, mode, false) else {
        return no_values_verdict(root, config_file);
    };
    merge_vite_values(config, v);
    install_assets_include(config, root);
    exclude_stylex_dependencies(config, root, command);
    Ok(())
}

/// The config's `assetsInclude` becomes the app's asset filter
/// (`oj_compiler::assets::is_included_asset`), as Vite's resolved config
/// carries the one `assetsInclude(file)` every plugin consults. A relative
/// glob resolves against the directory oj was started from, as Vite's
/// `createFilter` resolves one against the process's working directory
/// (an in-process plugin host changes the process's own to its app root).
fn install_assets_include(config: &oj_config::OjConfig, root: &Path) {
    // Read once: where no launch directory was pinned (a test process, whose
    // in-process hosts change the current directory as they come and go),
    // every app resolves against the same one.
    static STARTED_IN: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    let started_in = STARTED_IN.get_or_init(|| {
        crate::watch::STARTUP_CWD
            .get()
            .cloned()
            .or_else(|| std::env::current_dir().ok())
    });
    oj_compiler::assets::install_assets_include(
        config.assets_include.as_deref().unwrap_or(&[]),
        root,
        started_in.as_deref().unwrap_or(root),
    );
}

/// No values extracted: no vite.config means nothing to adopt, but a
/// present-but-broken one fails hard like Vite. An oj.plugins file takes
/// precedence (the extractor skips it).
fn no_values_verdict(root: &Path, config_file: Option<&Path>) -> Result<(), String> {
    if let Some(named) = config_file {
        if !named.is_file() {
            return Err(format!(
                "failed to load config from {}: --config names a file that does not exist",
                named.display()
            ));
        }
    }
    if plugins_file(root).is_none() {
        if let Some(path) = vite_config_file(root, config_file) {
            return Err(format!("failed to load config from {}", path.display()));
        }
    }
    Ok(())
}

/// The `@stylexjs/unplugin` `config` hook, which oj runs natively (the config
/// only ever sees oj's stand-in for the plugin): the app's dependencies on
/// StyleX join `optimizeDeps.exclude`. The plugin's `apply` drops it, hook
/// included, under `serve` with `devMode: 'off'`.
fn exclude_stylex_dependencies(config: &mut oj_config::OjConfig, root: &Path, command: &str) {
    let Some(stylex) = &config.vite_stylex else {
        return;
    };
    let options = stylex.get("options").cloned().unwrap_or_default();
    if command == "serve" && options.get("devMode").and_then(|v| v.as_str()) == Some("off") {
        return;
    }
    let packages = oj_stylex::plugin::dependency_packages(&options, root);
    if packages.is_empty() {
        return;
    }
    let exclude = config
        .optimize_deps
        .get_or_insert_with(Default::default)
        .exclude
        .get_or_insert_with(Vec::new);
    for package in packages {
        if !exclude.contains(&package) {
            exclude.push(package);
        }
    }
}

/// Fills every field oj's own config left unset from the vite.config values.
pub(crate) fn merge_vite_values(config: &mut oj_config::OjConfig, v: ViteValues) {
    config.vite_active_plugins = v.active_plugins;
    // oj's own config (`server.hmrGate: false`) still wins.
    if v.editor_hmr_gate {
        let server = config.server.get_or_insert_with(Default::default);
        server.hmr_gate.get_or_insert(true);
    }
    config.vite_stylex = v.stylex;
    config.vite_source_tags = v.source_tags;
    config.vite_react_refresh = v.react_refresh;
    config.vite_start_router = v.start_router;
    config.vite_start_import_protection = v.start_import_protection;
    if config.base.is_none() {
        config.base = v.base;
    }
    if config.public_dir.is_none() {
        config.public_dir = v.public_dir;
    }
    if config.cache_dir.is_none() {
        config.cache_dir = v.cache_dir;
    }
    if let Some(vdef) = v.define {
        let def = config.define.get_or_insert_with(Default::default);
        for (k, val) in vdef {
            def.entry(k).or_insert(val);
        }
    }
    if v.hmr_disabled {
        let sc = config.server.get_or_insert_with(Default::default);
        if sc.hmr.is_none() {
            sc.hmr = Some(oj_config::HmrConfig::Toggle(false));
        }
    }
    merge_server_basics(
        config,
        ServerBasics {
            port: v.port,
            host: v.host,
            origin: v.origin,
            headers: v.headers,
            fs_allow: v.fs_allow,
            fs_strict: v.fs_strict,
        },
    );
    // Unioned rather than filled-if-unset: Vite's mergeConfig concatenates
    // `server.watch.ignored` arrays, and a user list in oj's own config must
    // not displace the plugin-added ignores (`**/.wrangler/**` et al).
    if let Some(vignored) = v.watch_ignored {
        if !vignored.is_empty() {
            let sc = config.server.get_or_insert_with(Default::default);
            let watch = sc.watch.get_or_insert_with(Default::default);
            let list = watch.ignored.get_or_insert_with(Default::default);
            for glob in vignored {
                if !list.contains(&glob) {
                    list.push(glob);
                }
            }
        }
    }
    if let Some(valias) = v.alias {
        if !valias.is_empty() {
            // The resolved config's list is the one Vite matches against:
            // mergeAlias put plugin entries ahead of the user's when either
            // side is an array, and an object key a plugin set overrides the
            // user's value. It leads, in its order; what the static read had
            // and the resolved list could not carry (a regex find) follows.
            let rc = config.resolve.get_or_insert_with(Default::default);
            let written = rc.alias.take().unwrap_or_default();
            let mut list = oj_config::AliasList::default();
            for (find, replacement) in valias {
                if let Some(s) = replacement.as_str() {
                    list.insert_if_absent(find, s.to_string());
                }
            }
            for (find, replacement) in written.0 {
                list.insert_if_absent(find, replacement);
            }
            rc.alias = Some(list);
        }
    }
    if let Some(ro) = v.rollup_options {
        let build = config.build.get_or_insert_with(Default::default);
        if build.rollup_options.is_none() && build.rolldown_options.is_none() {
            build.rollup_options = Some(ro);
        }
    }
    if config.input.is_none() {
        config.input = v.input;
    }
    if let Some(environments) = v.environments {
        merge_environments(config, environments);
    }
    if let Some(vj) = v.json.as_ref().and_then(|j| j.as_object()) {
        let json = config.json.get_or_insert_with(Default::default);
        if json.named_exports.is_none() {
            json.named_exports = vj.get("namedExports").and_then(|v| v.as_bool());
        }
        if json.stringify.is_none() {
            json.stringify = vj
                .get("stringify")
                .filter(|v| v.is_boolean() || v.as_str() == Some("auto"))
                .cloned();
        }
    }
    if let Some(limit) = v.assets_inline_limit {
        let build = config.build.get_or_insert_with(Default::default);
        build.assets_inline_limit.get_or_insert(limit);
    }
    if v.assets_inline_limit_fn {
        let build = config.build.get_or_insert_with(Default::default);
        build.assets_inline_limit_fn.get_or_insert(true);
    }
    if v.render_built_url_fn {
        let experimental = config.experimental.get_or_insert_with(Default::default);
        experimental.render_built_url_fn.get_or_insert(true);
    }
    if let Some(envs) = v.assets_inline_limit_envs.filter(|e| !e.is_empty()) {
        let build = config.build.get_or_insert_with(Default::default);
        build
            .assets_inline_limit_envs
            .get_or_insert(serde_json::Value::Object(envs));
    }
    if let Some(proxy) = v.proxy {
        let sc = config.server.get_or_insert_with(Default::default);
        if sc.proxy.is_none() {
            if let Ok(map) = serde_json::from_value::<oj_config::ProxyMap>(proxy) {
                if !map.is_empty() {
                    sc.proxy = Some(map);
                }
            }
        }
    }
    if let Some(dedupe) = v.dedupe {
        if !dedupe.is_empty() {
            let rc = config.resolve.get_or_insert_with(Default::default);
            rc.dedupe.get_or_insert(dedupe);
        }
    }
    for (env, dedupe) in [("client", v.client_dedupe), ("ssr", v.ssr_dedupe)] {
        if let Some(dedupe) = dedupe.filter(|d| !d.is_empty()) {
            merge_environment_dedupe(config, env, dedupe);
        }
    }
    if let Some(od) = v.optimize_deps {
        merge_optimize_deps(config, od);
    }
    if let Some(vb) = v.build.as_ref().and_then(|b| b.as_object()) {
        merge_build_block(config.build.get_or_insert_with(Default::default), vb);
    }
    if let Some(format) = v.worker_format {
        let worker = config.worker.get_or_insert_with(Default::default);
        if worker.format.is_none() {
            worker.format = Some(format);
        }
    }
    if let Some(options) = v.worker_rolldown_options {
        let worker = config.worker.get_or_insert_with(Default::default);
        if worker.rolldown_options.is_none() && worker.rollup_options.is_none() {
            worker.rolldown_options = Some(options);
        }
    }
    if v.cors.is_some() || v.allowed_hosts.is_some() {
        let sc = config.server.get_or_insert_with(Default::default);
        if sc.cors.is_none() {
            sc.cors = v.cors.and_then(|c| serde_json::from_value(c).ok());
        }
        if sc.allowed_hosts.is_none() {
            sc.allowed_hosts = v.allowed_hosts.and_then(|a| serde_json::from_value(a).ok());
        }
    }
    if let Some(preview) = v.preview {
        merge_preview(config, preview);
    }
    // Before the server flags: a top-level `appType` wins over theirs.
    if config.app_type.is_none() {
        config.app_type = v.app_type;
    }
    if config.oxc.is_none() {
        config.oxc = v.oxc;
    }
    if config.html.is_none() {
        config.html = v.html.and_then(|h| serde_json::from_value(h).ok());
    }
    if config.esbuild.is_none() {
        config.esbuild = v.esbuild;
    }
    merge_ssr_block(config, v.ssr);
    if config.mode.is_none() {
        config.mode = v.mode;
    }
    if let Some(vr) = v.resolve.as_ref().and_then(|r| r.as_object()) {
        merge_resolve_block(config.resolve.get_or_insert_with(Default::default), vr);
    }
    if config.raw_resolve.is_none() {
        config.raw_resolve = v
            .raw_resolve
            .and_then(|r| serde_json::from_value::<oj_config::ResolveConfig>(r).ok());
    }
    if let Some(sf) = v.server_flags.as_ref().and_then(|s| s.as_object()) {
        merge_server_flags(config, sf);
    }
    if let Some(css) = v.css.as_ref() {
        merge_css(config, css);
    }
    if config.assets_include.is_none() {
        if let Some(a) = v.assets_include.filter(|a| !a.is_empty()) {
            config.assets_include = Some(a);
        }
    }
    // An empty list is a choice (expose nothing), not the unset default.
    if config.env_prefix.is_none() {
        if let Some(p) = v.env_prefix {
            config.env_prefix = Some(oj_config::StringOrList::Many(p));
        }
    }
    if config.env_dir.is_none() {
        config.env_dir = v.env_dir;
    }
    // With the entries known: the top-level or environment `input` as the
    // build's `rolldownOptions.input` where that names none.
    oj_config::resolve_build_input(config);
}

/// Each environment's resolved `build` values and `input` (see
/// `extractEnvironments` in vite-extract.mjs) under
/// `environments.<name>`, a key the config file set left as it is.
fn merge_environments(
    config: &mut oj_config::OjConfig,
    environments: serde_json::Map<String, serde_json::Value>,
) {
    use serde_json::{Map, Value};
    for (name, env) in environments {
        let Value::Object(env) = env else {
            continue;
        };
        let slot = config
            .environments
            .get_or_insert_with(Default::default)
            .entry(name)
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(slot) = slot.as_object_mut() else {
            continue;
        };
        for (key, value) in env {
            match (key.as_str(), value) {
                ("build", Value::Object(build)) => {
                    let own = slot
                        .entry("build")
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(own) = own.as_object_mut() {
                        for (field, value) in build {
                            own.entry(field).or_insert(value);
                        }
                    }
                }
                (_, value) => {
                    slot.entry(key).or_insert(value);
                }
            }
        }
    }
}

/// The vite.config's `server.{port,host,origin,headers,fs.allow,fs.strict}`.
struct ServerBasics {
    port: Option<u16>,
    host: Option<String>,
    origin: Option<String>,
    headers: Option<serde_json::Map<String, serde_json::Value>>,
    fs_allow: Option<Vec<String>>,
    fs_strict: Option<bool>,
}

fn merge_server_basics(config: &mut oj_config::OjConfig, v: ServerBasics) {
    if v.port.is_none()
        && v.host.is_none()
        && v.origin.is_none()
        && v.headers.is_none()
        && v.fs_allow.is_none()
        && v.fs_strict.is_none()
    {
        return;
    }
    let sc = config.server.get_or_insert_with(Default::default);
    if sc.port.is_none() {
        sc.port = v.port;
    }
    if sc.host.is_none() {
        sc.host = v.host;
    }
    if sc.origin.is_none() {
        sc.origin = v.origin;
    }
    if v.fs_allow.is_some() || v.fs_strict.is_some() {
        let fs = sc.fs.get_or_insert_with(Default::default);
        fs.allow = fs.allow.take().or(v.fs_allow);
        fs.strict = fs.strict.or(v.fs_strict);
    }
    if sc.headers.is_none() {
        if let Some(vheaders) = v.headers {
            let map = vheaders
                .into_iter()
                .filter_map(|(k, val)| val.as_str().map(|s| (k, s.to_string())))
                .collect::<std::collections::BTreeMap<_, _>>();
            if !map.is_empty() {
                sc.headers = Some(map);
            }
        }
    }
}

/// Adds `dedupe` to `environments.<env>.resolve.dedupe`, after what the
/// config file lists there.
fn merge_environment_dedupe(config: &mut oj_config::OjConfig, env: &str, dedupe: Vec<String>) {
    use serde_json::{Map, Value};
    let environment = config
        .environments
        .get_or_insert_with(Default::default)
        .entry(env.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(environment) = environment.as_object_mut() else {
        return;
    };
    let resolve = environment
        .entry("resolve")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(resolve) = resolve.as_object_mut() else {
        return;
    };
    let list = resolve
        .entry("dedupe")
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(list) = list.as_array_mut() else {
        return;
    };
    for name in dedupe {
        if !list.iter().any(|v| v.as_str() == Some(name.as_str())) {
            list.push(Value::String(name));
        }
    }
}

fn merge_optimize_deps(config: &mut oj_config::OjConfig, od: serde_json::Value) {
    let Ok(parsed) = serde_json::from_value::<oj_config::OptimizeDepsConfig>(od) else {
        return;
    };
    let o = config.optimize_deps.get_or_insert_with(Default::default);
    o.include = o.include.take().or(parsed.include);
    o.exclude = o.exclude.take().or(parsed.exclude);
    o.entries = o.entries.take().or(parsed.entries);
    o.needs_interop = o.needs_interop.take().or(parsed.needs_interop);
    o.force = o.force.or(parsed.force);
    o.no_discovery = o.no_discovery.or(parsed.no_discovery);
    o.hold_until_crawl_end = o.hold_until_crawl_end.or(parsed.hold_until_crawl_end);
    o.esbuild_options = o.esbuild_options.take().or(parsed.esbuild_options);
    o.rolldown_options = o.rolldown_options.take().or(parsed.rolldown_options);
}

/// The extractor-normalized `build` block (see `extractBuild` in vite-extract.mjs).
fn merge_build_block(
    build: &mut oj_config::BuildConfig,
    vb: &serde_json::Map<String, serde_json::Value>,
) {
    let str_of = |k: &str| vb.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let bool_of = |k: &str| vb.get(k).and_then(|v| v.as_bool());
    let bool_or_str = |k: &str| bool_or_string(vb.get(k));
    if build.out_dir.is_none() {
        build.out_dir = str_of("outDir");
    }
    if build.sourcemap.is_none() {
        build.sourcemap = bool_or_str("sourcemap");
    }
    if build.minify.is_none() {
        build.minify = bool_or_str("minify");
    }
    if build.css_code_split.is_none() {
        build.css_code_split = bool_of("cssCodeSplit");
    }
    if build.target.is_none() {
        build.target = build_target(vb.get("target"));
    }
    if build.empty_out_dir.is_none() {
        build.empty_out_dir = bool_of("emptyOutDir");
    }
    if build.module_preload.is_none() {
        build.module_preload = vb.get("modulePreload").filter(|v| !v.is_null()).cloned();
    }
    if build.ssr.is_none() {
        build.ssr = bool_or_str("ssr");
    }
    if build.copy_public_dir.is_none() {
        build.copy_public_dir = bool_of("copyPublicDir");
    }
    if build.ssr_manifest.is_none() {
        build.ssr_manifest = bool_or_str("ssrManifest");
    }
    if build.manifest.is_none() {
        build.manifest = bool_or_str("manifest");
    }
    if build.css_minify.is_none() {
        build.css_minify = bool_or_str("cssMinify");
    }
    if build.assets_dir.is_none() {
        build.assets_dir = str_of("assetsDir");
    }
    if build.report_compressed_size.is_none() {
        build.report_compressed_size = bool_of("reportCompressedSize");
    }
    if build.chunk_size_warning_limit.is_none() {
        build.chunk_size_warning_limit = vb.get("chunkSizeWarningLimit").and_then(|v| v.as_f64());
    }
    if build.write.is_none() {
        build.write = bool_of("write");
    }
    for (key, slot) in [
        ("watch", &mut build.watch),
        ("license", &mut build.license),
        ("commonjsOptions", &mut build.commonjs_options),
    ] {
        if slot.is_none() {
            *slot = vb.get(key).filter(|v| !v.is_null()).cloned();
        }
    }
    if build.css_target.is_none() {
        build.css_target = build_target(vb.get("cssTarget"));
    }
    if build.lib.is_none() {
        build.lib = vb
            .get("lib")
            .cloned()
            .and_then(|l| serde_json::from_value::<oj_config::LibConfig>(l).ok());
    }
}

fn merge_preview(config: &mut oj_config::OjConfig, preview: serde_json::Value) {
    let Ok(parsed) = serde_json::from_value::<oj_config::PreviewConfig>(preview) else {
        return;
    };
    let pc = config.preview.get_or_insert_with(Default::default);
    pc.port = pc.port.or(parsed.port);
    pc.host = pc.host.take().or(parsed.host);
    pc.strict_port = pc.strict_port.or(parsed.strict_port);
    pc.open = pc.open.take().or(parsed.open);
    pc.cors = pc.cors.take().or(parsed.cors);
    pc.allowed_hosts = pc.allowed_hosts.take().or(parsed.allowed_hosts);
    pc.headers = pc.headers.take().or(parsed.headers);
    pc.proxy = pc.proxy.take().or(parsed.proxy);
}

/// ssr merges PER-KEY: `runnerBacked` (only extraction produces it) is always
/// adopted; `resolve` recurses one level so oj sub-keys keep the extractor's others.
fn merge_ssr_block(config: &mut oj_config::OjConfig, vssr: Option<serde_json::Value>) {
    let Some(vssr) = vssr else {
        return;
    };
    let Some(existing) = config.ssr.as_mut() else {
        config.ssr = Some(vssr);
        return;
    };
    if !existing.is_object() {
        // Nothing to merge per-key into; adopt the extractor block (keeps runnerBacked).
        eprintln!(
            "oj: config: the ssr block in oj's config is not an object; the vite.config ssr block is used"
        );
        *existing = vssr;
        return;
    }
    let (Some(obj), Some(vobj)) = (existing.as_object_mut(), vssr.as_object()) else {
        return;
    };
    for (k, val) in vobj {
        if k == "runnerBacked" || !obj.contains_key(k) {
            obj.insert(k.clone(), val.clone());
        } else if k == "resolve" {
            let Some(vsub) = val.as_object() else {
                continue;
            };
            if let Some(eobj) = obj.get_mut(k).and_then(serde_json::Value::as_object_mut) {
                for (sk, sval) in vsub {
                    if !eobj.contains_key(sk) {
                        eobj.insert(sk.clone(), sval.clone());
                    }
                }
            } else {
                // Nothing to merge into: adopt the extractor block
                // over dropping the sugar's conditions.
                eprintln!(
                    "oj: config: ssr.resolve in oj's config is not an object; the vite.config ssr.resolve block is used"
                );
                obj.insert(k.clone(), val.clone());
            }
        }
    }
}

/// `resolve.{extensions,mainFields,conditions,externalConditions,preserveSymlinks}`.
fn merge_resolve_block(
    rc: &mut oj_config::ResolveConfig,
    vr: &serde_json::Map<String, serde_json::Value>,
) {
    let list = |k: &str| vr.get(k).and_then(string_list);
    if rc.extensions.is_none() {
        rc.extensions = list("extensions");
    }
    if rc.main_fields.is_none() {
        rc.main_fields = list("mainFields");
    }
    if rc.conditions.is_none() {
        rc.conditions = list("conditions");
    }
    if rc.external_conditions.is_none() {
        rc.external_conditions = list("externalConditions");
    }
    if rc.preserve_symlinks.is_none() {
        rc.preserve_symlinks = vr.get("preserveSymlinks").and_then(|b| b.as_bool());
    }
    if rc.tsconfig_paths.is_none() {
        rc.tsconfig_paths = vr.get("tsconfigPaths").and_then(|b| b.as_bool());
    }
    rc.tsconfig_paths_plugin = vr.get("tsconfigPathsPlugin").and_then(|b| b.as_bool());
    rc.tsconfig_paths_stand_in = vr.get("tsconfigPathsStandIn").and_then(|b| b.as_bool());
    rc.tsconfig_paths_projects = list("tsconfigPathsProjects");
    if rc.tsconfig_file.is_none() {
        rc.tsconfig_file = vr
            .get("tsconfigFile")
            .and_then(|f| f.as_str())
            .map(str::to_string);
    }
}

/// The extractor's `serverFlags`. Runs after the vite `fsStrict` value, so that
/// one wins and this is only a fallback.
fn merge_server_flags(
    config: &mut oj_config::OjConfig,
    sf: &serde_json::Map<String, serde_json::Value>,
) {
    if config.app_type.is_none() {
        config.app_type = sf
            .get("appType")
            .and_then(|a| a.as_str())
            .map(str::to_string);
    }
    let sc = config.server.get_or_insert_with(Default::default);
    if sc.strict_port.is_none() {
        sc.strict_port = sf.get("strictPort").and_then(|b| b.as_bool());
    }
    if sc.open.is_none() {
        sc.open = sf.get("open").and_then(|b| b.as_bool());
    }
    if sc.hmr.is_none() {
        sc.hmr = sf
            .get("hmr")
            .and_then(|h| serde_json::from_value::<oj_config::HmrOptions>(h.clone()).ok())
            .map(oj_config::HmrConfig::Options);
    }
    if sc.watch.is_none() {
        sc.watch = sf
            .get("watch")
            .and_then(|w| serde_json::from_value::<oj_config::WatchConfig>(w.clone()).ok());
    }
    if let Some(w) = sf
        .get("warmup")
        .and_then(|w| serde_json::from_value::<oj_config::WarmupConfig>(w.clone()).ok())
    {
        let warmup = sc.warmup.get_or_insert_with(Default::default);
        warmup.client_files = warmup.client_files.take().or(w.client_files);
        warmup.ssr_files = warmup.ssr_files.take().or(w.ssr_files);
    }
    if let Some(deny) = sf
        .get("fsDeny")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
    {
        sc.fs
            .get_or_insert_with(Default::default)
            .deny
            .get_or_insert(deny);
    }
    if let Some(strict) = sf.get("fsStrict").and_then(|b| b.as_bool()) {
        let fs = sc.fs.get_or_insert_with(Default::default);
        if fs.strict.is_none() {
            fs.strict = Some(strict);
        }
    }
    if sc.forward_console.is_none() {
        sc.forward_console = sf.get("forwardConsole").cloned();
    }
    // server.https from the RESOLVED config, so a plugin that injects a
    // certificate in its config hook (basic-ssl) turns TLS on, as under Vite.
    if sc.https.is_none() {
        sc.https = sf
            .get("https")
            .and_then(|h| serde_json::from_value::<oj_config::HttpsConfig>(h.clone()).ok())
            .filter(|h| !h.key.is_empty() && !h.cert.is_empty());
    }
    if sf.get("skipWebSocketTokenCheck").and_then(|b| b.as_bool()) == Some(true) {
        let legacy = config.legacy.get_or_insert_with(Default::default);
        if legacy.skip_web_socket_token_check.is_none() {
            legacy.skip_web_socket_token_check = Some(true);
        }
    }
    if sf.get("inconsistentCjsInterop").and_then(|b| b.as_bool()) == Some(true) {
        let legacy = config.legacy.get_or_insert_with(Default::default);
        if legacy.inconsistent_cjs_interop.is_none() {
            legacy.inconsistent_cjs_interop = Some(true);
        }
    }
}

/// With an oj-side css block only `preprocessorOptions.<lang>.additionalData`
/// fills in; otherwise the whole block (preprocessorOptions, devSourcemap,
/// modules) is adopted.
fn merge_css(config: &mut oj_config::OjConfig, css: &serde_json::Value) {
    let Some(cfg) = config.css.as_mut() else {
        config.css = serde_json::from_value::<oj_config::CssConfig>(css.clone()).ok();
        return;
    };
    let Some(po) = css.get("preprocessorOptions").and_then(|p| p.as_object()) else {
        return;
    };
    let map = cfg
        .preprocessor_options
        .get_or_insert_with(Default::default);
    for (lang, opts) in po {
        let Some(data) = opts.get("additionalData").and_then(|d| d.as_str()) else {
            continue;
        };
        let entry = map.entry(lang.clone()).or_default();
        if entry.additional_data.is_none() {
            entry.additional_data = Some(data.to_string());
        }
    }
}

#[cfg(all(test, unix))]
mod exit_signal_tests {
    use super::*;

    /// A sweep (`kill_all`) kills every registered child of the process, the
    /// other tests' stand-in children included, and the registry lifecycle
    /// test in `crate::tests` sweeps too: every test that registers a child
    /// or sweeps holds the registry's test lock.
    fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
        crate::watch::child_groups::test_lock()
    }

    #[test]
    fn exit_signal_fires_on_exit_and_leaves_the_child_to_reap() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 0.2; exit 7"])
            .spawn()
            .unwrap();
        let exited = child_exit_signal(&child);
        assert!(
            exited
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "fires only once the child exits"
        );
        exited
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("fires when the child exits");
        let status = child
            .try_wait()
            .unwrap()
            .expect("exited child reaps at once");
        assert_eq!(status.code(), Some(7), "status survives the signal");
    }

    // A dev server's shutdown sweep kills a running engine job child, so it
    // cannot keep writing into the app's cache after the server is gone.
    #[test]
    fn the_shutdown_sweep_kills_a_running_engine_job_child() {
        use std::os::unix::fs::PermissionsExt;
        let _one = one_at_a_time();
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("fake-oj");
        std::fs::write(&exe, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (exe2, root) = (exe.clone(), dir.path().to_path_buf());
        std::thread::spawn(move || {
            let out = run_engine_job_subprocess(
                &exe2,
                &root,
                Path::new("job.mjs"),
                "run",
                &serde_json::Value::Null,
                None,
            );
            let _ = tx.send(out);
        });
        let started = std::time::Instant::now();
        let mut killed = 0;
        while killed == 0 && started.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(50));
            killed = crate::watch::child_groups::kill_all();
        }
        assert!(killed >= 1, "the running job child was not in the sweep");
        let out = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the job returns once its child is killed");
        assert!(out.is_err(), "a killed job fails: {out:?}");
    }

    /// `run_engine_job_subprocess` against a stand-in child running `script`.
    fn job_with_child(script: &str) -> Result<serde_json::Value, oj_js::EngineError> {
        job_with_child_and_payload(script, &serde_json::Value::Null)
    }

    fn job_with_child_and_payload(
        script: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, oj_js::EngineError> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("fake-oj");
        std::fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        run_engine_job_subprocess(&exe, dir.path(), Path::new("job.mjs"), "run", payload, None)
    }

    // A child that ends before it has read its payload breaks the pipe the
    // payload is written to. The payload here is far larger than a pipe
    // holds and the stand-in never reads it, so the write always fails; how
    // the child ended still decides the error, not the broken pipe.
    #[test]
    fn a_child_gone_before_it_read_its_payload_is_classified_by_how_it_ended() {
        let _one = one_at_a_time();
        let payload = serde_json::Value::String("x".repeat(4 << 20));
        match job_with_child_and_payload("kill -KILL $$", &payload) {
            Err(oj_js::EngineError::Interrupted(why)) => {
                assert!(why.contains("SIGKILL (signal 9)"), "{why}");
            }
            other => panic!("SIGKILL is an interruption: {other:?}"),
        }
        match job_with_child_and_payload("exit 7", &payload) {
            Err(oj_js::EngineError::Boot(why)) => {
                assert!(why.contains("the engine job child died"), "{why}");
            }
            other => panic!("an exit code is a crash: {other:?}"),
        }
        // A child that closed its end and ended well never got the payload:
        // that stays a payload error.
        match job_with_child_and_payload("exit 0", &payload) {
            Err(oj_js::EngineError::Boot(why)) => {
                assert!(why.contains("engine job payload"), "{why}");
            }
            other => panic!("an unread payload is a payload error: {other:?}"),
        }
    }

    // A child a signal killed (the kernel's memory killer, a supervisor's
    // signal to the group) was interrupted, and the error names the signal:
    // the job did not fail, so the caller may run it again. A child that
    // exited on its own with a failure is a crash, as before.
    #[test]
    fn a_child_killed_by_a_signal_is_an_interruption_naming_the_signal() {
        let _one = one_at_a_time();
        match job_with_child("kill -KILL $$") {
            Err(oj_js::EngineError::Interrupted(why)) => {
                assert!(why.contains("SIGKILL (signal 9)"), "{why}");
            }
            other => panic!("SIGKILL is an interruption: {other:?}"),
        }
        match job_with_child("kill -TERM $$") {
            Err(oj_js::EngineError::Interrupted(why)) => {
                assert!(why.contains("SIGTERM (signal 15)"), "{why}");
            }
            other => panic!("SIGTERM is an interruption: {other:?}"),
        }
        match job_with_child("exit 7") {
            Err(oj_js::EngineError::Boot(why)) => {
                assert!(why.contains("the engine job child died"), "{why}");
            }
            other => panic!("an exit code is a crash, not an interruption: {other:?}"),
        }
        // A fault the child raised on itself is a crash too: running the job
        // again would crash again.
        for fault in ["SEGV", "ABRT"] {
            match job_with_child(&format!("kill -{fault} $$")) {
                Err(oj_js::EngineError::Boot(why)) => {
                    assert!(why.contains("the engine job child died"), "{why}");
                }
                other => panic!("SIG{fault} is a crash, not an interruption: {other:?}"),
            }
        }
    }

    #[test]
    fn signal_names_are_the_known_ones_or_the_number() {
        assert_eq!(signal_name(9), "SIGKILL (signal 9)");
        assert_eq!(signal_name(15), "SIGTERM (signal 15)");
        assert_eq!(signal_name(31), "signal 31");
    }
}

#[cfg(test)]
mod static_handoff_tests {
    use super::*;

    fn install(root: &Path, name: &str, version: &str) {
        let dir = root.join("node_modules").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            format!("{{\"name\":\"{name}\",\"version\":\"{version}\"}}"),
        )
        .unwrap();
    }

    /// The plugin count's static read is the config load's: one read of the
    /// config and the toolchain per boot, taken once, so the load after a
    /// restart reads afresh.
    #[test]
    fn the_plugin_counts_static_read_is_handed_to_the_config_load_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        install(&root, "vite", "8.3.5");
        install(&root, "@vitejs/plugin-react", "6.1.2");
        std::fs::create_dir_all(root.join("node_modules/vite/dist/client")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(
            root.join("vite.config.ts"),
            "import react from \"@vitejs/plugin-react\";\nexport default { plugins: [react()] };\n",
        )
        .unwrap();
        assert!(take_static_handoff(&root, "serve", "development").is_none());
        assert_eq!(cached_active_plugins(&root, None, "development"), Some(0));
        let handed = take_static_handoff(&root, "serve", "development")
            .expect("the read is held for the load");
        assert_eq!(handed["activePlugins"], 0);
        assert!(
            take_static_handoff(&root, "serve", "development").is_none(),
            "taken once"
        );
        assert!(
            take_static_handoff(&root, "build", "development").is_none(),
            "another command is another load"
        );
    }
}

#[cfg(test)]
mod host_engine_tests {
    use super::*;

    // An engine the extraction never ran on, or ran a kept run on for the
    // host's command and mode, may become the host; one the config ran in
    // without a run to take over may not.
    #[test]
    fn a_host_engine_is_reused_only_for_its_own_kept_run() {
        let root = Path::new("/oj-test/host-engine-reuse");
        assert!(
            host_engine_reusable(root, "serve", "development"),
            "untouched"
        );
        let set = |run: Option<(&str, &str)>| {
            ENGINE_RUN.lock().unwrap().insert(
                root.to_path_buf(),
                run.map(|(c, m)| (c.to_string(), m.to_string())),
            );
        };
        set(Some(("serve", "development")));
        assert!(host_engine_reusable(root, "serve", "development"));
        set(Some(("build", "staging")));
        assert!(
            !host_engine_reusable(root, "build", "production"),
            "another mode"
        );
        set(None);
        assert!(
            !host_engine_reusable(root, "serve", "development"),
            "a failed run"
        );
    }
}
