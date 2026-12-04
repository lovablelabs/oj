// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! In-process CSS toolchain: Tailwind/PostCSS, Less/Stylus and Svelte compiles
//! run on embedded JS engines resolving the app's own node_modules (replacing
//! the node sidecars). One lazily spawned engine per kind.

use std::path::{Path, PathBuf};

use oj_js::tracing_fs::ReadLog;
use oj_js::{EngineConfig, EngineError, JsEngine};

const TAILWIND_JS: &str = include_str!("assets/css-tailwind.mjs");
const PREPROCESS_JS: &str = include_str!("assets/css-preprocess.mjs");
const SVELTE_JS: &str = include_str!("assets/svelte-compile.mjs");

/// Marker the engine modules prefix onto a resolution failure of the toolchain
/// package itself, so the host prints the "is X installed?" hint.
const MISSING_PACKAGE_MARKER: &str = "OJ_MISSING_PACKAGE ";

/// One CSS compile kind (tailwind/postcss, less/stylus, or svelte) on its own
/// lazily spawned engine. The isolate carries the plugin host's heap cap
/// (Tailwind's config loader is a known per-compile module leak): a memory-limit
/// failure fails the running compile and swaps in a fresh engine, so the NEXT
/// compile runs on a clean heap. Callers hold this struct in once-cells; the
/// swap lives inside so every one of them heals. Compiles run unbounded, like
/// Vite's CSS pipeline: elapsed time never fails a compile.
pub struct CssEngine {
    /// Compiles hold the read guard across the whole engine call on purpose:
    /// cloning an Arc under a short lock would let a replaced engine's isolate
    /// be dropped from an async context by whichever compile finishes last.
    engine: tokio::sync::RwLock<Slot>,
    root: PathBuf,
    script: String,
    base: String,
    kind: &'static str,
    memory_limit_bytes: usize,
    /// Plugin-host parity: bounded revive attempts with spacing, so an app that
    /// outgrows the cap fails compiles instead of respawning isolates forever.
    revive_attempts: std::sync::atomic::AtomicU32,
    last_revive: std::sync::Mutex<Option<std::time::Instant>>,
    /// The PostCSS config path `find_postcss_config` located, handed to the
    /// tailwind module per request (the old sidecar carried it as an env var).
    postcss_config: Option<String>,
    /// Rides into every spawned and revived engine, so the debug GC fan-out
    /// keeps reaching this slot across revives.
    registry: Option<oj_js::EngineRegistry>,
    /// The TracingFs sink of the tailwind engine's isolates (the other kinds
    /// run on the real fs): a tracked compile opens a window on it, so a
    /// PostCSS plugin's own reads, declared or not, reach the sheet's trace.
    /// Off until `set_trace_reads`: a window then never opens and a read in
    /// the isolate costs one atomic load, as in the plugin host.
    read_log: std::sync::Arc<ReadLog>,
}

/// The live engine, generation-stamped so concurrent failures revive once.
struct Slot {
    generation: u64,
    engine: JsEngine,
}

/// One engine flavor's identity: the script it runs and its diagnostics
/// label, plus the tailwind flavor's PostCSS config path.
struct EngineSpec {
    name: &'static str,
    js: &'static str,
    kind: &'static str,
    postcss_config: Option<String>,
}

/// What a Tailwind/PostCSS compile read besides its own source: PostCSS
/// `dependency` files and `dir-dependency` globs, and Tailwind v4's
/// `onDependency` files. Other engines report none.
#[derive(Debug, Default, PartialEq)]
pub struct CssDeps {
    pub files: Vec<PathBuf>,
    /// `(dir, glob)`: the files under `dir` matching `glob`.
    pub dirs: Vec<(PathBuf, String)>,
    /// What the engine's TracingFs saw while the compile ran, when a
    /// window was open (the server persists its output): files whose bytes
    /// or existence a plugin looked at, and directories it listed. Inputs
    /// of the sheet's trace, not of its graph (a plugin's own sources are
    /// among them).
    pub read_files: Vec<PathBuf>,
    pub read_dirs: Vec<PathBuf>,
}

impl CssDeps {
    fn of(value: &serde_json::Value) -> Self {
        let paths = |key: &str| {
            value[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(PathBuf::from))
                .collect::<Vec<_>>()
        };
        let dirs = value["dirDeps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| {
                let dir = d["dir"].as_str()?;
                let glob = d["glob"].as_str().unwrap_or("**");
                Some((PathBuf::from(dir), glob.to_string()))
            })
            .collect();
        CssDeps {
            files: paths("deps"),
            dirs,
            ..CssDeps::default()
        }
    }
}

impl CssEngine {
    pub async fn tailwind(
        root: &Path,
        registry: Option<oj_js::EngineRegistry>,
    ) -> anyhow::Result<std::sync::Arc<Self>> {
        let postcss_config =
            crate::find_postcss_config(root).map(|p| p.to_string_lossy().into_owned());
        Self::spawn(
            root,
            EngineSpec {
                name: "css-tailwind.mjs",
                js: TAILWIND_JS,
                kind: "tailwind",
                postcss_config,
            },
            shared_memory_limit(),
            registry,
        )
        .await
    }

    pub async fn preprocess(
        root: &Path,
        registry: Option<oj_js::EngineRegistry>,
    ) -> anyhow::Result<std::sync::Arc<Self>> {
        Self::spawn(
            root,
            EngineSpec {
                name: "css-preprocess.mjs",
                js: PREPROCESS_JS,
                kind: "css preprocessor",
                postcss_config: None,
            },
            shared_memory_limit(),
            registry,
        )
        .await
    }

    pub async fn svelte(
        root: &Path,
        registry: Option<oj_js::EngineRegistry>,
    ) -> anyhow::Result<std::sync::Arc<Self>> {
        Self::spawn(
            root,
            EngineSpec {
                name: "svelte-compile.mjs",
                js: SVELTE_JS,
                kind: "svelte compiler",
                postcss_config: None,
            },
            shared_memory_limit(),
            registry,
        )
        .await
    }

    /// A plain usize on purpose: `EngineConfig`'s None means uncapped, the bug
    /// this struct exists to prevent. Production callers pass [`shared_memory_limit`].
    async fn spawn(
        root: &Path,
        spec: EngineSpec,
        memory_limit_bytes: usize,
        registry: Option<oj_js::EngineRegistry>,
    ) -> anyhow::Result<std::sync::Arc<Self>> {
        let EngineSpec {
            name,
            js,
            kind,
            postcss_config,
        } = spec;
        let script = oj_cache::cache_root(root).join(name);
        if let Some(parent) = script.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&script, js)?;

        let read_log = std::sync::Arc::new(ReadLog::default());
        // Only the tailwind engine runs the app's own code (its PostCSS
        // plugins); the preprocessors and svelte read nothing a sheet's
        // declared imports do not already name.
        let trace_reads = (kind == "tailwind").then(|| std::sync::Arc::clone(&read_log));
        let engine = Self::spawn_engine(root, memory_limit_bytes, registry.clone(), trace_reads)
            .await
            .map_err(|e| anyhow::anyhow!("cannot start the {kind} engine: {e}"))?;
        Ok(std::sync::Arc::new(CssEngine {
            engine: tokio::sync::RwLock::new(Slot {
                generation: 0,
                engine,
            }),
            root: root.to_path_buf(),
            script: script.to_string_lossy().into_owned(),
            base: root.display().to_string(),
            kind,
            memory_limit_bytes,
            revive_attempts: std::sync::atomic::AtomicU32::new(0),
            last_revive: std::sync::Mutex::new(None),
            postcss_config,
            registry,
            read_log,
        }))
    }

    async fn spawn_engine(
        root: &Path,
        memory_limit_bytes: usize,
        registry: Option<oj_js::EngineRegistry>,
        trace_reads: Option<std::sync::Arc<ReadLog>>,
    ) -> Result<JsEngine, EngineError> {
        let config = EngineConfig {
            trace_reads,
            root: root.to_path_buf(),
            memory_limit_bytes: Some(memory_limit_bytes),
            default_deadline: None,
            code_cache_dir: Some(crate::engine_code_cache_dir(root)),
            registry,
        };
        // JsEngine::spawn blocks until the isolate is up; keep it off the
        // async workers.
        tokio::task::spawn_blocking(move || JsEngine::spawn(config, None, None))
            .await
            .map_err(|e| EngineError::Boot(e.to_string()))?
    }

    /// Replace the engine after a memory-limit/closed failure; the generation
    /// stamp makes concurrent losers no-ops. Attempt limit and spacing match the plugin host.
    async fn revive(&self, seen_generation: u64, trigger: &EngineError) {
        use std::sync::atomic::Ordering;
        let attempts = self.revive_attempts.load(Ordering::SeqCst);
        if attempts >= crate::plugins::PLUGIN_HOST_RESPAWN_LIMIT {
            return;
        }
        if let Ok(last) = self.last_revive.lock() {
            if last.is_some_and(|at| at.elapsed() < crate::plugins::PLUGIN_HOST_RESPAWN_SPACING) {
                return;
            }
        }
        let mut slot = self.engine.write().await;
        if slot.generation != seen_generation {
            return;
        }
        if let Ok(mut last) = self.last_revive.lock() {
            *last = Some(std::time::Instant::now());
        }
        let trace_reads = (self.kind == "tailwind").then(|| std::sync::Arc::clone(&self.read_log));
        match Self::spawn_engine(
            &self.root,
            self.memory_limit_bytes,
            self.registry.clone(),
            trace_reads,
        )
        .await
        {
            Ok(fresh) => {
                slot.generation += 1;
                slot.engine = fresh;
                let attempts = self.revive_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                let cause = match trigger {
                    EngineError::MemoryLimit => format!(
                        "hit its JS memory limit ({}MB; raise it with NODE_OPTIONS=--max-old-space-size)",
                        self.memory_limit_bytes / (1024 * 1024)
                    ),
                    _ => "shut down".to_string(),
                };
                eprintln!(
                    "oj: the {} engine {cause} and was replaced ({attempts}/{})",
                    self.kind,
                    crate::plugins::PLUGIN_HOST_RESPAWN_LIMIT
                );
            }
            Err(e) => eprintln!("oj: the {} engine could not be replaced: {e}", self.kind),
        }
    }

    /// Compiles a stylesheet requested by its dev-server url (`/src/a.css`,
    /// `/@fs/...`), rooted at the app base like the old sidecar protocol.
    pub async fn compile(&self, css: &str, from: &str) -> Result<String, String> {
        self.compile_with(css, from, serde_json::Value::Null).await
    }

    /// `options` is the user's `css.preprocessorOptions.<lang>` object
    /// (Less/Stylus options), handed to the preprocessor as-is.
    pub async fn compile_with(
        &self,
        css: &str,
        from: &str,
        options: serde_json::Value,
    ) -> Result<String, String> {
        let from = absolute_from(&self.base, from);
        Ok(self.request(css, from, options, true).await?.0)
    }

    /// Whether tracked compiles open TracingFs windows (the constructive
    /// trace a persisted entry is verified by). Only a server that persists
    /// what it compiles has a use for the rows; off, nothing is recorded.
    pub fn set_trace_reads(&self, on: bool) {
        self.read_log.set_enabled(on);
    }

    /// [`compile`](Self::compile) plus the files the compile read: the
    /// ones PostCSS messages declare, and with tracing on, every one the
    /// isolate looked at while this compile was in flight (a concurrent
    /// compile's too: the window cannot tell them apart, and more rows
    /// only cost a recompile, never a stale serve).
    pub async fn compile_tracked(
        &self,
        css: &str,
        from: &str,
    ) -> Result<(String, CssDeps), String> {
        let from = absolute_from(&self.base, from);
        let window = self.read_log.begin();
        let compiled = self.request(css, from, serde_json::Value::Null, true).await;
        let reads = self.read_log.finish(window);
        compiled.map(|(css, mut deps)| {
            deps.read_files = reads.files;
            deps.read_dirs = reads.dirs;
            (css, deps)
        })
    }

    /// Compiles from an absolute file path (build and Start host know the file,
    /// not a url). `dev` reaches the svelte compiler's `dev`/`hmr` flags.
    pub async fn compile_path(
        &self,
        css: &str,
        from: &Path,
        options: serde_json::Value,
        dev: bool,
    ) -> Result<String, String> {
        Ok(self
            .request(css, from.to_string_lossy().into_owned(), options, dev)
            .await?
            .0)
    }

    /// [`CssEngine::compile_path`] with the files the compile read (an
    /// `@import`ed partial, a PostCSS plugin's `dependency`).
    pub async fn compile_path_tracked(
        &self,
        css: &str,
        from: &Path,
        options: serde_json::Value,
        dev: bool,
    ) -> Result<(String, CssDeps), String> {
        self.request(css, from.to_string_lossy().into_owned(), options, dev)
            .await
    }

    async fn request(
        &self,
        css: &str,
        from: String,
        options: serde_json::Value,
        dev: bool,
    ) -> Result<(String, CssDeps), String> {
        let request = serde_json::json!({
            "base": self.base,
            "css": css,
            "from": from,
            "options": options,
            "dev": dev,
            "postcssConfig": self.postcss_config,
        });
        let (generation, result) = {
            let slot = self.engine.read().await;
            (
                slot.generation,
                slot.engine
                    .call(self.script.clone(), "compile", vec![request], None)
                    .await,
            )
        };
        match result {
            Ok(serde_json::Value::String(css)) => Ok((css, CssDeps::default())),
            Ok(out) if out["css"].is_string() => {
                let deps = CssDeps::of(&out);
                Ok((out["css"].as_str().unwrap_or_default().to_string(), deps))
            }
            Ok(other) => Err(format!(
                "{} compile produced no output ({other})",
                self.kind
            )),
            Err(e) => {
                // A blown or dead isolate never comes back on its own; swap in
                // a fresh one so the next compile works, and fail this one.
                if matches!(e, EngineError::MemoryLimit | EngineError::Closed) {
                    self.revive(generation, &e).await;
                }
                Err(map_engine_error(self.kind, e))
            }
        }
    }
}

/// The one heap cap for every embedded engine (see `plugin_host_memory_mb`).
fn shared_memory_limit() -> usize {
    crate::plugins::plugin_host_memory_mb() * 1024 * 1024
}

fn map_engine_error(kind: &str, e: EngineError) -> String {
    match e {
        EngineError::Js(message) => match missing_package(&message) {
            Some(package) => format!("{kind} compile failed (is {package} installed?)"),
            None => strip_stack(&message).to_string(),
        },
        EngineError::Deadline => format!("{kind} compile timed out"),
        EngineError::MemoryLimit => format!("{kind} compile exceeded the JS memory limit"),
        EngineError::Boot(e) => format!("cannot start the {kind} engine: {e}"),
        EngineError::Interrupted(why) => format!("the {kind} compile was interrupted: {why}"),
        EngineError::Closed => format!("the {kind} engine is shut down"),
    }
}

/// The package named by the module's missing-package marker, if the error is a
/// resolution failure for the toolchain package itself.
fn missing_package(message: &str) -> Option<&str> {
    let rest = &message[message.find(MISSING_PACKAGE_MARKER)? + MISSING_PACKAGE_MARKER.len()..];
    let name = rest.split(':').next()?.trim();
    (!name.is_empty()).then_some(name)
}

/// A thrown error's stack frames add noise the sidecars never sent; keep the
/// message lines only.
fn strip_stack(message: &str) -> &str {
    match message.find("\n    at ") {
        Some(idx) => message[..idx].trim_end(),
        None => message.trim_end(),
    }
}

fn absolute_from(base: &str, from: &str) -> String {
    let clean = from.split(['?', '#']).next().unwrap_or(from);
    if let Some(fs) = clean.strip_prefix("/@fs") {
        let workspace = crate::rewrite::workspace_of(Path::new(base));
        return crate::rewrite::fs_url_to_path(&workspace, fs)
            .display()
            .to_string();
    }
    if let Some(rel) = clean.strip_prefix('/') {
        return Path::new(base).join(rel).display().to_string();
    }
    Path::new(base).join(clean).display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn absolute_from_roots_urls_at_base() {
        assert_eq!(
            absolute_from("/app/web", "/src/styles/globals.css"),
            "/app/web/src/styles/globals.css"
        );
        assert_eq!(
            absolute_from("/app/web", "/src/styles/globals.css?direct"),
            "/app/web/src/styles/globals.css"
        );
        assert_eq!(
            absolute_from("/app/web", "/@fs/pkg/dist/theme.css"),
            "/pkg/dist/theme.css"
        );
        // The worktree-independent form expands against the workspace (no
        // node_modules ancestor here, so the app itself).
        assert_eq!(
            absolute_from("/app/web", "/@fs/@mono/pkg/theme.css"),
            "/app/web/pkg/theme.css"
        );
        assert_eq!(
            absolute_from("/app/web", "relative/x.css"),
            "/app/web/relative/x.css"
        );
    }

    #[test]
    fn a_missing_toolchain_package_maps_to_the_install_hint() {
        let err = EngineError::Js(
            "Uncaught (in promise) Error: OJ_MISSING_PACKAGE less: Cannot find module 'less'\n    at load (file:///x/.oj-cache/css-preprocess.mjs:20:11)".into(),
        );
        assert_eq!(
            map_engine_error("css preprocessor", err),
            "css preprocessor compile failed (is less installed?)"
        );
        let err = EngineError::Js(
            "Error: OJ_MISSING_PACKAGE tailwindcss: cannot resolve '@tailwindcss/node' from /app"
                .into(),
        );
        assert_eq!(
            map_engine_error("tailwind", err),
            "tailwind compile failed (is tailwindcss installed?)"
        );
    }

    #[test]
    fn a_compile_error_keeps_its_message_without_stack_frames() {
        let err = EngineError::Js(
            "CssSyntaxError: /app/src/a.css:1:1: Unclosed block\n    at Input.error (file:///x)"
                .into(),
        );
        assert_eq!(
            map_engine_error("tailwind", err),
            "CssSyntaxError: /app/src/a.css:1:1: Unclosed block"
        );
    }

    #[test]
    fn a_blown_heap_maps_to_the_memory_limit_message() {
        assert_eq!(
            map_engine_error("tailwind", EngineError::MemoryLimit),
            "tailwind compile exceeded the JS memory limit"
        );
    }

    fn app_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name":"css-engine-test","version":"1.0.0"}"#,
        )
        .unwrap();
        dir
    }

    fn stub_less(root: &Path, index_cjs: &str) {
        let dir = root.join("node_modules/less");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"less","version":"1.0.0","main":"index.cjs"}"#,
        )
        .unwrap();
        std::fs::write(dir.join("index.cjs"), index_cjs).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_preprocessor_reports_the_install_hint_through_the_engine() {
        let root = app_root();
        let engine = CssEngine::preprocess(root.path(), None).await.unwrap();
        let err = engine
            .compile(".box { color: red }", "/src/a.less")
            .await
            .unwrap_err();
        assert_eq!(err, "css preprocessor compile failed (is less installed?)");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_compile_is_never_cut_off_and_its_neighbors_finish() {
        // Elapsed time never fails a compile: one compile holds the shared
        // isolate in synchronous JS after an await while another is parked,
        // and both come back with output.
        let root = app_root();
        stub_less(
            root.path(),
            "module.exports = { FileManager: class {}, async render(css) { \
             await new Promise((r) => setTimeout(r, 100)); \
             if (css.includes('slow')) { const end = Date.now() + 1500; while (Date.now() < end) {} } \
             return { css: css + '/*ok*/' }; } };",
        );
        let engine = CssEngine::preprocess(root.path(), None).await.unwrap();
        let (slow, fine) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(
                engine.compile(".slow {}", "/src/a.less"),
                engine.compile(".fine {}", "/src/b.less"),
            )
        })
        .await
        .expect("the compiles never settled: the engine is wedged");
        assert_eq!(slow.unwrap(), ".slow {}/*ok*/");
        assert_eq!(fine.unwrap(), ".fine {}/*ok*/");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_blown_heap_fails_the_compile_and_the_next_one_runs_fresh() {
        // A toolchain that eats the whole heap must fail THAT compile with the
        // memory-limit error and leave a fresh engine, not a wedged doubled-cap isolate.
        let root = app_root();
        stub_less(
            root.path(),
            "const hog = []; module.exports = { FileManager: class {}, render(css) { \
             if (css.includes('boom')) { for (;;) hog.push(new Array(1024 * 1024).fill(Math.random())); } \
             return Promise.resolve({ css: css + '/*ok*/' }); } };",
        );
        let engine = CssEngine::spawn(
            root.path(),
            EngineSpec {
                name: "css-preprocess.mjs",
                js: PREPROCESS_JS,
                kind: "css preprocessor",
                postcss_config: None,
            },
            128 * 1024 * 1024,
            None,
        )
        .await
        .unwrap();
        let err = engine.compile(".boom {}", "/src/a.less").await.unwrap_err();
        assert_eq!(err, "css preprocessor compile exceeded the JS memory limit");
        // revive() ran inside the failing call: the replacement compiles.
        let out = engine.compile(".fine {}", "/src/a.less").await.unwrap();
        assert_eq!(out, ".fine {}/*ok*/");
        assert_eq!(
            engine.engine.read().await.generation,
            1,
            "one revive, stamped"
        );
    }

    /// The start-app fixture's node_modules (postcss and its dependencies),
    /// or None where the fixture is not installed: callers skip then.
    fn fixture_node_modules() -> Option<PathBuf> {
        let dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../e2e/fixtures/start-app/node_modules");
        dir.join("postcss")
            .exists()
            .then(|| dir.canonicalize().unwrap())
    }

    // A PostCSS plugin's own reads (a named `node:fs` import, which the
    // plugin host's JS-side patch cannot see) reach a tracked compile through
    // the engine's TracingFs, and only while tracing is on: a server without
    // the store opens no window and gets no rows, at no cost to the compile.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tracked_compile_reports_a_plugins_own_reads_only_while_tracing() {
        let Some(node_modules) = fixture_node_modules() else {
            eprintln!("skipping: fixture postcss not installed");
            return;
        };
        let root = app_root();
        std::os::unix::fs::symlink(node_modules, root.path().join("node_modules")).unwrap();
        std::fs::write(root.path().join("side.txt"), "dark\n").unwrap();
        std::fs::write(
            root.path().join("postcss.config.mjs"),
            "import { readFileSync } from \"node:fs\";\n\
             const here = new URL(\".\", import.meta.url).pathname;\n\
             export default { plugins: [{ postcssPlugin: \"side\", Once(root) {\n\
             \x20 root.append(`.${readFileSync(here + \"side.txt\", \"utf8\").trim()} {}`);\n\
             } }] };\n",
        )
        .unwrap();
        let side = root.path().canonicalize().unwrap().join("side.txt");
        let engine = CssEngine::tailwind(root.path(), None).await.unwrap();
        let compile = || async {
            let (css, deps) = engine
                .compile_tracked(".a {}", "/src/index.css")
                .await
                .unwrap();
            assert!(css.contains(".dark"), "{css}");
            deps
        };
        let off = compile().await;
        assert!(
            off.read_files.is_empty() && off.read_dirs.is_empty(),
            "reads recorded with tracing off: {off:?}"
        );
        engine.set_trace_reads(true);
        let on = compile().await;
        assert!(on.read_files.contains(&side), "{:?}", on.read_files);
        assert!(
            on.files.is_empty(),
            "an undeclared read is no graph import: {:?}",
            on.files
        );
        engine.set_trace_reads(false);
        let off = compile().await;
        assert!(off.read_files.is_empty(), "{:?}", off.read_files);
    }
}
