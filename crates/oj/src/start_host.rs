// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The in-process TanStack Start runner: an embedded JS engine whose module
//! loading reproduces the semantics of the retired Node loader
//! (`registerHooks` + `loader.mjs`) on top of the dev server's SSR pipeline.
//!
//! Resolution and loading decisions live here, in the [`ModuleHost`]; what
//! genuinely stays JS (the `fetch` handler protocol) lives in the bootstrap
//! module. Compared to the node loader:
//! - TS/JSX stripping, `define`/`import.meta.env`, `import.meta.glob` and the
//!   plugin transform chain come from the same Rust pipeline the SSR runner
//!   uses (`SsrBridge::transform_module`), replacing the node loader's
//!   rolldown `transformSync`, glob transform and FIFO plugin bridge.
//! - CSS-module class names come from the Rust side (`oj_css`), replacing the
//!   loader's SipHash mirror.
//! - CJS facades, directory-entry recovery and extension probing inside
//!   node_modules are the engine's byonm loading plus the Vite-style resolver
//!   (externals travel as the RESOLVED file, not the bare specifier).
//! - The on-disk transform cache keyed on the Node version is gone: the
//!   pipeline's own caches and the isolate's module map cover it.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;

use futures_util::Stream;

use oj_js::EngineConfig;
use oj_js::HostModule;
use oj_js::HostModuleType;
use oj_js::HostResolved;
use oj_js::JsEngine;
use oj_js::ModuleHost;
use oj_server::import_protection::{self, After, Before, ImportProtection, Mocked, Side};
use oj_server::SsrBridge;
use oj_server::StartResolution;

use crate::ssr_dev::normalize_path;
use crate::ssr_host::{importer_id, versioned_id, VersionGraph};

const START_BOOTSTRAP_JS: &str = include_str!("assets/start-bootstrap.mjs");

/// A module id the resolver rejected with a scheme the runtime cannot load
/// (an un-aliased `cloudflare:*`): served as an empty module instead of
/// crashing the render, like the node loader's scheme net.
const STUB_PREFIX: &str = "oj-start-stub:";

/// Extensions probed for the Start-alias and root-relative ladders (Vite's
/// DEFAULT_EXTENSIONS as files and directory indexes, like the loader's EXTS).
const PROBE_EXTS: [&str; 7] = [".ts", ".tsx", ".mts", ".js", ".jsx", ".mjs", ".json"];

fn probe(base: &Path) -> Option<PathBuf> {
    if base.is_file() {
        return Some(base.to_path_buf());
    }
    let s = base.to_string_lossy();
    for ext in PROBE_EXTS {
        let p = PathBuf::from(format!("{s}{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }
    for ext in PROBE_EXTS {
        let p = base.join(format!("index{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Vite's `ssr.noExternal` matcher (names, `@scope/*` globs, RegExp sources,
/// `true`), applied to package names; `external` names always win.
pub(crate) struct NoExternal {
    rules: oj_config::SsrExternals,
    /// The `noExternal` names with a `*` in them, compiled once; a plain
    /// name is compared as it is.
    globs: Vec<regex::Regex>,
    regexes: Vec<regex::Regex>,
}

impl NoExternal {
    fn new(rules: oj_config::SsrExternals) -> NoExternal {
        let globs = rules
            .no_external
            .iter()
            .filter_map(|p| glob_regex(p))
            .collect();
        let regexes = rules
            .no_external_regex
            .iter()
            .filter_map(|src| regex::Regex::new(src).ok())
            .collect();
        NoExternal {
            rules,
            globs,
            regexes,
        }
    }

    fn matches_pkg(&self, pkg: &str) -> bool {
        if self.rules.external.iter().any(|e| e == pkg) || self.rules.external_all {
            return false;
        }
        if self.rules.no_external_all {
            return true;
        }
        if self
            .rules
            .no_external
            .iter()
            .any(|p| !p.contains('*') && p == pkg)
        {
            return true;
        }
        self.globs
            .iter()
            .chain(self.regexes.iter())
            .any(|re| re.is_match(pkg))
    }

    pub(crate) fn matches_path(&self, path: &str) -> bool {
        match pkg_name_of_path(path) {
            Some(pkg) => self.matches_pkg(pkg),
            None => false,
        }
    }
}

/// A `noExternal` glob (`@scope/*`) as the anchored regex it matches by; None
/// for a plain name.
fn glob_regex(pattern: &str) -> Option<regex::Regex> {
    if !pattern.contains('*') {
        return None;
    }
    let re = format!(
        "^{}$",
        pattern
            .split('*')
            .map(regex::escape)
            .collect::<Vec<_>>()
            .join(".*")
    );
    regex::Regex::new(&re).ok()
}

/// Package name of a node_modules path (`.../node_modules/@scope/pkg/x` ->
/// `@scope/pkg`).
fn pkg_name_of_path(path: &str) -> Option<&str> {
    let i = path.rfind("/node_modules/")?;
    let rest = &path[i + "/node_modules/".len()..];
    let mut parts = rest.split('/');
    let first = parts.next().filter(|p| !p.is_empty())?;
    if first.starts_with('@') {
        let second = parts.next().filter(|p| !p.is_empty())?;
        return Some(&rest[..first.len() + 1 + second.len()]);
    }
    Some(first)
}

/// Decodes the bootstrap's standard base64 (Node `Buffer.toString("base64")`,
/// padded); oj owns both ends, so malformed input decodes to empty.
fn base64_decode(s: &str) -> Vec<u8> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .unwrap_or_default()
}

fn ext_of(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rfind('.') {
        Some(i) if i > 0 => &name[i + 1..],
        _ => "",
    }
}

/// Whether a resolved dependency file may stay external to an SSR bundle
/// (a stylesheet, JSON or raw TypeScript bundles through the plugins instead).
pub(crate) use oj_server::can_externalize_file;

/// A source file the runtime cannot load natively from node_modules: Node and
/// byonm refuse to strip types there, and nothing executes raw JSX.
pub(crate) fn ts_source_ext(path: &str) -> bool {
    matches!(
        ext_of(path).to_ascii_lowercase().as_str(),
        "ts" | "mts" | "cts" | "tsx" | "jsx"
    )
}

fn src_lang(path: &str) -> Option<&'static str> {
    // Case-insensitive, like `ts_source_ext`: a claimed `Badge.TSX` must also
    // compile, not fall back to the runtime it was claimed away from.
    match ext_of(path).to_ascii_lowercase().as_str() {
        "ts" | "mts" | "cts" => Some("ts"),
        "tsx" => Some("tsx"),
        "jsx" => Some("jsx"),
        "js" | "mjs" => Some("js"),
        _ => None,
    }
}

/// The loader's `isCjsFile` (`.cjs` always, `.js` when the nearest
/// package.json is not `"type": "module"` and the file shows no ESM syntax),
/// memoized like the node loader's `pkgTypeCache`: this runs per resolution
/// on the shared runtime, and uncached it walked up to 40 directories and
/// read the whole module on every hit.
///
/// The package type is cached per starting directory for the host's lifetime
/// — a package.json `type` flip means a reinstall, which needs a dev-server
/// restart anyway (the engine's own module map is just as stale then), so
/// in-session invalidation buys nothing. The per-file ESM-syntax verdict is
/// keyed on the file's mtime, so an edited linked `file:` dependency is
/// re-read.
#[derive(Default)]
pub(crate) struct CjsCache {
    /// dir → nearest package.json has `"type": "module"`.
    pkg_is_module: Mutex<std::collections::HashMap<PathBuf, bool>>,
    /// file → (mtime at sniff time, is-CJS verdict).
    verdicts: Mutex<std::collections::HashMap<PathBuf, (std::time::SystemTime, bool)>>,
    /// file → (mtime at scan time, calls an undeclared `require`).
    requires: Mutex<std::collections::HashMap<PathBuf, (std::time::SystemTime, bool)>>,
}

impl CjsCache {
    fn nearest_pkg_is_module(&self, start: &Path) -> bool {
        if let Some(hit) = self.pkg_is_module.lock().unwrap().get(start) {
            return *hit;
        }
        let mut dir = Some(start);
        let mut is_module = false;
        for _ in 0..40 {
            let Some(d) = dir else { break };
            let pj = d.join("package.json");
            if pj.is_file() {
                is_module = std::fs::read_to_string(&pj)
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .and_then(|v| {
                        v.get("type")
                            .and_then(|t| t.as_str())
                            .map(|t| t == "module")
                    })
                    .unwrap_or(false);
                break;
            }
            dir = d.parent();
        }
        self.pkg_is_module
            .lock()
            .unwrap()
            .insert(start.to_path_buf(), is_module);
        is_module
    }

    fn is_cjs_file(&self, path: &str) -> bool {
        if path.ends_with(".cjs") {
            return true;
        }
        if !path.ends_with(".js") {
            return false;
        }
        let file = Path::new(path);
        if let Some(dir) = file.parent() {
            if self.nearest_pkg_is_module(dir) {
                return false;
            }
        }
        // The walk was inconclusive (commonjs or no package.json): the
        // full-file ESM-syntax sniff decides, cached per path + mtime.
        let mtime = std::fs::metadata(file).ok().and_then(|m| m.modified().ok());
        if let Some(mtime) = mtime {
            if let Some((seen, verdict)) = self.verdicts.lock().unwrap().get(file) {
                if *seen == mtime {
                    return *verdict;
                }
            }
        }
        let verdict = match std::fs::read_to_string(file) {
            Ok(src) => !has_esm_syntax(&src),
            Err(_) => false,
        };
        if let Some(mtime) = mtime {
            self.verdicts
                .lock()
                .unwrap()
                .insert(file.to_path_buf(), (mtime, verdict));
        }
        verdict
    }
}

impl CjsCache {
    /// Whether `path` is an ES module that calls a `require` it never
    /// declares: a bundler-only build no ESM runtime can evaluate (turndown's
    /// `module` entry requires its Node DOM parser on first use), cached per
    /// path + mtime.
    fn esm_calls_require(&self, path: &str) -> bool {
        if !(path.ends_with(".js") || path.ends_with(".mjs")) || self.is_cjs_file(path) {
            return false;
        }
        let file = Path::new(path);
        let mtime = std::fs::metadata(file).ok().and_then(|m| m.modified().ok());
        if let Some(mtime) = mtime {
            if let Some((seen, verdict)) = self.requires.lock().unwrap().get(file) {
                if *seen == mtime {
                    return *verdict;
                }
            }
        }
        let verdict = std::fs::read_to_string(file)
            .map(|src| calls_undeclared_require(&src))
            .unwrap_or(false);
        if let Some(mtime) = mtime {
            self.requires
                .lock()
                .unwrap()
                .insert(file.to_path_buf(), (mtime, verdict));
        }
        verdict
    }
}

/// Whether module code calls a `require` no scope of its own declares (a
/// `createRequire` result or a wrapper's parameter is declared): directly,
/// through a member (`require.resolve(id)`, esbuild's `__require` shim
/// calling `require.apply`) or as `(0, require)(id)`. A call guarded by
/// `typeof require` counts too: Node's entry, which it then gets, is Vite's
/// pick anyway.
fn calls_undeclared_require(src: &str) -> bool {
    use oxc_ast::ast::{CallExpression, Expression};
    use oxc_ast_visit::{walk, Visit};

    struct Scan<'s> {
        scoping: &'s oxc_semantic::Scoping,
        calls: bool,
    }
    impl Scan<'_> {
        fn global_require(&self, expr: &Expression) -> bool {
            match expr.without_parentheses() {
                Expression::Identifier(id) => {
                    id.name == "require"
                        && id
                            .reference_id
                            .get()
                            .is_some_and(|r| self.scoping.get_reference(r).symbol_id().is_none())
                }
                Expression::SequenceExpression(seq) => seq
                    .expressions
                    .last()
                    .is_some_and(|e| self.global_require(e)),
                _ => false,
            }
        }
    }
    impl<'a> Visit<'a> for Scan<'_> {
        fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
            let callee = it.callee.without_parentheses();
            let object = match callee {
                Expression::StaticMemberExpression(m) => Some(&m.object),
                Expression::ComputedMemberExpression(m) => Some(&m.object),
                _ => None,
            };
            if self.global_require(callee) || object.is_some_and(|o| self.global_require(o)) {
                self.calls = true;
            }
            walk::walk_call_expression(self, it);
        }
    }

    static WORD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let word = WORD.get_or_init(|| regex::Regex::new(r"\brequire\b").expect("require regex"));
    if !word.is_match(src) {
        return false;
    }
    let allocator = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, src, oxc_span::SourceType::mjs()).parse();
    if !parsed.diagnostics.is_empty() {
        return false;
    }
    let semantic = oxc_semantic::SemanticBuilder::new()
        .build(&parsed.program)
        .semantic;
    let mut scan = Scan {
        scoping: semantic.scoping(),
        calls: false,
    };
    scan.visit_program(&parsed.program);
    scan.calls
}

/// The package a bare specifier names (`@scope/name` or `name`), or None for
/// a relative, absolute, `#` or builtin one.
fn bare_package(spec: &str) -> Option<&str> {
    if spec.starts_with('.') || spec.starts_with('/') || spec.starts_with('#') {
        return None;
    }
    if oj_server::is_node_builtin(spec) || spec.contains(':') {
        return None;
    }
    let segments = if spec.starts_with('@') { 2 } else { 1 };
    let end = spec
        .match_indices('/')
        .nth(segments - 1)
        .map_or(spec.len(), |(i, _)| i);
    Some(&spec[..end])
}

fn has_esm_syntax(src: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?:^|[\n;])\s*export\s|(?:^|[\n;])\s*import\s[^(]")
            .expect("esm syntax regex")
    });
    re.is_match(src)
}

fn json_str(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

/// Classify a resolved filesystem path into the module id the host serves: a
/// plain path (source modules, svg, json, mdx), or a path with an `?ojasset` /
/// `?react` tag for asset intents, styles and importable assets (resolve
/// first, classify second — Vite's ordering). A source module's id is the
/// path as given.
fn classify_id<'a>(
    root: &Path,
    abs: &'a str,
    intent: Option<&'static str>,
    svg_react: bool,
) -> Cow<'a, str> {
    if svg_react {
        return Cow::Owned(format!("{abs}?react"));
    }
    if let Some(kind) = intent {
        return Cow::Owned(format!("{abs}?ojasset={kind}"));
    }
    let ext = ext_of(abs).to_ascii_lowercase();
    if oj_server::is_style_ext(&ext) {
        return Cow::Owned(format!("{abs}?ojasset=css"));
    }
    // wasm is asset-classified like the loader (URL export only). A plain
    // import is `asset`: served like `?url`, but its id has no query. An
    // import carrying a query of its own (`hero.png?w=64`) is left as it
    // is, for the plugin that answers that query (an `enforce: "pre"` load
    // runs before Vite's asset plugin): tagged, the plugin would read its
    // query with the tag appended, or never see the id.
    if !abs.contains('?') && (oj_server::is_importable_asset(root, abs) || ext == "wasm") {
        return Cow::Owned(format!("{abs}?ojasset=asset"));
    }
    Cow::Borrowed(abs)
}

/// The intent query the loader recognized on a specifier, parsed like the
/// build (Vite's query grammar: `?worker&url`, `?url&no-inline`, ...). A
/// specifier with no intent comes back as it is.
fn split_intent(spec: &str) -> (Cow<'_, str>, Option<&'static str>, bool) {
    let Some((clean, query)) = crate::build::split_asset_query(spec) else {
        return (Cow::Borrowed(spec), None, false);
    };
    let tag: &'static str = match query.as_str() {
        "react" if clean.ends_with(".svg") => return (Cow::Owned(clean), None, true),
        "raw" => "raw",
        "url" => "url",
        // `?no-inline`: the url, never a data URL (Vite's shouldInline).
        "no-inline" => "no-inline",
        "inline" => "inline",
        // Unbundled dev ignores `&inline` on a worker (Vite's worker load only
        // inlines when the environment is bundled), so `&url` wins whenever it
        // appears -- the build's precedence is the reverse (inline first).
        "worker" | "worker&inline" => "worker",
        "worker&url" | "worker&inline&url" => match worker_type_of(spec) {
            "classic" => "worker-url:classic",
            "ignore" => "worker-url:ignore",
            _ => "worker-url",
        },
        "sharedworker" | "sharedworker&inline" => "sharedworker",
        "sharedworker&url" | "sharedworker&inline&url" => match worker_type_of(spec) {
            "classic" => "sharedworker-url:classic",
            "ignore" => "sharedworker-url:ignore",
            _ => "sharedworker-url",
        },
        _ => return (Cow::Borrowed(spec), None, false),
    };
    (Cow::Owned(clean), Some(tag), false)
}

/// The worker type oj's rewrite of `new Worker(new URL(...), opts)` carries
/// (`worker_type=`, see oj_compiler's glob/meta_glob), else `module`: what an
/// import of `./w.ts?worker` always is in Vite's dev.
fn worker_type_of(spec: &str) -> &'static str {
    let query = spec.split_once('?').map_or("", |(_, q)| q);
    match query
        .split('&')
        .find_map(|kv| kv.strip_prefix("worker_type="))
    {
        Some("classic") => "classic",
        Some("ignore") => "ignore",
        _ => "module",
    }
}

/// The Start framework-seam aliases (the retired node loader's ALIASES map):
/// resolved targets under the app or the start cache dir. start-server-core
/// imports these by bare specifier and expects the bundler to answer; one the
/// host does not map fails every document request.
/// Upstream's `src/start` lookup with no extracted alias (start-plugin-core's
/// resolveStartEntryPlan under the default `srcDirectory`): exsolve with
/// Start's extensions in its order, no directory index.
fn start_file(root: &Path) -> Option<PathBuf> {
    crate::start_bundle::START_ENTRY_EXTS
        .iter()
        .map(|ext| root.join(format!("src/start{ext}")))
        .find(|p| p.is_file())
}

/// The app's own start entry when one exists: the `package.json`
/// `imports["#tanstack-start-entry"]` target first (it wins over the
/// convention in `resolve_inner` and in the client bundle's probe), then the
/// `src/start.*` ladder. `None` means the framework-default stub serves.
/// Presence is a config-time input (upstream resolves it once in its plugin's
/// `config` hook), so the dev watcher restarts on a flip of this answer.
pub(crate) fn app_start_entry(root: &Path) -> Option<PathBuf> {
    let declared = std::fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| {
            v.get("imports")?
                .get("#tanstack-start-entry")?
                .as_str()
                .map(String::from)
        });
    if let Some(target) = declared {
        let p = root.join(target);
        if p.is_file() {
            return Some(p);
        }
    }
    start_file(root)
}

/// `entries`: the router and start entries as Start resolved them
/// ([`crate::start_bundle::StartEntries`]). The `#tanstack-start-entry`
/// target is the app's file when it has one, else the bundled stub: upstream
/// resolves this entry the same way (`startFilePath ?? defaultEntryPaths.start`
/// in start-plugin-core's planning.ts), and its default entry is exactly the
/// stub's content (`export const startInstance = undefined`). Resolving to
/// the stub while a real start entry exists silently drops the app's
/// `createStart` options: request middleware server-side and function
/// middleware on every server-fn call. The app's package.json `imports`
/// still wins over both in `resolve_inner`.
fn framework_aliases(
    cache: &Path,
    entries: &crate::start_bundle::StartEntries,
) -> Vec<(String, PathBuf)> {
    vec![
        ("#tanstack-router-entry".into(), entries.router.clone()),
        (
            "#tanstack-start-entry".into(),
            entries
                .start
                .clone()
                .unwrap_or_else(|| cache.join("start-entry.ts")),
        ),
        (
            "#tanstack-start-plugin-adapters".into(),
            cache.join("empty-plugin-adapters.ts"),
        ),
        (
            "#tanstack-start-server-fn-resolver".into(),
            cache.join("server-fn-resolver.mjs"),
        ),
        (
            "tanstack-start-manifest:v".into(),
            cache.join("manifest-dev.ts"),
        ),
        (
            "tanstack-start-injected-head-scripts:v".into(),
            cache.join("injected-head-scripts.ts"),
        ),
        (
            "@cloudflare/vite-plugin/server".into(),
            cache.join("cf-server.mjs"),
        ),
        // Vite externalizes `cloudflare:*` into workerd; here there is no
        // workerd, so the one module server fns actually use resolves to a
        // dev stub whose `env` comes from the wrangler vars. Other
        // cloudflare:* ids fall to the empty-module net in resolve.
        ("cloudflare:workers".into(), cache.join("cf-workers.mjs")),
        // Start's default server entry is oj's runner entry: an app
        // `server.entry` that wraps it composes the same way as in Vite.
        (
            "@tanstack/react-start/server-entry".into(),
            cache.join("server-entry.tsx"),
        ),
    ]
}

/// The file a resolution names, for import protection: the module id behind
/// a URL this host minted, or the file an external `file:` URL points at.
fn resolved_file(resolved: &HostResolved) -> Option<String> {
    match resolved {
        HostResolved::Url(url) => versioned_id(url),
        HostResolved::External(spec) => {
            let url = url::Url::parse(spec)
                .ok()
                .filter(|u| u.scheme() == "file")?;
            Some(url.to_file_path().ok()?.to_string_lossy().into_owned())
        }
    }
}

/// What the server render does with an import protection violation.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Resolve as usual: the violation is not one Start's plugin would act
    /// on here. A denied file resolved this way loads as its mock
    /// (`load_id`, Start's self-denial transform).
    Resolve,
    /// The import fails with the violation.
    Fail(String),
    /// The import resolves to the mock, after its warnings are printed.
    Mock(Mocked),
}

/// The server render's answer for an import with a violation: `outcome` is
/// the violation's message under `"error"`, or the mock under `"mock"`.
///
/// Either stands for every import Vite's import analysis resolves through
/// the plugins (`analyzed`, `SsrBridge::import_analyzed`): Start's plugin
/// is an `enforce: "pre"` resolveId hook, and Vite's ssr import analysis
/// resolves each import through the plugin container, a relative or
/// `/`-rooted specifier as much as a bare one. Under `"error"` in serve the
/// plugin never defers (`shouldDeferViolation`) and throws from the hook
/// (`handleViolation`), which fails the import; under `"mock"` it warns and
/// mocks. An import Vite externalizes ahead of the plugins keeps its
/// resolution, and a denied file it names loads as its mock (`load_id`,
/// Start's self-denial transform). The question takes a plain resolution
/// and is asked only here, for the violation. A mock the render drops is
/// withdrawn, so its warnings, recorded as reported when it was built, are
/// printed the next time they come.
fn verdict(
    ip: &ImportProtection,
    outcome: Result<Mocked, String>,
    analyzed: impl FnOnce() -> bool,
) -> Verdict {
    if !analyzed() {
        if let Ok(mocked) = outcome {
            ip.withdraw(mocked);
        }
        return Verdict::Resolve;
    }
    match outcome {
        Err(message) => Verdict::Fail(message),
        Ok(mocked) => Verdict::Mock(mocked),
    }
}

pub struct StartHost {
    bridge: SsrBridge,
    root: PathBuf,
    /// `publicDir` (adopted from the config); `None` when disabled.
    public_dir: Option<PathBuf>,
    /// The client's `build.assetsInlineLimit`: dev inlines an `.svg` under
    /// it, as Vite's `fileToDevUrl` does for build parity.
    inline_limit: u64,
    /// The Start framework-seam aliases (the loader's ALIASES map): resolved
    /// targets under the app or the start cache dir.
    aliases: Vec<(String, PathBuf)>,
    no_external: NoExternal,
    graph: VersionGraph,
    /// buildStart for the ssr plugin container ran (once per session), so
    /// compile-on-startup plugins have their state before any load().
    plugins_started: tokio::sync::OnceCell<()>,
    warned_schemes: Mutex<HashSet<String>>,
    /// Memoized CJS detection (package type per dir, ESM sniff per file).
    cjs: CjsCache,
    /// The route files the generated route tree imports: the ones the
    /// server's route splitter compiles.
    route_files: crate::start_bundle::route_tree::RouteFiles,
    /// The splitter's configured groupings (`codeSplittingOptions.
    /// defaultBehavior`); None for its default.
    groupings: Option<oj_compiler::route_split::Groupings>,
    /// The plugin host runs Start's own route code splitter (the config
    /// sets `splitBehavior` or `compilerPlugins`, which only it runs): the
    /// server's modules are split by its plugins, after the compile.
    routes_split_in_host: bool,
    /// Start's import protection for a dev server on no plugin host (the
    /// client bundle's too, see `StartConfig::import_protection`); one with
    /// a host checks with the host's.
    import_protection: Option<Arc<ImportProtection>>,
}

impl StartHost {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        root: PathBuf,
        cache: &Path,
        bridge: SsrBridge,
        no_external: oj_config::SsrExternals,
        public_dir: Option<PathBuf>,
        inline_limit: u64,
        entries: &crate::start_bundle::StartEntries,
        route_tree: PathBuf,
        add_extensions: oj_route_tree::AddExtensions,
        groupings: Option<oj_compiler::route_split::Groupings>,
        routes_split_in_host: bool,
        import_protection: Option<Arc<ImportProtection>>,
    ) -> Arc<StartHost> {
        let aliases = framework_aliases(cache, entries);
        Arc::new(StartHost {
            import_protection,
            bridge,
            root,
            public_dir,
            inline_limit,
            aliases,
            no_external: NoExternal::new(no_external),
            graph: VersionGraph::default(),
            plugins_started: tokio::sync::OnceCell::new(),
            warned_schemes: Mutex::new(HashSet::new()),
            cjs: CjsCache::default(),
            route_files: crate::start_bundle::route_tree::RouteFiles::new(route_tree)
                .with_add_extensions(add_extensions),
            groupings,
            routes_split_in_host,
        })
    }

    pub(crate) fn graph(&self) -> &VersionGraph {
        &self.graph
    }

    /// buildStart on the ssr plugin container, once, before its first use:
    /// Vite runs it before any module loads, and compile-on-startup plugins
    /// (i18n barrels) serve their state from load(). A throwing plugin is
    /// logged with attribution and skipped, never taking the dev server down.
    async fn ensure_plugins_started(&self) {
        self.plugins_started
            .get_or_init(|| async {
                let Some(host) = self.bridge.plugin_host().await else {
                    return;
                };
                if let Err(e) = host.build_start().await {
                    eprintln!("{}", crate::start_bundle::host::build_start_skipped(&e));
                }
            })
            .await;
    }

    /// Start's import protection, where oj checks imports itself: the one
    /// the dev server's plugin host carries, or the dev server's own on no
    /// host; the client bundle shares either.
    async fn import_protection(&self) -> Option<Arc<ImportProtection>> {
        match self.bridge.plugin_host().await {
            Some(host) => host.import_protection(),
            None => self.import_protection.clone(),
        }
    }

    /// Import protection forgets what it learned about each changed file,
    /// ahead of the modules being read again.
    async fn forget_imports(&self, changed: &[PathBuf]) {
        if let Some(ip) = self.import_protection().await {
            for file in changed {
                ip.changed(Side::Server, &file.to_string_lossy());
            }
        }
    }

    fn alias_target(&self, spec: &str) -> Option<&Path> {
        self.aliases
            .iter()
            .find(|(find, _)| find == spec)
            .map(|(_, target)| target.as_path())
    }

    fn stub_specifier(&self, spec: &str) -> String {
        let scheme = spec.split(':').next().unwrap_or("").to_string();
        if self.warned_schemes.lock().unwrap().insert(scheme.clone()) {
            oj_server::log_warn!(
                "start",
                "no SSR module for the '{scheme}:' scheme (e.g. {spec}); serving an empty module"
            );
        }
        self.graph.specifier_for(&format!("{STUB_PREFIX}{spec}"))
    }

    fn module_url(&self, id: &str, importer: String) -> HostResolved {
        HostResolved::Url(self.graph.edge_specifier(id, importer))
    }

    /// [`resolve_unchecked`](Self::resolve_unchecked) under Start's import
    /// protection, on the server side. A marker import is its marker module.
    /// A denied import fails with the violation, or resolves to its mock,
    /// where Start's plugin would have seen it: any import the render's
    /// import analysis resolves through the plugins (see [`verdict`]). One
    /// Vite externalizes ahead of them resolves as before, and a denied file
    /// it names loads as its mock (`load_id`).
    async fn resolve_inner(
        &self,
        importer: &str,
        spec: &str,
    ) -> Result<Option<HostResolved>, String> {
        let from = importer_id(importer);
        let Some(ip) = self.import_protection().await else {
            return self.resolve_unchecked(from, spec).await;
        };
        let own = |id: String| {
            let id = id.trim_start_matches('\0').to_string();
            Ok(Some(self.module_url(&id, from.clone())))
        };
        if let Some(id) = import_protection::resolve_virtual(spec) {
            return own(id);
        }
        // Asked only for an import with a violation: the plain resolution
        // it takes is work the rest of the imports skip.
        let analyzed = || self.bridge.import_analyzed(&from, spec);
        // The wording a throwing resolveId hook fails an import with.
        let denied = |message: String| {
            format!(
                "resolveId of {spec} from {from} failed: Error: [plugin:tanstack-start-core:import-protection] {message}"
            )
        };
        let warn = crate::start_bundle::import_protection::warn;
        match ip.before_resolve(Side::Server, &from, spec) {
            Before::Pass => self.resolve_unchecked(from, spec).await,
            Before::Virtual(id) => own(id),
            Before::Denied(message) => match verdict(&ip, Err(message), analyzed) {
                Verdict::Fail(message) => Err(denied(message)),
                Verdict::Resolve | Verdict::Mock(_) => self.resolve_unchecked(from, spec).await,
            },
            Before::Mocked(mocked) => match verdict(&ip, Ok(mocked), analyzed) {
                Verdict::Mock(mocked) => {
                    warn(&mocked.warnings);
                    match mocked.id {
                        Some(id) => own(id),
                        None => self.resolve_unchecked(from, spec).await,
                    }
                }
                Verdict::Fail(message) => Err(denied(message)),
                Verdict::Resolve => self.resolve_unchecked(from, spec).await,
            },
            Before::Check => {
                let resolved = self.resolve_unchecked(from.clone(), spec).await;
                let file = resolved
                    .as_ref()
                    .ok()
                    .and_then(|resolved| resolved.as_ref().and_then(resolved_file));
                let checked = match ip.after_resolve(Side::Server, &from, spec, file.as_deref()) {
                    Ok(After::Keep) => return resolved,
                    Ok(After::Mocked(mocked)) => Ok(mocked),
                    Err(message) => Err(message),
                };
                match verdict(&ip, checked, analyzed) {
                    Verdict::Resolve => resolved,
                    Verdict::Fail(message) => Err(denied(message)),
                    Verdict::Mock(mocked) => {
                        warn(&mocked.warnings);
                        match mocked.id {
                            Some(id) => own(id),
                            None => resolved,
                        }
                    }
                }
            }
        }
    }

    /// `importer_id` is the importer's module id (see [`importer_id`]), which
    /// the caller has already.
    async fn resolve_unchecked(
        &self,
        importer_id: String,
        spec: &str,
    ) -> Result<Option<HostResolved>, String> {
        // The framework-seam aliases first, from every importer (tanstack's
        // own dist imports `tanstack-start-manifest:v` and friends). For
        // `#`-prefixed keys the app's own package.json `imports` wins over the
        // convention, so the resolver gets the first try.
        if let Some(target) = self.alias_target(spec) {
            let bridge_first = spec.starts_with('#');
            if !bridge_first {
                if let Some(hit) = probe(target) {
                    return Ok(Some(self.module_url(&hit.to_string_lossy(), importer_id)));
                }
            } else {
                if let Ok(StartResolution::Module(id)) =
                    self.bridge.resolve_start(&importer_id, spec).await
                {
                    return Ok(Some(self.module_url(&id, importer_id)));
                }
                if let Some(hit) = probe(target) {
                    return Ok(Some(self.module_url(&hit.to_string_lossy(), importer_id)));
                }
            }
        }

        let is_plugin_shaped = spec.starts_with("virtual:") || spec.starts_with('\0');

        // node_modules internals resolve with plain Node semantics, as they
        // did under the node runner (only aliases and plugin ids cross) —
        // except bare specifiers. This importer was entered through the entry
        // the Vite-style resolver picked (mainFields: often an ESM `module`
        // entry plain Node would never choose), so its bare imports must
        // follow the same rule, or an ESM dependency file gets strict-linked
        // against a sibling dependency's CJS `main` — a UMD wrapper there
        // defeats the CJS named-export lexer (drei's ESM
        // `import { getGPUTier } from "detect-gpu"` resolved to the UMD and
        // died at link). `#` imports and Node builtins keep Node semantics —
        // a builtin outranks an installed polyfill package of the same name
        // here, as under Node and Vite SSR — and an unresolvable bare name
        // falls back to them too. A relative path keeps Node semantics while
        // its exact target exists; when it does not, the importer is a
        // bundler-only ESM build the Vite-style resolver picked
        // (functions-js's `module` entry re-exports from the extensionless
        // './FunctionsClient'), so the same resolver finishes the edge —
        // extension inference, and a directory's package.json entry under
        // the server mainFields — where plain Node 500s with
        // ERR_MODULE_NOT_FOUND on every request before first render. Every
        // specifier starting with `.` is relative here, as Vite's resolve
        // plugin reads it (`id[0] === '.'`, plugins/resolve.ts): a bare `.`
        // or `..` names the importer's own directory or its parent (antd's
        // `es/*/style/pure-panel.js` imports `'.'`), which Node's ESM
        // loader refuses with ERR_UNSUPPORTED_DIR_IMPORT and the resolver
        // finishes at its `index.js`, as it does for `./style`.
        // A dependency module the host claimed for the pipeline is past this:
        // Vite never externalizes a relative or absolute specifier
        // (createIsExternal), so the imports of a module it transformed go
        // through the plugins too, and a component library's
        // `import "./select.css"` reaches the css pipeline instead of the
        // runtime loading the stylesheet as JavaScript. A builtin still
        // short-circuits first, as in Vite, so an installed polyfill package
        // of the same name never shadows it.
        if importer_id.contains("/node_modules/")
            && !is_plugin_shaped
            && (!self.claims_dependency(&importer_id) || oj_server::is_node_builtin(spec))
        {
            let bare = !spec.starts_with('.')
                && !spec.starts_with('/')
                && !spec.starts_with('#')
                && !oj_server::is_node_builtin(spec);
            if bare {
                if let Ok(StartResolution::Dependency(p)) =
                    self.bridge.resolve_start(&importer_id, spec).await
                {
                    if let Some(node) =
                        self.vite_external_instead(&importer_id, spec, &p.to_string_lossy())
                    {
                        return Ok(Some(node));
                    }
                    if let Ok(u) = url::Url::from_file_path(&p) {
                        return Ok(Some(HostResolved::External(u.to_string())));
                    }
                }
            }
            if spec.starts_with('.') {
                if let Some(dir) = Path::new(&importer_id).parent() {
                    if !normalize_path(&dir.join(spec)).is_file() {
                        if let Ok(StartResolution::Dependency(p)) =
                            self.bridge.resolve_start(&importer_id, spec).await
                        {
                            if let Ok(u) = url::Url::from_file_path(&p) {
                                return Ok(Some(HostResolved::External(u.to_string())));
                            }
                        }
                    }
                }
            }
            return Ok(Some(HostResolved::External(spec.to_string())));
        }

        let (clean, intent, svg_react) = split_intent(spec);

        // Vite resolves an import once, as written: every resolveId hook sees
        // its query (`x.css?url`), and the intent is the answer's own query.
        // A /-prefixed id first goes to the `pre` hooks, then resolves against
        // the project root (Vite's asSrc) and publicDir; a real absolute fs
        // path falls through.
        if clean.starts_with('/') {
            if clean != spec {
                if let Some(hit) = self.bridge.resolve_start_pre(&importer_id, spec).await? {
                    return self.resolved(hit, spec, &importer_id);
                }
            }
            let rel = clean.trim_start_matches('/');
            let public_hit = || {
                self.public_dir
                    .as_ref()
                    .and_then(|public| probe(&public.join(rel)))
            };
            if let Some(hit) = probe(&self.root.join(rel)).or_else(public_hit) {
                let hit = hit.to_string_lossy();
                let id = classify_id(&self.root, &hit, intent, svg_react);
                return Ok(Some(self.module_url(&id, importer_id)));
            }
        }

        let resolution = self
            .bridge
            .resolve_start(&importer_id, spec)
            .await
            .map_err(|e| format!("{e} (imported from {importer_id})"))?;
        self.resolved(resolution, spec, &importer_id)
    }

    /// The file Vite's module runner would load for the bare `spec`, in
    /// place of the ESM build `file` the resolver picked, when that build
    /// calls an undeclared `require`. Vite loads every external as fetchModule
    /// resolves it (tryNodeResolve: mainFields ["main"], the external
    /// conditions), so turndown runs as its CommonJS `main` there; the
    /// `module` entry oj prefers for externals throws "require is not
    /// defined" on import. None (the picked file stands) for an aliased
    /// import, which Vite never externalizes, or another package's file.
    fn vite_external_instead(
        &self,
        importer: &str,
        spec: &str,
        file: &str,
    ) -> Option<HostResolved> {
        let package = bare_package(spec)?;
        if pkg_name_of_path(file) != Some(package) || !self.cjs.esm_calls_require(file) {
            return None;
        }
        let vite = self.bridge.resolve_external(importer, spec)?;
        let url = url::Url::from_file_path(&vite).ok()?;
        Some(HostResolved::External(url.to_string()))
    }

    /// The host's answer for `spec`, resolved to `resolution`: the intent and
    /// svg `?react` read off the resolved id's own query, which a plugin may
    /// have rewritten (Vite's import analysis uses the id it got).
    fn resolved(
        &self,
        resolution: StartResolution,
        spec: &str,
        importer_id: &str,
    ) -> Result<Option<HostResolved>, String> {
        let importer_id = importer_id.to_string();
        match resolution {
            StartResolution::Module(id) if Path::new(&id).is_absolute() => {
                let (file, intent, svg_react) = split_intent(&id);
                let tagged = classify_id(&self.root, &file, intent, svg_react);
                // A CommonJS file (a linked `file:` dependency, a .cjs
                // module) is Node's to load: byonm gives it require
                // semantics and lexed named exports, like the node
                // loader's fall-through did.
                if tagged == file && file == id && self.cjs.is_cjs_file(&file) {
                    if let Ok(u) = url::Url::from_file_path(&*file) {
                        return Ok(Some(HostResolved::External(u.to_string())));
                    }
                }
                Ok(Some(self.module_url(&tagged, importer_id)))
            }
            // A plugin's module id, used as is.
            StartResolution::Module(id) => Ok(Some(self.module_url(&id, importer_id))),
            StartResolution::Dependency(p) => {
                let p = p.to_string_lossy();
                let (abs, intent, svg_react) = split_intent(&p);
                let ext = ext_of(&abs).to_ascii_lowercase();
                // A dependency file that is no JavaScript is the host's,
                // never the runtime's: Vite externalizes a resolved file
                // only when `canExternalizeFile` admits it (js, mjs, cjs or
                // no extension; external.ts), so a package's `.svg` goes
                // through its asset plugin and is its URL, where Node would
                // parse the markup as a module.
                if svg_react
                    || intent.is_some()
                    || ext == "svg"
                    || oj_server::is_style_ext(&ext)
                    || (!abs.contains('?') && oj_server::is_importable_asset(&self.root, &abs))
                {
                    let id = classify_id(&self.root, &abs, intent, svg_react);
                    return Ok(Some(self.module_url(&id, importer_id)));
                }
                // A dependency the pipeline claims (`ssr.noExternal`, raw TS)
                // is a module of the graph like an app module: Vite's module
                // runner evaluates noExternal dependencies itself and clears
                // them with the app on every SSR reload (hmrHandler
                // full-reload: evaluatedModules.clear()). Versioned, with its
                // importer edges, an app edit re-evaluates the dependency
                // modules above it; TanStack's start-server-core caches the
                // app's router entry in module state (`entriesPromise`) and
                // would otherwise keep serving the first one.
                if self.claims_dependency(&abs) {
                    return Ok(Some(self.module_url(&abs, importer_id)));
                }
                if let Some(node) = self.vite_external_instead(&importer_id, spec, &abs) {
                    return Ok(Some(node));
                }
                // Hand the engine the exact file the Vite-style resolver
                // picked (mainFields, extension probing, exports conditions,
                // legacy directory entries); byonm loads it with Node
                // semantics (CJS translation included).
                match url::Url::from_file_path(&*abs) {
                    Ok(u) => Ok(Some(HostResolved::External(u.to_string()))),
                    Err(_) => Ok(Some(HostResolved::External(abs.into_owned()))),
                }
            }
            StartResolution::Bare(bare) => {
                // Unresolved, the name is Node's without the intent query;
                // a plugin's own answer (a remote URL) stands as it is.
                let bare = if bare == spec {
                    split_intent(spec).0.into_owned()
                } else {
                    bare
                };
                // A scheme Node's loader would reject (an un-aliased
                // `cloudflare:*`) becomes an empty module instead of taking
                // the server down; `node:` and bare npm names stay external.
                if let Ok(u) = url::Url::parse(&bare) {
                    if u.scheme().len() > 1 && u.scheme() != "node" {
                        return Ok(Some(HostResolved::Url(self.stub_specifier(&bare))));
                    }
                }
                Ok(Some(HostResolved::External(bare)))
            }
        }
    }

    async fn load_inner(
        &self,
        specifier: &str,
        requested_json: bool,
    ) -> Result<Option<HostModule>, String> {
        // Plain file loads (byonm-resolved) the host still claims: json as
        // ESM with named exports, and noExternal dependencies through the
        // transform pipeline (define/env/glob, plugin transforms).
        let Some(id) = versioned_id(specifier) else {
            return self.load_unversioned(specifier, requested_json).await;
        };
        self.ensure_plugins_started().await;

        let module = self.load_id(&id).await?;
        self.graph.record_loaded(&id);
        Ok(Some(module))
    }

    /// A node_modules file the host loads through the transform pipeline
    /// instead of leaving it to the runtime.
    fn claims_dependency(&self, path: &str) -> bool {
        path.contains("/node_modules/")
            && (ts_source_ext(path) || self.no_external.matches_path(path))
            && src_lang(path).is_some()
            && !self.cjs.is_cjs_file(path)
    }

    async fn load_unversioned(
        &self,
        specifier: &str,
        requested_json: bool,
    ) -> Result<Option<HostModule>, String> {
        let Ok(u) = url::Url::parse(specifier) else {
            return Ok(None);
        };
        if u.scheme() != "file" {
            return Ok(None);
        }
        let Ok(path) = u.to_file_path() else {
            return Ok(None);
        };
        let path_str = path.to_string_lossy().into_owned();
        if !path_str.contains("/node_modules/") {
            return Ok(None);
        }
        if path_str.ends_with(".json") {
            // `import data from "./data.json" with { type: "json" }` in a
            // dependency the runtime loads itself (every module of the app,
            // and of a claimed dependency, has its static attributes dropped
            // by the SSR compile): Vite externalizes the package and Node
            // loads the file as a JSON module (`runExternalModule`), so the
            // runtime does here. The json plugin's JavaScript module would be
            // no match for the JSON module the import asks for.
            if requested_json {
                return Ok(None);
            }
            // Vite's json plugin (namedExports) for dependency json too.
            let code = self
                .bridge
                .load_module(&path_str)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(Some(HostModule {
                code,
                module_type: HostModuleType::JavaScript,
            }));
        }
        // `ssr.noExternal` dependencies run through the pipeline (Vite
        // bundles them through its plugins); everything else is byonm's —
        // except TypeScript/JSX sources, which the runtime refuses to
        // type-strip under node_modules. Vite never externalizes those either
        // (canExternalizeFile allows only js/mjs/cjs), so they take the
        // pipeline unconditionally. A claimed file reached here was imported
        // natively by an unclaimed dependency (resolve_inner versions every
        // other claimed import), so it shares that importer's lifetime, as a
        // native import of a noExternal package does under Vite.
        if !self.claims_dependency(&path_str) {
            return Ok(None);
        }
        self.ensure_plugins_started().await;
        let source = std::fs::read_to_string(&path).map_err(|e| format!("read {path_str}: {e}"))?;
        // The module as the render read it, ahead of its imports' resolution:
        // what a marker import of it is stamped with.
        if let Some(ip) = self.import_protection().await {
            ip.read(Side::Server, &path_str, &source);
        }
        let code = self
            .bridge
            .transform_module(&path_str, source, false, true)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Some(HostModule {
            code,
            module_type: HostModuleType::JavaScript,
        }))
    }

    async fn load_id(&self, id: &str) -> Result<HostModule, String> {
        let js = |code: String| HostModule {
            code,
            module_type: HostModuleType::JavaScript,
        };
        if let Some(spec) = id.strip_prefix(STUB_PREFIX) {
            let _ = spec;
            return Ok(js("export default {};".into()));
        }
        if let Some(ip) = self.import_protection().await {
            if let Some(code) = import_protection::load_virtual(&format!("\0{id}")) {
                return Ok(js(code));
            }
            // A file denied to the server that an importer outside import
            // protection reached: its mock, as Start's self-denial serves.
            let file = id.split('?').next().unwrap_or(id);
            if ip.denies(Side::Server, file) {
                let code = std::fs::read_to_string(file).unwrap_or_default();
                if let Some(mock) = ip.self_denial(Side::Server, file, &code) {
                    return Ok(js(mock));
                }
            }
        }

        let (clean, query) = match id.split_once('?') {
            Some((c, q)) => (c.to_string(), Some(q.to_string())),
            None => (id.to_string(), None),
        };
        let is_path = Path::new(&clean).is_absolute();

        // svgr: the plugin owns .svg modules (bare and ?react); without a
        // claiming plugin the module is its served URL. An intent on the
        // import (`?raw`, `?inline`, `?url`) is not the plugin's: Vite's
        // vite:asset answers `?raw` with the file's text before any rule
        // on the extension (`rawRE` first in its load), and an SVG
        // component plugin's filter never matches the queried id.
        let intent = query.as_deref().and_then(|q| q.strip_prefix("ojasset="));
        if is_path && clean.ends_with(".svg") && intent.is_none() {
            let plugin_id = match &query {
                Some(q) => format!("{clean}?{q}"),
                None => clean.clone(),
            };
            let loaded = match self.bridge.plugin_host().await {
                Some(host) if host.hook_wants_load(&plugin_id) => {
                    host.load(&plugin_id).await.ok().flatten()
                }
                _ => None,
            };
            // Unclaimed: vite:asset's value, the data URL of a small svg
            // (Vite's dev inlines what the build would) or the served url.
            let code = loaded.unwrap_or_else(|| {
                let value = crate::start_bundle::assets::dev_svg_inline(
                    Path::new(&clean),
                    id,
                    self.inline_limit,
                )
                .unwrap_or_else(|| format!("{}/@oj-start/fs{clean}", self.bridge.start_url_base()));
                format!("export default {};", json_str(&value))
            });
            return Ok(js(code));
        }

        if let Some(kind) = intent {
            let code = self.asset_module(&clean, kind).await?;
            return Ok(js(self.asset_transform(&clean, kind, code).await?));
        }

        // An asset under a query no intent names (vite-imagetools'
        // `x.webp?w=768`): the load hooks Vite runs before vite:asset see the
        // full id; unclaimed, it is the file's served URL, as vite:asset's.
        if is_path && query.is_some() && oj_server::is_importable_asset(&self.root, &clean) {
            let loaded = match self.bridge.plugin_host().await {
                Some(host) if host.hook_wants_load(id) => {
                    host.load_pre(id).await.map_err(|e| format!("{id}: {e}"))?
                }
                _ => None,
            };
            return match loaded {
                Some(code) => self
                    .bridge
                    .transform_module(id, code, true, true)
                    .await
                    .map(js)
                    .map_err(|e| e.to_string()),
                None => Ok(js(self.asset_module(&clean, "url").await?)),
            };
        }

        if !is_path {
            // A plugin virtual id: the pipeline's load() consults the plugin
            // host and compiles the result.
            return self
                .bridge
                .load_module(id)
                .await
                .map(js)
                .map_err(|e| e.to_string());
        }

        if clean.ends_with(".json") {
            return self
                .bridge
                .load_module(&clean)
                .await
                .map(js)
                .map_err(|e| e.to_string());
        }

        if clean.ends_with(".mdx") {
            let raw = std::fs::read_to_string(&clean).map_err(|e| format!("read {clean}: {e}"))?;
            let compiled = match self.bridge.plugin_host().await {
                Some(host) => host
                    .transform(&raw, &clean, "{}")
                    .await
                    .map(|t| t.code)
                    .map_err(|e| e.to_string())?,
                None => return Err(format!("no plugin compiles {clean}")),
            };
            // Compile the mdx output (jsx) with the pipeline's dev-ssr
            // options; `from_plugin` keeps the compile off the .mdx path.
            let code = self
                .bridge
                .transform_module(&clean, compiled, true, false)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(js(code));
        }

        // Source modules: a plugin load() overrides the on-disk file (Vite
        // runs load before the fs read); app sources get the server-fn
        // rewrite; the pipeline does plugin transforms + compile.
        let in_deps = clean.contains("/node_modules/");
        // Vite runs load before the fs read, but only plugins whose filter can
        // claim the id are consulted; the gate skips the per-module isolate RPC
        // for everything else (the whole server graph on the first render).
        // The full id first, as Vite's load sees it: a plugin's load may key
        // on its own query (`?tsr-split=...`); then the file.
        let plugin_loaded = match self.bridge.plugin_host().await {
            Some(host) if query.is_some() && host.hook_wants_load(id) => {
                match host.load(id).await.ok().flatten() {
                    Some(code) => Some(code),
                    None if host.hook_wants_load(&clean) => host.load(&clean).await.ok().flatten(),
                    None => None,
                }
            }
            Some(host) if host.hook_wants_load(&clean) => host.load(&clean).await.ok().flatten(),
            Some(_) => {
                if oj_server::plugins::hook_gate_debug() {
                    oj_server::log_warn!("start", "hook gate skipped start load for {clean}");
                }
                None
            }
            None => None,
        };
        let from_plugin = plugin_loaded.is_some();
        let raw = match plugin_loaded {
            Some(code) => code,
            None => match std::fs::read_to_string(&clean) {
                Ok(s) => s,
                Err(_) => {
                    // Not readable and no plugin claim: the pipeline's own
                    // fallback (virtual content, precise errors).
                    return self
                        .bridge
                        .load_module(&clean)
                        .await
                        .map(js)
                        .map_err(|e| e.to_string());
                }
            },
        };
        // The module as the render read it, ahead of its imports' resolution:
        // what a marker import of it is stamped with, and what a change
        // notification compares the file against: the file's own text, not
        // what a plugin's load hook answered for it.
        if let Some(ip) = self.import_protection().await {
            let text: Option<std::borrow::Cow<'_, str>> = if from_plugin {
                std::fs::read_to_string(&clean)
                    .ok()
                    .map(std::borrow::Cow::Owned)
            } else {
                Some(std::borrow::Cow::Borrowed(raw.as_str()))
            };
            if let Some(text) = text {
                ip.read(Side::Server, &clean, &text);
                // An app module marked client-only by its own marker import:
                // its mock, as Start's self-denial serves a denied file, with
                // the violations warned about (see `marker_self_denial`).
                if !in_deps {
                    if let Some(denial) = ip.marker_self_denial(Side::Server, &clean, &text) {
                        crate::start_bundle::import_protection::warn(&denial.warnings);
                        return Ok(js(denial.code));
                    }
                }
            }
        }
        let (raw, pre_tagged) = if !in_deps {
            let root = self.root.to_string_lossy();
            let rel = clean
                .strip_prefix(root.as_ref())
                .and_then(|rest| rest.strip_prefix('/'))
                .unwrap_or(&clean)
                .to_string();
            let rewritten = |raw: String| -> Result<String, String> {
                let raw = oj_compiler::env_fns::rewrite_env_fns(
                    &raw,
                    &clean,
                    oj_compiler::env_fns::Env::Server,
                )
                .map_err(|e| format!("{clean}: {e}"))?
                .unwrap_or(raw);
                let raw = oj_compiler::server_fns::rewrite_server(
                    &raw,
                    &rel,
                    &oj_compiler::server_fns::FsModules::new(&self.root),
                )
                .unwrap_or(raw);
                // Start's server-side route splitter, after its compiler:
                // a route file the generator lists imports its component
                // lazily from `route.tsx?tsr-split=component`, which (and
                // the shared `?tsr-shared=1`) compiles out of the same file.
                // Where the host runs Start's own splitter
                // (`routes_split_in_host`), its plugins do so after this
                // compile, and the module leaves here whole.
                if self.routes_split_in_host {
                    return Ok(raw);
                }
                // The tree is read only for a module that can be a route
                // (one naming a route factory): the split needs both.
                let module = oj_compiler::route_split::Module {
                    side: oj_compiler::route_split::Side::Server,
                    dev: true,
                    is_route: query.is_none()
                        && oj_compiler::route_options::names_a_route_factory(&raw)
                        && self.route_files.contains(Path::new(&clean)),
                    groupings: self.groupings.as_ref(),
                };
                Ok(oj_compiler::route_split::split_module(&raw, id, module)
                    .map_err(|e| format!("{id}: {e}"))?
                    .unwrap_or(raw))
            };
            match self.bridge.source_tags() {
                None => (rewritten(raw)?, false),
                // Source tags go into the text first, as their plugin runs
                // ahead of Start's compiler, where a rewrite or a hosted
                // transform reads the module at its positions; a module
                // neither touches is tagged by the compile's own pass, on
                // the AST it parses anyway (no second parse). Whether a
                // rewrite can touch the module is read off its text ahead
                // of running one (the passes all start from a name the
                // source holds, or from the id's split query), so the
                // chain runs once, on the tagged text, and only where it
                // can change something.
                Some(tags) => {
                    let may_rewrite = oj_compiler::env_fns::has_factory_name(&raw)
                        || oj_compiler::server_fns::may_declare(&raw)
                        || (!self.routes_split_in_host
                            && (oj_compiler::route_options::names_a_route_factory(&raw)
                                || oj_compiler::route_split::split_query_of(id).is_some()
                                || oj_compiler::route_split::is_shared_id(id)));
                    if !may_rewrite && !self.bridge.wants_text_tags(id, &raw).await {
                        (raw, false)
                    } else {
                        let tagged =
                            oj_compiler::source_tags::tag_text(&raw, Path::new(&clean), &tags)
                                .map(|tagged| tagged.code)
                                .unwrap_or(raw);
                        (rewritten(tagged)?, true)
                    }
                }
            }
        } else {
            (raw, false)
        };
        // The plugins see the id with its query, as Vite's transforms do: a
        // route's `?tsr-split=component` is what TanStack's code splitter
        // compiles into the split-off component, from the route file's code.
        // An app module's source tags went in above: the pipeline's own
        // pre-tag (for a module a plugin claims or loaded) is skipped.
        let code = if pre_tagged {
            self.bridge
                .transform_tagged_module(id, raw, from_plugin)
                .await
        } else {
            self.bridge
                .transform_module(id, raw, from_plugin, true)
                .await
        }
        .map_err(|e| e.to_string())?;
        Ok(js(code))
    }

    /// A file's URL on the dev pipeline, as Vite's `fileToUrl` in dev.
    fn dev_url(&self, path: &str) -> String {
        let base = self.bridge.start_url_base();
        match Path::new(path).strip_prefix(&self.root) {
            Ok(rel) => format!("{base}/{}", rel.to_string_lossy()),
            Err(_) => format!("{base}/@fs{path}"),
        }
    }

    /// The SSR environment's plugin transforms over an asset's module, under
    /// Vite's id for it (`/abs/x.css?url`): vite:asset's JS goes through the
    /// whole chain, as any module. A stylesheet's `?inline` and a CSS import
    /// ran their own slots already.
    async fn asset_transform(
        &self,
        path: &str,
        kind: &str,
        code: String,
    ) -> Result<String, String> {
        let style = oj_server::is_style_ext(&ext_of(path).to_ascii_lowercase());
        if !matches!(kind, "raw" | "url" | "no-inline" | "asset") && !(kind == "inline" && !style) {
            return Ok(code);
        }
        // A plain asset import's id is the file's, as Vite's.
        let id = match kind {
            "asset" => path.to_string(),
            _ => format!("{path}?{kind}"),
        };
        match self.bridge.plugin_host().await {
            Some(host) if host.hook_wants_transform(&id, &code) => host
                .transform(&code, &id, "{}")
                .await
                .map(|t| t.code)
                .map_err(|e| format!("plugin transform error for {id}:\n{e}")),
            _ => Ok(code),
        }
    }

    async fn asset_module(&self, path: &str, kind: &str) -> Result<String, String> {
        match kind {
            "raw" => {
                let text =
                    std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
                Ok(format!("export default {};", json_str(&text)))
            }
            "inline" => {
                let ext = ext_of(path).to_ascii_lowercase();
                if oj_server::is_style_ext(&ext) {
                    // Vite's `?inline` sheet: compiled, as the client bundle
                    // inlines it.
                    self.bridge.start_dev_inline_style(Path::new(path)).await
                } else {
                    // Vite's `assetToDataURL`: an svg as `svgToDataURL` writes
                    // it, any other file base64; the client bundle, plain dev
                    // and the build write the same.
                    let bytes = std::fs::read(path).map_err(|e| format!("read {path}: {e}"))?;
                    let url = oj_server::asset_data_url(Path::new(path), &bytes);
                    Ok(format!("export default {};", json_str(&url)))
                }
            }
            "css" => {
                // The pipeline serves css modules with the client's exact
                // scoped names (oj_css) and plain css as an empty module.
                self.bridge
                    .load_module(path)
                    .await
                    .map_err(|e| e.to_string())
            }
            // Vite's unbundled worker load: the worker file's dev URL with
            // `worker_file&type=<type>` (its type `module`, or the one the
            // `new Worker` options gave), bare for `&url`, else wrapped in a
            // constructor. It is the URL the client pipeline serves the
            // compiled worker at, its env prelude included, so a rendered
            // value hydrates as is.
            k if k.starts_with("worker-url") || k.starts_with("sharedworker-url") => {
                let worker_type = k.split_once(':').map_or("module", |(_, t)| t);
                let url = format!("{}?worker_file&type={worker_type}", self.dev_url(path));
                Ok(format!("export default {};", json_str(&url)))
            }
            "worker" | "sharedworker" => {
                let ctor = if kind == "sharedworker" {
                    "SharedWorker"
                } else {
                    "Worker"
                };
                let url = format!("{}?worker_file&type=module", self.dev_url(path));
                Ok(format!(
                    "export default function WorkerWrapper(options) {{ return new {ctor}({}, {{ type: \"module\", name: options?.name }}); }}",
                    json_str(&url)
                ))
            }
            // `?url` of a small svg is its data URL in dev, as Vite's
            // `fileToDevUrl` inlines what the build would (`?url&no-inline`
            // and a large one stay the url).
            "url" => {
                let value = crate::start_bundle::assets::dev_svg_inline(
                    Path::new(path),
                    &format!("{path}?url"),
                    self.inline_limit,
                )
                .unwrap_or_else(|| format!("{}/@oj-start/fs{path}", self.bridge.start_url_base()));
                Ok(format!("export default {};", json_str(&value)))
            }
            // "no-inline", "asset" and anything unrecognized: the served-URL
            // module.
            _ => Ok(format!(
                "export default {};",
                json_str(&format!(
                    "{}/@oj-start/fs{path}",
                    self.bridge.start_url_base()
                ))
            )),
        }
    }
}

/// Serves the engine's module-host requests by calling this host. One task
/// owns the recv loop; each request gets a task of its own because deno_core
/// polls module loads CONCURRENTLY while it builds a graph — handling them
/// inline would serialize every fetch behind the slowest transform. The loop
/// ends when the engine (the sender) is gone.
fn serve_module_host(host: Arc<StartHost>, mut requests: oj_js::HostRequests) {
    tokio::spawn(async move {
        while let Some(request) = requests.recv().await {
            let host = Arc::clone(&host);
            tokio::spawn(async move {
                match request {
                    oj_js::HostRequest::Resolve {
                        importer,
                        specifier,
                        reply,
                    } => {
                        let _ = reply.send(host.resolve_inner(&importer, &specifier).await);
                    }
                    oj_js::HostRequest::Load {
                        specifier,
                        requested_json,
                        reply,
                    } => {
                        let _ = reply.send(host.load_inner(&specifier, requested_json).await);
                    }
                }
            });
        }
    });
}

/// One request into the app's fetch handler, as the bootstrap consumes it.
#[derive(Debug)]
pub struct StartRequest {
    pub method: String,
    pub url: String,
    pub host: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

/// The handler's reply: status, headers and set-cookies, with the body as a
/// stream of the chunks the handler writes, pulled from the runner one by one
/// as they come, so a server-sent event or a render's deferred content
/// reaches the client live, as Node's response streams it under Vite's
/// middleware for Start (srvx's `sendNodeResponse` pipes the web body).
pub struct StartResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub set_cookies: Vec<String>,
    pub body: StartBody,
}

/// A response body's chunks in order; an error ends it short (the stream
/// failed in the handler).
pub type StartBody = Pin<Box<dyn Stream<Item = Result<Vec<u8>, String>> + Send>>;

impl StartResponse {
    /// The whole body, read to its end (the prewarm's render).
    pub async fn body_bytes(self) -> Result<Vec<u8>, String> {
        use futures_util::TryStreamExt;
        let mut body = self.body;
        let mut out = Vec::new();
        while let Some(chunk) = body.try_next().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }
}

/// A body still being pulled from the runner that produced it. It holds that
/// runner, not the engine's lock: a pull waits for the handler's next chunk,
/// as long as that takes, and a respawn (the write lock) must never queue
/// behind it, nor every request behind the respawn, as tokio's read-write
/// lock is write-preferring. A runner replaced while a body streams lives on
/// in the body until the body ends, so the stream completes on the code that
/// started it, as a module graph swap under Vite never stops a running
/// handler. Dropped short of its end (the client went away), the body is
/// cancelled in its runner, so the handler's producer stops writing for
/// nobody, as srvx's `streamBody` cancels the reader when Node's response
/// closes.
struct InFlightBody {
    runner: Arc<JsEngine>,
    bootstrap: String,
    id: String,
    finished: bool,
}

impl InFlightBody {
    /// The stream ended in the runner, which forgot the reader: nothing is
    /// left to cancel.
    fn ended(mut self) {
        self.finished = true;
    }
}

impl Drop for InFlightBody {
    fn drop(&mut self) {
        let runner = Arc::clone(&self.runner);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.finished {
            // The last body of a replaced runner releases it: its isolate
            // thread is joined off the async workers.
            drop_runner(runner);
            return;
        }
        let bootstrap = std::mem::take(&mut self.bootstrap);
        let id = std::mem::take(&mut self.id);
        runtime.spawn(async move {
            let _ = runner
                .call(bootstrap, "cancel", vec![id.into()], None)
                .await;
            drop_runner(runner);
        });
    }
}

/// Lets go of a runner handle where dropping the last one (joining the
/// isolate's thread) cannot stall an async worker.
fn drop_runner(runner: Arc<JsEngine>) {
    if Arc::strong_count(&runner) > 1 {
        return;
    }
    tokio::task::spawn_blocking(move || drop(runner));
}

/// The next chunk of the body `id` names in `runner`, or None at its end.
async fn pull_body(
    runner: &JsEngine,
    bootstrap: &str,
    id: &str,
) -> Result<Option<Vec<u8>>, String> {
    let value = runner
        .call(bootstrap.to_string(), "pull", vec![id.into()], None)
        .await
        .map_err(|e| e.to_string())?;
    if value.get("done").and_then(|d| d.as_bool()) == Some(true) {
        return Ok(None);
    }
    Ok(Some(
        value
            .get("chunkBase64")
            .and_then(|c| c.as_str())
            .map(base64_decode)
            .unwrap_or_default(),
    ))
}

/// The Start runner handle `start_dev` calls per request. Wraps the engine so
/// a respawn (stale-instance reclaim after many reloads) is transparent:
/// requests share it behind a read lock, the respawn takes the write lock.
pub struct StartEngine {
    host: Arc<StartHost>,
    root: PathBuf,
    entry_id: String,
    bootstrap: String,
    init_env: Vec<(String, String)>,
    engine: tokio::sync::RwLock<EngineSlot>,
}

/// A spawned engine plus its one-time bootstrap init (the env priming runs
/// once per isolate; a respawn gets a fresh slot and re-primes). The engine
/// is shared: a response body in flight keeps the runner that produced it
/// until the body ends, so a respawn never cuts a stream and never waits on
/// one.
struct EngineSlot {
    engine: Arc<JsEngine>,
    inited: tokio::sync::OnceCell<()>,
}

impl EngineSlot {
    fn new(engine: JsEngine) -> EngineSlot {
        EngineSlot {
            engine: Arc::new(engine),
            inited: tokio::sync::OnceCell::new(),
        }
    }
}

impl StartEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        root: PathBuf,
        cache: &Path,
        bridge: SsrBridge,
        entry_abs: PathBuf,
        no_external: oj_config::SsrExternals,
        public_dir: Option<PathBuf>,
        inline_limit: u64,
        init_env: Vec<(String, String)>,
        entries: &crate::start_bundle::StartEntries,
        route_tree: PathBuf,
        add_extensions: oj_route_tree::AddExtensions,
        groupings: Option<oj_compiler::route_split::Groupings>,
        routes_split_in_host: bool,
        import_protection: Option<Arc<ImportProtection>>,
    ) -> anyhow::Result<StartEngine> {
        let bootstrap = cache.join("start-bootstrap.mjs");
        std::fs::write(&bootstrap, START_BOOTSTRAP_JS)?;
        let host = StartHost::new(
            root.clone(),
            cache,
            bridge,
            no_external,
            public_dir,
            inline_limit,
            entries,
            route_tree,
            add_extensions,
            groupings,
            routes_split_in_host,
            import_protection,
        );
        let engine = spawn_engine(&root, &host)?;
        Ok(StartEngine {
            host,
            root,
            entry_id: entry_abs.to_string_lossy().into_owned(),
            bootstrap: bootstrap.to_string_lossy().into_owned(),
            init_env,
            engine: tokio::sync::RwLock::new(EngineSlot::new(engine)),
        })
    }

    async fn init(&self, engine: &JsEngine) -> Result<(), String> {
        let env: serde_json::Map<String, serde_json::Value> = self
            .init_env
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect();
        engine
            .call(
                self.bootstrap.clone(),
                "init",
                vec![serde_json::Value::Object(env)],
                None,
            )
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// One request through the handler; concurrent calls interleave on the
    /// isolate (the engine's call scheduler). The reply comes back once the
    /// handler's Response resolves, its body still streaming: each chunk is
    /// one more call to the runner, made as the client reads, outside the
    /// engine's lock.
    pub async fn handle(&self, req: StartRequest) -> Result<StartResponse, String> {
        let slot = self.engine.read().await;
        slot.inited
            .get_or_try_init(|| self.init(&slot.engine))
            .await?;
        let engine = &slot.engine;
        let entry = self.host.graph().specifier_for(&self.entry_id);
        let payload = serde_json::json!({
            "method": req.method,
            "url": req.url,
            "host": req.host,
            "headers": req.headers,
            "bodyBase64": req.body.map(|b| crate::ssr_host::base64(&b)),
        });
        let value = engine
            .call(
                self.bootstrap.clone(),
                "handle",
                vec![entry.into(), payload],
                None,
            )
            .await
            .map_err(|e| e.to_string())?;
        let status = value.get("status").and_then(|s| s.as_u64()).unwrap_or(500) as u16;
        let pairs = |key: &str| -> Vec<(String, String)> {
            value
                .get(key)
                .and_then(|h| h.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|p| {
                            let k = p.get(0)?.as_str()?.to_string();
                            let v = p.get(1)?.as_str()?.to_string();
                            Some((k, v))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let set_cookies = value
            .get("setCookies")
            .and_then(|c| c.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let body = match value.get("body").and_then(|b| b.as_str()) {
            Some(id) => self.body_stream(Arc::clone(&slot.engine), id.to_string()),
            None => Box::pin(futures_util::stream::empty()),
        };
        Ok(StartResponse {
            status,
            headers: pairs("headers"),
            set_cookies,
            body,
        })
    }

    /// The chunks of the body `id` names in `runner`, one pull each, until
    /// the stream ends or fails.
    fn body_stream(&self, runner: Arc<JsEngine>, id: String) -> StartBody {
        let body = InFlightBody {
            runner,
            bootstrap: self.bootstrap.clone(),
            id,
            finished: false,
        };
        Box::pin(futures_util::stream::unfold(body, |mut body| async move {
            if body.finished {
                return None;
            }
            match pull_body(&body.runner, &body.bootstrap, &body.id).await {
                Ok(Some(chunk)) => Some((Ok(chunk), body)),
                Ok(None) => {
                    body.ended();
                    None
                }
                Err(e) => {
                    body.finished = true;
                    Some((Err(e), body))
                }
            }
        }))
    }

    /// The watcher's reload: drop changed modules (and their importers) and
    /// force the entry fresh, so the next request re-imports the new graph.
    /// `changed` names the batch's files, dropped whether or not their bytes
    /// moved (a glob's importer re-expanding for a member created or deleted
    /// beside it); the entry's own bump covers a batch with none.
    pub async fn reload(&self, changed: &[PathBuf]) {
        self.host.forget_imports(changed).await;
        if changed.is_empty() {
            self.host.graph().invalidate();
        } else {
            self.host.graph().invalidate_for(changed);
        }
        self.host.graph().bump(&self.entry_id);
        self.maybe_respawn().await;
    }

    /// The boot revalidation: re-check the world; reports whether anything
    /// changed (the caller reloads the browser then).
    pub async fn revalidate(&self) -> bool {
        let dropped = self.host.graph().invalidate();
        if dropped > 0 {
            self.host.graph().bump(&self.entry_id);
        }
        self.maybe_respawn().await;
        dropped > 0
    }

    /// A watch batch's revalidation: drops every stale record, as
    /// [`revalidate`](Self::revalidate) does, but reports only whether a
    /// changed file of the batch was one the engine served (the caller
    /// reloads the browser then). A record that went stale behind the
    /// watcher's back is still re-imported.
    pub async fn revalidate_for(&self, changed: &[PathBuf]) -> bool {
        self.host.forget_imports(changed).await;
        let (dropped, hit) = self.host.graph().invalidate_for(changed);
        if dropped > 0 {
            self.host.graph().bump(&self.entry_id);
        }
        self.maybe_respawn().await;
        hit
    }

    /// Replaces the runner once enough stale module instances piled up. The
    /// write lock waits for the requests in the handler, never for a body
    /// streaming (those hold their runner, not the lock); a body still
    /// streaming from the old runner keeps it alive until the body ends.
    async fn maybe_respawn(&self) {
        if !self.host.graph().should_respawn() {
            return;
        }
        let mut engine = self.engine.write().await;
        if !self.host.graph().should_respawn() {
            return; // another reload already respawned
        }
        match spawn_engine(&self.root, &self.host) {
            Ok(fresh) => {
                *engine = EngineSlot::new(fresh);
                self.host.graph().reset_after_respawn();
                oj_server::log_warn!(
                    "start",
                    "engine respawned to reclaim stale module instances"
                );
                // The old isolate is gone (its thread joined on the drop
                // above) unless a body still streams from it: what it
                // freed goes back to the OS, off this task.
                tokio::task::spawn_blocking(oj_server::rolldown_runtime::release_freed_heap);
            }
            Err(e) => oj_server::log_error!("start", "engine respawn failed: {e}"),
        }
    }
}

/// The engine Start's codegen scripts (route-tree generation) and the build's
/// prerender run on: the app's packages load with plain byonm semantics, as
/// under node. Each script exports `run(env)`; the env values that used to be
/// spawn env travel as the argument.
pub struct ScriptEngine {
    engine: JsEngine,
    /// The env shadow ran on the isolate (once, before the first script).
    env_shadowed: tokio::sync::OnceCell<()>,
}

/// Shadows `process.env` with a private copy on the script isolate before any
/// script runs — the same isolation block plugin-host.mjs and the config
/// extractor install. The scripts' `run(env)` merges its values (route-tree
/// codegen gets NODE_ENV=development even under `oj build`) into
/// `process.env`, and Deno.env writes are PROCESS-REAL: unshadowed, that
/// NODE_ENV leaked into oj's own environment and could steer the vite-config
/// extraction that reads it afterwards (or races it, in dev).
const SCRIPT_ENV_SHADOW_JS: &str = r#"
Object.defineProperty(process, "env", {
  value: { ...process.env },
  configurable: true,
  writable: true,
});
"#;

impl ScriptEngine {
    pub fn new(root: &Path) -> anyhow::Result<ScriptEngine> {
        let mut config = EngineConfig::new(root);
        config.code_cache_dir = Some(oj_server::engine_code_cache_dir(root));
        Ok(ScriptEngine {
            engine: JsEngine::spawn(config, None, None).map_err(|e| anyhow::anyhow!("{e}"))?,
            env_shadowed: tokio::sync::OnceCell::new(),
        })
    }

    /// Runs `export async function run(env)` of `script` to completion.
    pub async fn run_async(
        &self,
        script: &Path,
        env: &[(String, String)],
        what: &str,
    ) -> anyhow::Result<()> {
        self.call(script, env)
            .await
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("{what} failed: {e}"))
    }

    async fn call(
        &self,
        script: &Path,
        env: &[(String, String)],
    ) -> Result<serde_json::Value, oj_js::EngineError> {
        self.env_shadowed
            .get_or_try_init(|| async {
                self.engine
                    .eval(
                        oj_js::EvalInput::Source(SCRIPT_ENV_SHADOW_JS.to_string()),
                        None,
                    )
                    .await
                    .map(|_| ())
            })
            .await?;
        let env_obj: serde_json::Map<String, serde_json::Value> = env
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect();
        self.engine
            .call(
                script.to_string_lossy().into_owned(),
                "run",
                vec![serde_json::Value::Object(env_obj)],
                None,
            )
            .await
    }
}

fn spawn_engine(root: &Path, host: &Arc<StartHost>) -> Result<JsEngine, oj_js::EngineError> {
    let mut config = EngineConfig::new(root);
    config.code_cache_dir = Some(oj_server::engine_code_cache_dir(root));
    config.registry = Some(host.bridge.engine_registry());
    let (link, requests) = ModuleHost::channel();
    serve_module_host(Arc::clone(host), requests);
    JsEngine::spawn(config, Some(link), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intent_queries_split_like_the_loader() {
        assert_eq!(
            split_intent("./logo.svg?react"),
            ("./logo.svg".into(), None, true)
        );
        assert_eq!(
            split_intent("../notes.txt?raw"),
            ("../notes.txt".into(), Some("raw"), false)
        );
        // An intent on an svg is the intent's, not the component's.
        assert_eq!(
            split_intent("./logo.svg?raw"),
            ("./logo.svg".into(), Some("raw"), false)
        );
        assert_eq!(
            split_intent("./hero.png?url"),
            ("./hero.png".into(), Some("url"), false)
        );
        assert_eq!(
            split_intent("./x.css?inline"),
            ("./x.css".into(), Some("inline"), false)
        );
        assert_eq!(split_intent("./x.tsx"), ("./x.tsx".into(), None, false));
        // ?react is only the svg component intent.
        assert_eq!(
            split_intent("./x.ts?react"),
            ("./x.ts?react".into(), None, false)
        );
    }

    // Vite's worker queries in any order (workerOrSharedWorkerRE + urlRE):
    // `&url` is the bare URL, `&inline` is ignored unbundled, and `?url` takes
    // `&no-inline` too. Before this, `?worker&url` loaded the worker as a plain
    // module and its importer failed with "does not provide an export named
    // 'default'".
    #[test]
    fn worker_queries_split_like_vite() {
        for (spec, tag) in [
            ("./w.ts?worker&url", "worker-url"),
            ("./w.ts?url&worker", "worker-url"),
            ("./w.ts?worker", "worker"),
            ("./w.ts?worker&inline", "worker"),
            ("./w.ts?sharedworker", "sharedworker"),
            ("./w.ts?sharedworker&url", "sharedworker-url"),
            // oj's rewrite of `new Worker(new URL(...), opts)` carries the type.
            ("./w.ts?worker&url&worker_type=module", "worker-url"),
            (
                "./w.ts?worker&url&worker_type=classic",
                "worker-url:classic",
            ),
            (
                "./w.ts?sharedworker&url&worker_type=ignore",
                "sharedworker-url:ignore",
            ),
            // A user `type=` is not the worker's type.
            ("./w.ts?worker&url&type=classic", "worker-url"),
        ] {
            assert_eq!(
                split_intent(spec),
                ("./w.ts".into(), Some(tag), false),
                "{spec}"
            );
        }
        assert_eq!(
            split_intent("./hero.png?no-inline"),
            ("./hero.png".into(), Some("no-inline"), false)
        );
        // Vite's combinable asset grammar: no-inline always wins, inline
        // beats url, and dev serves `worker&inline&url` as the URL export
        // (inline is a bundled-only concern).
        assert_eq!(
            split_intent("./hero.png?url&no-inline"),
            ("./hero.png".into(), Some("no-inline"), false)
        );
        assert_eq!(
            split_intent("./hero.png?no-inline=1"),
            ("./hero.png".into(), Some("no-inline"), false),
            "Vite's noInlineRE is word-bounded"
        );
        assert_eq!(
            split_intent("./hero.png?inline=1"),
            ("./hero.png".into(), Some("inline"), false)
        );
        assert_eq!(
            split_intent("./hero.png?inline&no-inline"),
            ("./hero.png".into(), Some("no-inline"), false)
        );
        assert_eq!(
            split_intent("./hero.png?url&inline"),
            ("./hero.png".into(), Some("inline"), false)
        );
        assert_eq!(
            split_intent("./w.ts?worker&inline&url"),
            ("./w.ts".into(), Some("worker-url"), false)
        );
        // A query oj does not own passes through untouched.
        assert_eq!(
            split_intent("./r.tsx?tsr-split=component"),
            ("./r.tsx?tsr-split=component".into(), None, false)
        );
    }

    #[test]
    fn only_javascript_dependency_files_stay_external() {
        for js in [
            "/n/node_modules/p/i.js",
            "/n/node_modules/p/i.mjs",
            "/n/node_modules/p/i.cjs",
            "/n/node_modules/p/bin",
        ] {
            assert!(can_externalize_file(js), "{js}");
        }
        for other in [
            "/n/node_modules/p/select.css",
            "/n/node_modules/p/x.module.scss",
            "/n/node_modules/p/data.json",
            "/n/node_modules/p/index.ts",
            "/n/node_modules/p/icon.tsx",
            "/n/node_modules/p/x.css?inline",
        ] {
            assert!(!can_externalize_file(other), "{other}");
        }
    }

    #[test]
    fn classification_tags_assets_styles_and_sources() {
        assert_eq!(
            classify_id(Path::new("/a"), "/a/b.css", None, false),
            "/a/b.css?ojasset=css"
        );
        assert_eq!(
            classify_id(Path::new("/a"), "/a/b.module.scss", None, false),
            "/a/b.module.scss?ojasset=css"
        );
        assert_eq!(
            classify_id(Path::new("/a"), "/a/hero.png", None, false),
            "/a/hero.png?ojasset=asset"
        );
        assert_eq!(
            classify_id(Path::new("/a"), "/a/n.txt", Some("raw"), false),
            "/a/n.txt?ojasset=raw"
        );
        // An intent on an svg is the intent's, not the component's.
        assert_eq!(
            classify_id(Path::new("/a"), "/a/l.svg", Some("raw"), false),
            "/a/l.svg?ojasset=raw"
        );
        assert_eq!(
            classify_id(Path::new("/a"), "/a/l.svg", Some("inline"), false),
            "/a/l.svg?ojasset=inline"
        );
        assert_eq!(
            classify_id(Path::new("/a"), "/a/l.svg", None, true),
            "/a/l.svg?react"
        );
        assert_eq!(
            classify_id(Path::new("/a"), "/a/l.svg", None, false),
            "/a/l.svg"
        );
        assert_eq!(
            classify_id(Path::new("/a"), "/a/x.tsx", None, false),
            "/a/x.tsx"
        );
        assert_eq!(
            classify_id(Path::new("/a"), "/a/m.wasm", None, false),
            "/a/m.wasm?ojasset=asset"
        );
        // An import's own query is a plugin's to answer (the fixture's
        // `hero.png?w=64`): no tag appended to it.
        assert_eq!(
            classify_id(Path::new("/a"), "/a/hero.png?w=64", None, false),
            "/a/hero.png?w=64"
        );
        assert_eq!(
            classify_id(Path::new("/a"), "/a/m.wasm?init", None, false),
            "/a/m.wasm?init"
        );
    }

    #[test]
    fn no_external_matches_names_globs_and_regexes() {
        let rules = oj_config::SsrExternals {
            no_external: vec!["left-pad".into(), "@acme/*".into()],
            no_external_regex: vec!["^weird-".into()],
            external: vec!["@acme/keep-out".into()],
            ..Default::default()
        };
        let m = NoExternal::new(rules);
        // The glob is compiled once, with the plain name left to a comparison.
        assert_eq!(m.globs.len(), 1);
        assert!(m.matches_path("/x/node_modules/left-pad/index.js"));
        assert!(m.matches_path("/x/node_modules/@acme/ui/dist/i.js"));
        assert!(m.matches_path("/x/node_modules/weird-lib/i.js"));
        assert!(!m.matches_path("/x/node_modules/@acme/keep-out/i.js"));
        assert!(!m.matches_path("/x/node_modules/react/index.js"));
        assert!(!m.matches_path("/x/src/app.tsx"));
        // A glob is anchored at both ends and its `*` spans slashes as the
        // regex did: `@acme/*` is no match for `@acme-x/ui`, and `left*` none
        // for `left-pad`'s neighbours' names alone.
        assert!(!m.matches_pkg("@acme-x/ui"));
        assert!(!m.matches_pkg("xleft-pad"));
        let m = NoExternal::new(oj_config::SsrExternals {
            no_external: vec!["left*".into(), "*.css".into()],
            ..Default::default()
        });
        assert!(m.matches_pkg("left-pad") && m.matches_pkg("left"));
        assert!(m.matches_pkg("x.css") && !m.matches_pkg("x.cssx"));
    }

    #[test]
    fn cjs_detection_matches_the_loader() {
        let dir = std::env::temp_dir().join(format!("oj-cjsdet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("esm")).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        std::fs::write(dir.join("esm/package.json"), r#"{"type":"module"}"#).unwrap();
        let cache = CjsCache::default();
        let cjs = dir.join("plain.js");
        std::fs::write(&cjs, "module.exports = { a: 1 };\n").unwrap();
        let esmish = dir.join("esmish.js");
        std::fs::write(&esmish, "export const a = 1;\n").unwrap();
        let typed = dir.join("esm/x.js");
        std::fs::write(&typed, "module.exports = 1;\n").unwrap();
        assert!(cache.is_cjs_file(&cjs.to_string_lossy()));
        assert!(!cache.is_cjs_file(&esmish.to_string_lossy()));
        assert!(
            !cache.is_cjs_file(&typed.to_string_lossy()),
            "type:module wins"
        );
        assert!(cache.is_cjs_file("/whatever/x.cjs"));
        assert!(!cache.is_cjs_file("/whatever/x.mjs"));
        // Memoized: a second ask answers from the caches.
        assert!(cache.is_cjs_file(&cjs.to_string_lossy()));
        assert!(!cache.is_cjs_file(&typed.to_string_lossy()));
    }

    // The ESM-syntax verdict is keyed on the file's mtime: an edited file
    // (a linked `file:` dependency rewritten mid-session) is re-read, while
    // an untouched file answers from the cache.
    #[test]
    fn cjs_verdict_cache_follows_the_file_mtime() {
        let dir = std::env::temp_dir().join(format!("oj-cjsmtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        let cache = CjsCache::default();
        let file = dir.join("mut.js");
        std::fs::write(&file, "module.exports = 1;\n").unwrap();
        assert!(cache.is_cjs_file(&file.to_string_lossy()));
        // Rewrite as ESM and push the mtime forward explicitly (same-second
        // writes can share an mtime on coarse filesystems).
        std::fs::write(&file, "export const a = 1;\n").unwrap();
        let f = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        assert!(
            !cache.is_cjs_file(&file.to_string_lossy()),
            "an mtime move re-reads the file"
        );
    }

    #[test]
    fn a_module_build_needs_a_bundler_when_it_calls_an_undeclared_require() {
        // turndown's `module` build, and a call at the top level.
        assert!(calls_undeclared_require(
            "function f() {\n  var d = require('domino');\n  return d;\n}\nexport default f();\n"
        ));
        assert!(calls_undeclared_require(
            "const x = require('./x.cjs');\nexport { x };\n"
        ));
        // A guarded call still needs one; Node's entry is Vite's pick anyway.
        assert!(calls_undeclared_require(
            "export const d = typeof require === 'function' ? require('d') : null;\n"
        ));
        // Its own require: createRequire, a parameter, a function.
        assert!(!calls_undeclared_require(
            "import { createRequire } from 'node:module';\nconst require = createRequire(import.meta.url);\nexport const x = require('./x.cjs');\n"
        ));
        assert!(!calls_undeclared_require(
            "export function load(require) { return require('x'); }\n"
        ));
        assert!(!calls_undeclared_require(
            "function require(id) { return id; }\nexport const x = require('x');\n"
        ));
        // A declaration in one scope leaves another's call undeclared: a
        // wrapper's `require` parameter beside a top-level call.
        assert!(calls_undeclared_require(
            "function wrap(exports, require) { return require('a'); }\nconst d = require('d');\nexport { d, wrap };\n"
        ));
        // esbuild's shim, through `require.apply`; a member call; a sequence.
        assert!(calls_undeclared_require(
            "var __require = (x => typeof require !== 'undefined' ? require : x)(function (x) {\n  if (typeof require !== 'undefined') return require.apply(this, arguments);\n  throw Error('Dynamic require of \"' + x + '\" is not supported');\n});\nvar d = __require('d');\nexport { d };\n"
        ));
        assert!(calls_undeclared_require(
            "export const p = require.resolve('x');\n"
        ));
        assert!(calls_undeclared_require(
            "export const x = (0, require)('x');\n"
        ));
        assert!(calls_undeclared_require(
            "export const x = require?.('x');\n"
        ));
        // No call: a mention, a member, a property, a string.
        assert!(!calls_undeclared_require("export const x = 1;\n"));
        assert!(!calls_undeclared_require(
            "export const required = true;\nexport function f() { return required; }\n"
        ));
        assert!(!calls_undeclared_require(
            "export const r = typeof require;\nexport const y = module.require('y');\nexport const s = 'require(x)';\nexport const o = { require: 1 };\n"
        ));
        // Unparseable code is left as it was.
        assert!(!calls_undeclared_require("export const = require('x'"));
    }

    #[test]
    fn a_bare_specifier_names_its_package() {
        assert_eq!(bare_package("turndown"), Some("turndown"));
        assert_eq!(bare_package("turndown/lib/x.js"), Some("turndown"));
        assert_eq!(bare_package("@scope/pkg"), Some("@scope/pkg"));
        assert_eq!(bare_package("@scope/pkg/sub"), Some("@scope/pkg"));
        for spec in [
            "./x",
            "../x",
            "/abs/x",
            "#lib/x",
            "node:fs",
            "fs",
            "virtual:x",
        ] {
            assert_eq!(bare_package(spec), None, "{spec}");
        }
    }

    #[test]
    fn only_an_es_module_is_scanned_for_require() {
        let dir = std::env::temp_dir().join(format!("oj-esmreq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        let cache = CjsCache::default();
        let esm = dir.join("index.es.js");
        std::fs::write(&esm, "var d = require('d');\nexport default d;\n").unwrap();
        let cjs = dir.join("index.cjs.js");
        std::fs::write(&cjs, "module.exports = require('d');\n").unwrap();
        let mjs = dir.join("index.mjs");
        std::fs::write(&mjs, "export const d = require('d');\n").unwrap();
        assert!(cache.esm_calls_require(&esm.to_string_lossy()));
        assert!(cache.esm_calls_require(&mjs.to_string_lossy()));
        assert!(
            !cache.esm_calls_require(&cjs.to_string_lossy()),
            "CommonJS has require"
        );
        assert!(!cache.esm_calls_require("/whatever/x.cjs"));
        // Keyed on the mtime: a reinstalled build is scanned again.
        std::fs::write(&esm, "export default 1;\n").unwrap();
        let f = std::fs::OpenOptions::new().append(true).open(&esm).unwrap();
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
            .unwrap();
        assert!(!cache.esm_calls_require(&esm.to_string_lossy()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The framework seam, from the consumer's side: start-server-core imports
    // these by bare specifier and expects the bundler to answer; one the host
    // does not map fails every document request. (The old node loader had the
    // same table; write_start_assets covers the targets existing.)
    #[test]
    fn the_start_host_maps_every_framework_virtual_module() {
        let root = Path::new("/app");
        let cache = Path::new("/app/.oj-cache/v1/start");
        let entries = crate::start_bundle::StartEntries {
            router: root.join("src/router.tsx"),
            start: None,
        };
        let aliases = framework_aliases(cache, &entries);
        for spec in [
            "tanstack-start-manifest:v",
            "tanstack-start-injected-head-scripts:v",
            "#tanstack-router-entry",
            "#tanstack-start-entry",
            "#tanstack-start-plugin-adapters",
            "#tanstack-start-server-fn-resolver",
            "@cloudflare/vite-plugin/server",
            "cloudflare:workers",
            "@tanstack/react-start/server-entry",
        ] {
            assert!(
                aliases.iter().any(|(find, _)| find == spec),
                "the start host has no alias for {spec}"
            );
        }
    }

    // Upstream resolves `#tanstack-start-entry` to the app's `src/start.*`
    // before its bundled default (planning.ts: `startFilePath ??
    // defaultEntryPaths.start`); the stub stands in only for the default.
    // Falling to the stub while a real src/start.ts exists silently drops the
    // app's createStart middleware: request middleware server-side, and
    // function middleware on every server-fn call (an app attaching auth
    // there gets Unauthorized from every authed server fn). The router entry
    // is the file Start resolved (its `srcDirectory` and `router.entry`),
    // not a fixed `src/router`.
    #[test]
    fn the_start_entry_alias_prefers_the_apps_src_start() {
        let root = std::env::temp_dir().join(format!("oj-startentry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("app/router.tsx"), "").unwrap();
        let cache = root.join(".oj-cache/v1/start");
        let config: oj_config::OjConfig = serde_json::from_value(serde_json::json!({
            "resolve": { "alias": { "#tanstack-router-entry": root.join("app/router.tsx").to_string_lossy() } }
        }))
        .unwrap();
        let target = |find: &str| -> PathBuf {
            let entries = crate::start_bundle::StartEntries::resolve(&config, &root);
            framework_aliases(&cache, &entries)
                .into_iter()
                .find(|(f, _)| f == find)
                .map(|(_, p)| p)
                .unwrap()
        };

        assert_eq!(
            target("#tanstack-start-entry"),
            cache.join("start-entry.ts"),
            "no src/start.* means the framework-default stub"
        );
        assert_eq!(
            target("#tanstack-router-entry"),
            root.join("app/router.tsx"),
            "the router entry Start aliased, under its srcDirectory"
        );

        std::fs::write(
            root.join("src/start.ts"),
            "export const startInstance = 1;\n",
        )
        .unwrap();
        assert_eq!(
            target("#tanstack-start-entry"),
            root.join("src/start.ts"),
            "an existing src/start.* wins"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // Upstream's ladder, not probe(): .js outranks .tsx, and a src/start/
    // directory index is not a start entry (upstream serves its default).
    #[test]
    fn start_file_follows_the_framework_ladder() {
        let root = std::env::temp_dir().join(format!("oj-startladder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/start")).unwrap();
        std::fs::write(root.join("src/start/index.ts"), "").unwrap();
        assert_eq!(start_file(&root), None, "a directory index is not an entry");

        std::fs::write(root.join("src/start.tsx"), "").unwrap();
        assert_eq!(start_file(&root), Some(root.join("src/start.tsx")));
        std::fs::write(root.join("src/start.js"), "").unwrap();
        assert_eq!(
            start_file(&root),
            Some(root.join("src/start.js")),
            ".js outranks .tsx"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // app_start_entry is the presence probe the dev watcher restarts on: it
    // answers which file the start entry resolves to right now, `None` for
    // the stub. A package.json `imports` target outranks the src/start
    // convention, matching resolve_inner and the client bundle's probe.
    #[test]
    fn app_start_entry_tracks_presence_and_imports() {
        let root = std::env::temp_dir().join(format!("oj-startpresence-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();

        assert_eq!(app_start_entry(&root), None, "no entry means the stub");

        std::fs::write(
            root.join("src/start.ts"),
            "export const startInstance = 1;\n",
        )
        .unwrap();
        assert_eq!(
            app_start_entry(&root),
            Some(root.join("src/start.ts")),
            "a created src/start.ts flips the answer"
        );

        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(
            root.join("app/entry.ts"),
            "export const startInstance = 2;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("package.json"),
            r##"{ "imports": { "#tanstack-start-entry": "./app/entry.ts" } }"##,
        )
        .unwrap();
        assert_eq!(
            app_start_entry(&root),
            Some(root.join("./app/entry.ts")),
            "a declared imports target outranks the convention"
        );

        std::fs::remove_file(root.join("package.json")).unwrap();
        std::fs::remove_file(root.join("src/start.ts")).unwrap();
        assert_eq!(
            app_start_entry(&root),
            None,
            "a delete flips back to the stub"
        );
    }

    // The ScriptEngine's process.env shadow: a script's env writes — the
    // run(env) merge and its own assignments (route-tree codegen's
    // NODE_ENV=development) — stay on the isolate's private copy and never
    // reach oj's real environment, exactly like the plugin host's and config
    // extractor's isolation (plugins::config_env_writes_do_not_leak...).
    #[tokio::test(flavor = "multi_thread")]
    async fn script_engine_env_writes_do_not_leak_into_the_oj_process() {
        let dir = std::env::temp_dir().join(format!("oj-scriptenv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("probe.mjs");
        std::fs::write(
            &script,
            r#"export async function run(env = null) {
  if (env) for (const [k, v] of Object.entries(env)) process.env[k] = v;
  // The shadow must still BEHAVE like the env: the merged value is visible.
  if (process.env.OJ_SCRIPT_MERGE_PROBE !== "merged") {
    throw new Error("merged env not visible on the shadow");
  }
  process.env.NODE_ENV = "development";
  process.env.OJ_SCRIPT_WRITE_PROBE = "leaked";
  if (process.env.OJ_SCRIPT_WRITE_PROBE !== "leaked") {
    throw new Error("own write not visible on the shadow");
  }
  return null;
}
"#,
        )
        .unwrap();
        let scripts = ScriptEngine::new(&dir).unwrap();
        let node_env_before = std::env::var("NODE_ENV").ok();
        scripts
            .run_async(
                &script,
                &[("OJ_SCRIPT_MERGE_PROBE".to_string(), "merged".to_string())],
                "env shadow probe",
            )
            .await
            .expect("the probe script runs");
        assert!(
            std::env::var("OJ_SCRIPT_MERGE_PROBE").is_err(),
            "the run(env) merge must stay on the isolate's shadow"
        );
        assert!(
            std::env::var("OJ_SCRIPT_WRITE_PROBE").is_err(),
            "a script's own env write must stay on the isolate's shadow"
        );
        assert_eq!(
            std::env::var("NODE_ENV").ok(),
            node_env_before,
            "the script's NODE_ENV write must not alter oj's real env"
        );
    }

    // The Start runner's bootstrap primes process.env (init's env, the TSS
    // defaults) on its own shadow too: a leak would ride a restart's exec into
    // the next boot as shell env, re-keying the client bundle cache and
    // outranking edited .env files.
    #[tokio::test(flavor = "multi_thread")]
    async fn start_runner_env_priming_does_not_leak_into_the_oj_process() {
        let dir = std::env::temp_dir().join(format!("oj-runnerenv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bootstrap = dir.join("start-bootstrap.mjs");
        std::fs::write(&bootstrap, START_BOOTSTRAP_JS).unwrap();
        let probe = dir.join("probe.mjs");
        std::fs::write(
            &probe,
            "export function read() { return process.env.OJ_RUNNER_ENV_PROBE ?? null; }\n",
        )
        .unwrap();
        let engine = JsEngine::spawn(EngineConfig::new(&dir), None, None).unwrap();
        let fn_base_before = std::env::var("TSS_SERVER_FN_BASE").ok();
        engine
            .call(
                bootstrap.to_string_lossy().into_owned(),
                "init",
                vec![serde_json::json!({ "OJ_RUNNER_ENV_PROBE": "primed" })],
                None,
            )
            .await
            .expect("the bootstrap init runs");
        let seen = engine
            .call(probe.to_string_lossy().into_owned(), "read", vec![], None)
            .await
            .unwrap();
        assert_eq!(
            seen,
            serde_json::json!("primed"),
            "the runner sees its primed env"
        );
        assert!(
            std::env::var("OJ_RUNNER_ENV_PROBE").is_err(),
            "init's priming must stay on the isolate's shadow"
        );
        assert_eq!(
            std::env::var("TSS_SERVER_FN_BASE").ok(),
            fn_base_before,
            "the TSS defaults must not alter oj's real env"
        );
    }

    #[test]
    fn pkg_names_parse_scoped_and_plain() {
        assert_eq!(
            pkg_name_of_path("/a/node_modules/react/index.js"),
            Some("react")
        );
        assert_eq!(
            pkg_name_of_path("/a/node_modules/@acme/ui/dist/x.js"),
            Some("@acme/ui")
        );
        assert_eq!(
            pkg_name_of_path("/a/node_modules/@acme/ui"),
            Some("@acme/ui")
        );
        assert_eq!(pkg_name_of_path("/a/node_modules/@acme"), None);
        assert_eq!(pkg_name_of_path("/a/src/x.ts"), None);
    }

    /// Start's defaults with the dev behavior given: `**/*.client.*` is
    /// denied to the server.
    fn import_protection(behavior: &str) -> (tempfile::TempDir, Arc<ImportProtection>) {
        let dir = tempfile::tempdir().unwrap();
        let options = serde_json::json!({
            "version": "1.171.50",
            "srcDirectory": "src",
            "enabled": true,
            "devBehavior": behavior,
            "mockAccess": "error",
            "onViolation": false,
            "include": [],
            "exclude": [],
            "ignoreImporters": [],
            "client": { "specifiers": null, "files": null, "excludeFiles": null },
            "server": { "specifiers": null, "files": null, "excludeFiles": null },
            "maxTraceDepth": null,
        });
        let ip = ImportProtection::native(dir.path(), Some(&options)).expect("native");
        (dir, ip)
    }

    #[test]
    fn a_violation_under_error_fails_every_import_the_plugins_analyze() {
        // Whether the import is analyzed is asked once, for the violation
        // alone. A relative import of a denied file is analyzed like a bare
        // one: Start's hook throws for it, and the render fails.
        let (dir, ip) = import_protection("error");
        let root = dir.path().to_string_lossy().into_owned();
        let a = format!("{root}/src/a.ts");
        let b = format!("{root}/src/b.client.ts");
        let message = ip
            .after_resolve(Side::Server, &a, "./b.client", Some(&b))
            .unwrap_err();
        let asked = std::cell::Cell::new(0);
        let analyzed = || {
            asked.set(asked.get() + 1);
            true
        };
        assert_eq!(
            verdict(&ip, Err(message.clone()), analyzed),
            Verdict::Fail(message.clone())
        );
        assert_eq!(asked.get(), 1);
        // An import Vite externalizes ahead of the plugins resolves as
        // usual: a denied file it names loads as its mock.
        assert_eq!(verdict(&ip, Err(message), || false), Verdict::Resolve);
    }

    #[test]
    fn a_mock_the_render_drops_is_warned_about_the_next_time() {
        let (dir, ip) = import_protection("mock");
        let root = dir.path().to_string_lossy().into_owned();
        let a = format!("{root}/src/a.ts");
        let b = format!("{root}/src/b.client.ts");
        let check = || match ip.after_resolve(Side::Server, &a, "./b.client", Some(&b)) {
            Ok(After::Mocked(mocked)) => mocked,
            other => panic!("{other:?}"),
        };
        let mocked = check();
        assert_eq!(mocked.warnings.len(), 1);
        // Dropped unprinted (the import is not one the plugins analyze):
        // the violation is not reported yet.
        assert_eq!(verdict(&ip, Ok(mocked), || false), Verdict::Resolve);
        let again = check();
        assert_eq!(again.warnings.len(), 1, "{:?}", again.warnings);
        // Printed: reported, so the next check is quiet.
        assert!(matches!(verdict(&ip, Ok(again), || true), Verdict::Mock(_)));
        assert!(check().warnings.is_empty());
    }
}
