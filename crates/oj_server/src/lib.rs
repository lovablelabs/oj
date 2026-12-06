// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use axum::{
    body::{Body, Bytes},
    extract::{ws::Message, FromRequestParts, Query, State, WebSocketUpgrade},
    http::{header, HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use oj_cache::{CachedModule, PersistentCache};

pub mod css_engine;
pub mod etag;
pub mod import_protection;
mod public_file;
pub use public_file::{public_content_type, public_file_response};
pub mod load_error;
pub mod optimize;
pub mod plugins;
mod prebundle;
mod preseed;
pub mod rolldown_runtime;
pub use preseed::PACKAGE_MANAGER_LOCKFILES;
pub mod sidecar;
pub mod svgr;
mod util;
use util::*;
mod plugin_routes;
use plugin_routes::*;
mod ui;
pub use ui::*;
mod client_js;
use client_js::*;
mod assets_serve;
mod css_urls;
use assets_serve::*;
mod rewrite;
pub mod store_remote;
pub mod store_server;
pub mod store_verify;
use rewrite::*;
mod deps;
use deps::*;
mod module_pipeline;
pub use module_pipeline::*;
mod memory_cache;
use memory_cache::*;
mod serve;
use serve::*;
mod crawl;
use crawl::*;
mod debug;
use debug::*;
mod diagnostics;
mod typecheck;
pub use typecheck::{check_via_server as typecheck_via_server, serve_worker as typecheck_worker};
pub mod otel;
use diagnostics::*;
mod css_serve;
pub use css_serve::*;
mod plugin_mw;
pub use plugin_mw::*;
mod content_index;
pub use content_index::{bytes_hash, file_content_hash, Baseline, ContentIndex};
mod hmr;
pub use hmr::*;
mod watch;
pub use watch::*;

const HMR_WS_PATH: &str = "/__ws";
const HMR_FLUSH_PATH: &str = "/__hmr_flush";
const HMR_GATE_PATH: &str = "/__hmr_gate";

/// The `/@` urls under which oj serves its own modules and endpoints (the
/// Start dev host's `/@oj-start/` included).
const DEV_SERVER_AT_PREFIXES: &[&str] = &[
    "/@id/",
    "/@oj/",
    "/@oj-deps/",
    deps::OPTIONAL_PEER_PREFIX,
    "/@oj-start/",
    "/@presolve/",
    "/@virtual/",
];
/// oj's own single-path `/@` urls, and Vite's `/@vite/client`, which oj
/// answers with its own client.
const DEV_SERVER_AT_PATHS: &[&str] = &[
    "/@vite/client",
    "/@vite/env",
    "/@react-refresh",
    "/@oj-empty",
    "/@ssr-resolve",
    "/@ssr-module",
];

/// The paths the dev server tries first: its `/__` endpoints and its `/@`
/// urls. Everything else, and a miss among these, is the app's.
pub fn is_dev_server_path(path: &str) -> bool {
    matches!(path, HMR_WS_PATH | HMR_FLUSH_PATH | HMR_GATE_PATH)
        || DEV_SERVER_AT_PATHS.contains(&path)
        || DEV_SERVER_AT_PREFIXES.iter().any(|p| path.starts_with(p))
        || fs_url_path(path).is_some()
}

/// [`is_dev_server_path`], less a page navigation to one of Vite's urls, which
/// Vite's transform middleware never answers; oj's own endpoints answer all.
pub fn is_dev_server_request(path: &str, headers: &HeaderMap) -> bool {
    is_dev_server_path(path) && !(is_vite_url(path) && is_document_fetch(headers))
}

/// The urls only Vite's transform middleware serves (`isInternalRequest`,
/// plugin-react's `/@react-refresh`).
fn is_vite_url(path: &str) -> bool {
    matches!(path, "/@vite/client" | "/@vite/env" | "/@react-refresh") || path.starts_with("/@id/")
}

/// A request for a page: a navigation or one that asks for html. Only such a
/// request a `/@` url misses goes on to a framework's render.
pub fn is_page_request(headers: &HeaderMap) -> bool {
    is_document_fetch(headers)
        || headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|a| a.contains("text/html"))
}

/// Vite's `documentFetchDests`: a request the browser makes for a page.
pub fn is_document_fetch(headers: &HeaderMap) -> bool {
    headers
        .get("sec-fetch-dest")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|d| matches!(d, "document" | "iframe" | "frame" | "fencedframe"))
}

/// The absolute path an `/@fs` url names: `/@fs/abs`, or `/@fsC:/abs` for a
/// Windows drive.
pub(crate) fn fs_url_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/@fs")?;
    let drive = rest.as_bytes();
    (rest.starts_with('/')
        || (drive.len() >= 2 && drive[0].is_ascii_alphabetic() && drive[1] == b':'))
        .then_some(rest)
}
mod dev_html;
mod html;
mod runtime_env;
pub use runtime_env::RuntimeEnvConfig;
pub mod tls;
pub use html::*;
mod ssr;
mod style_file;
pub mod stylex;
pub use assets_serve::{asset_data_url, has_word_param, inline_url_under, svg_to_data_url};
pub use ssr::*;
pub use style_file::{
    compile_style_file, needs_css_compile, needs_preprocess_engine, read_style_source,
    start_dev_file_url, start_dev_inline_style, start_dev_url_base, style_slot, StyleInputs,
    StyleModule, StyleSlots,
};
mod middleware;
pub use middleware::{RouteHook, RouteHookSlot};
mod preview;
mod proxy;
use css_engine::CssEngine;
use middleware::*;
use oj_graph::ModuleGraph;

/// See `ServerState::watch_edges`.
#[derive(Default)]
pub(crate) struct WatchEdges(HashMap<PathBuf, std::collections::HashSet<PathBuf>>);

impl WatchEdges {
    pub(crate) fn contains(&self, importer: &Path, node: &Path) -> bool {
        self.0
            .get(importer)
            .is_some_and(|nodes| nodes.contains(node))
    }

    /// `importer`'s watch-only imports, replacing the ones it had.
    pub(crate) fn set(&mut self, importer: &Path, nodes: Vec<PathBuf>) {
        if nodes.is_empty() {
            self.0.remove(importer);
        } else {
            self.0
                .insert(importer.to_path_buf(), nodes.into_iter().collect());
        }
    }
}
use oj_resolver::OjResolver;
use plugins::PluginHost;
pub use preview::*;
pub use proxy::*;
use sidecar::is_tailwind_css;
use tokio::sync::broadcast;

// The overlay is its own asset so the Start live-reload client serves the
// same element; the SPA client carries (and exports) it inline. Both clients
// carry the socket watchdog ahead of their own code.
const CLIENT_JS: &str = concat!(
    include_str!("assets/error-overlay.js"),
    include_str!("assets/socket-watchdog.js"),
    include_str!("assets/client.js")
);
pub const OJ_ROUTES_JS: &str = include_str!("assets/oj-routes.js");
const SERVER_FN_JS: &str = include_str!("assets/server-fn.js");
const LINGUI_MACRO_SHIM_JS: &str = include_str!("assets/lingui-macro-shim.mjs");
const REFRESH_RUNTIME_JS: &str = include_str!("assets/refresh-runtime.js");
const REFRESH_PREAMBLE_JS: &str = include_str!("assets/refresh-preamble.js");
// Vite's DEFAULT_EXTENSIONS probe order (js before ts) so the extensionless
// quick path agrees with the resolver; .cts/.svelte are compilable, not probed.
const COMPILABLE: &[&str] = &["mjs", "js", "mts", "ts", "jsx", "tsx", "cts", "svelte"];

const START_ASSETS: &[(&str, &str)] = &[
    (
        "injected-head-scripts.ts",
        include_str!("assets/start/injected-head-scripts.ts"),
    ),
    (
        "resolve-pkg.mjs",
        include_str!("assets/start/resolve-pkg.mjs"),
    ),
    (
        "vite-globs.mjs",
        include_str!("assets/start/vite-globs.mjs"),
    ),
    ("glob-libs.mjs", include_str!("assets/start/glob-libs.mjs")),
    ("cf-server.mjs", include_str!("assets/start/cf-server.mjs")),
    (
        "cf-workers.mjs",
        include_str!("assets/start/cf-workers.mjs"),
    ),
    ("generate.mjs", include_str!("assets/start/generate.mjs")),
    ("fn-stubs.mjs", include_str!("assets/start/fn-stubs.mjs")),
    ("prerender.mjs", include_str!("assets/start/prerender.mjs")),
    ("error-overlay.js", include_str!("assets/error-overlay.js")),
    (
        "live-reload.js",
        concat!(
            include_str!("assets/socket-watchdog.js"),
            include_str!("assets/start/live-reload.js")
        ),
    ),
    (
        "hmr-runtime.js",
        include_str!("assets/start/hmr-runtime.js"),
    ),
    ("react-refresh-runtime.js", REFRESH_RUNTIME_JS),
    (
        "server-entry.tsx",
        include_str!("assets/start/server-entry.tsx"),
    ),
    (
        "client-entry.tsx",
        include_str!("assets/start/client-entry.tsx"),
    ),
    (
        "start-entry.ts",
        include_str!("assets/start/start-entry.ts"),
    ),
    (
        "empty-plugin-adapters.ts",
        include_str!("assets/start/empty-plugin-adapters.ts"),
    ),
    ("manifest.ts", include_str!("assets/start/manifest.ts")),
    (
        "manifest-dev.ts",
        include_str!("assets/start/manifest-dev.ts"),
    ),
];

/// Persistent V8 code-cache dir for embedded engines, keyed by the V8 ABI and
/// NOT the oj version: per-entry source hashes already invalidate changed scripts.
pub fn engine_code_cache_dir(root: &Path) -> PathBuf {
    engine_code_cache_dir_in(root, oj_cache::store::store_root().as_deref())
}

/// [`engine_code_cache_dir`] with the shared store given. Bytecode is
/// path-free (keys are root-relative, entries carry their source hash), so
/// with a store every worktree and app on this machine warms one directory.
fn engine_code_cache_dir_in(root: &Path, store: Option<&Path>) -> PathBuf {
    let leaf = PathBuf::from("code-cache").join(oj_js::engine_abi_key());
    match store {
        Some(store) => store.join(leaf),
        None => oj_cache::cache_root(root).join(leaf),
    }
}

pub fn prepare_cache_root(root: &Path) {
    let dir = oj_cache::cache_base(root);
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let gitignore = dir.join(".gitignore");
    if !gitignore.exists() {
        let _ = std::fs::write(gitignore, "*\n");
    }
    oj_cache::heal_legacy_layout(root);
    let _ = std::fs::create_dir_all(oj_cache::cache_root(root));
    // Vite-style boot hygiene (cleanupDepsCacheStaleDirs), off the boot
    // path: drop dead V8 generations, sweep torn-write tmp leftovers past
    // the 24h age threshold, and keep the entries under the size budget.
    let current = engine_code_cache_dir(root);
    let budget = match oj_env::get().knobs.code_cache_max_bytes {
        Some(0) => None,
        Some(bytes) => Some(bytes),
        // One directory for every app and worktree under the store: a
        // budget sized for an app alone would have each boot evict the rest.
        None => Some(oj_js::code_cache::default_max_bytes(
            oj_cache::store::store_root().is_some(),
        )),
    };
    std::thread::spawn(move || {
        let cache = oj_js::code_cache::FsCodeCache::new(current);
        cache.sweep_stale_generations();
        cache.sweep_stale_tmp(oj_js::code_cache::STALE_TMP_MAX_AGE);
        if let Some(bytes) = budget {
            cache.prune_entries(bytes);
        }
    });
}

pub fn write_start_assets(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for (name, content) in START_ASSETS {
        std::fs::write(dir.join(name), content)?;
    }
    Ok(())
}

/// A TanStack Start app: `@tanstack/react-start` in its package.json, and
/// Start's default routes directory or a Vite config that calls
/// `tanstackStart()` (whose `router.routesDirectory` may move the routes).
pub fn is_tanstack_start_app(root: &Path) -> bool {
    let depends = std::fs::read_to_string(root.join("package.json"))
        .is_ok_and(|s| s.contains("@tanstack/react-start"));
    depends
        && (root.join("src/routes").is_dir()
            || plugins::vite_config_file(root, None)
                .and_then(|f| std::fs::read_to_string(f).ok())
                .is_some_and(|s| s.contains("tanstackStart(")))
}

type Defines = Vec<(String, String)>;

pub struct DevServer {
    pub root: PathBuf,
    pub port: Option<u16>,
    pub host: Option<String>,
    pub config: Option<PathBuf>,
    /// Skip the eager graph crawl; compile modules on demand (Vite's default).
    pub lazy: bool,
    /// `--typecheck`: keep a TypeScript checker warm for `/@oj/typecheck`.
    pub typecheck: bool,
    /// Vite's `--mode` for `serve` (default `development`): selects `.env.<mode>`,
    /// `import.meta.env.MODE`, and the mode plugin `config` hooks see.
    pub mode: Option<String>,
    /// `oj dev --store`: the oj store is on. Compiled modules persist to
    /// disk, relocatable ones in the shared per-user store, so a restart, a
    /// second worktree or a fresh sandbox serves them without compiling.
    pub store: bool,
    /// `oj store verify`: every persistent hit is recompiled and compared
    /// with the entry it would have served. Nothing to do with the store
    /// off. See [`store_verify`].
    pub verify: bool,
    /// `import.meta.env` keys served at request time ([`runtime_env`]).
    pub runtime_env: Option<RuntimeEnvConfig>,
    /// The runtime the dep optimizer's rolldown runs on (see
    /// [`rolldown_runtime`]).
    pub rolldown: tokio::runtime::Handle,
}

struct ServerState {
    root: PathBuf,
    /// The remote substituter (OJ_STORE_REMOTE), when configured: local
    /// shared store first, then this, Metro's chain.
    remote_store: Option<std::sync::Arc<store_remote::RemoteStore>>,
    /// The (canonical) workspace root: `/@fs/@mono/<rel>` URLs resolve
    /// against it, and module-cache keys relativize /@fs URLs through it.
    workspace_root_dir: PathBuf,
    /// The oj store is on (`oj dev --store`): compiled modules persist.
    persistent_cache: bool,
    /// Every persistent hit is recompiled and compared ([`DevServer::verify`]).
    verify_hits: bool,
    /// What verification found this session.
    verification: Mutex<store_verify::Verification>,
    /// The `--config` file the server was started with, if any.
    config_file: Option<PathBuf>,
    cache: PersistentCache,
    /// Entries on their way to disk: `(disk key, served url, module)`.
    cache_writes: tokio::sync::mpsc::Sender<(String, String, Arc<CachedModule>)>,
    /// Entries sent to the writer and not yet on disk ([`BuiltApp::flush_store`]).
    pending_writes: Arc<std::sync::atomic::AtomicUsize>,
    /// A plugin collects state from every app module's transform and serves
    /// it from a virtual (UnoCSS's `uno.css`): an app module served from the
    /// persistent cache would be state it never saw, so app modules compile
    /// each session and only dependencies serve from the store.
    collector_plugins: bool,
    plugins_use_module_parsed: bool,
    /// The keys whose `moduleParsed` the plugins saw this session: a compile
    /// fires it on the host, a disk hit replays it once.
    parsed_fired: Mutex<std::collections::HashSet<oj_cache::ModuleKey>>,
    /// Files served from the store this session whose hosted transform never
    /// ran here. A plugin may keep what one id's transform taught it for
    /// another id of the same file (the router code-splitter learns a route
    /// file's shared bindings from the plain id and emits them under
    /// `?tsr-shared`): the first query variant compiled fresh replays the
    /// plain file's transform, so the plugin has seen what a session that
    /// compiled everything would have shown it.
    restored_bases: Mutex<std::collections::HashSet<String>>,
    /// Vite's `publicDir`; None when the config disables it (`publicDir: false`).
    public_dir: Option<PathBuf>,
    /// The URL prefix Vite would serve this app's optimized deps under
    /// (`/node_modules/.vite/deps/` for the default `cacheDir`), which oj
    /// answers with re-exports of its own pre-bundles. See `vite_dep_id`.
    vite_deps_prefix: String,
    reload_tx: broadcast::Sender<String>,
    graph: Mutex<ModuleGraph>,
    resolver: Arc<OjResolver>,
    /// `resolver` with the `require` condition in place of `import`, for the
    /// `require()` specifiers of a directly-served CommonJS dep (Vite's getConditions).
    require_resolver: Arc<OjResolver>,
    ssr_resolver: Arc<OjResolver>,
    /// How Vite's module runner resolves a bare import it externalizes.
    ssr_external_resolver: Arc<OjResolver>,
    /// The ssr environment's aliases: Vite never externalizes an aliased import.
    ssr_aliases: Vec<(String, String)>,
    memory: Mutex<MemoryCache>,
    mtime_keys: Mutex<HashMap<String, (std::time::SystemTime, u64, oj_cache::ModuleKey)>>,
    /// Files' content hashes and the baselines consumers compare them to.
    content: Arc<ContentIndex>,
    /// The Vite-protocol socket's keepalive interval in ms (0: none), from
    /// `OJ_HMR_PING_MS`; [`BuiltApp::set_hmr_ping`] changes it for sockets
    /// that connect after.
    hmr_ping_ms: Arc<std::sync::atomic::AtomicU64>,
    compile_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    crawl_done: tokio::sync::watch::Receiver<bool>,
    fs_allow: Arc<Mutex<std::collections::HashSet<PathBuf>>>,
    /// What each module the ssr pipeline served imports, as its own code
    /// says: only those resolutions are safe module paths. By file, then by
    /// module id: a route file is its own module and the ones its queries
    /// make (`?tsr-split=component`), each with its own imports.
    ssr_imports: Mutex<crate::ssr::ModuleImports>,
    /// `server.fs.strict` (default true). When false the allow list is not
    /// consulted for `/@fs/` paths; the deny list always is, as in Vite.
    fs_strict: bool,
    fs_deny: Vec<(glob::Pattern, bool)>,
    dir_cache: Arc<Mutex<DirCache>>,
    tailwind: tokio::sync::OnceCell<std::sync::Arc<CssEngine>>,
    preprocess: tokio::sync::OnceCell<std::sync::Arc<CssEngine>>,
    svelte: tokio::sync::OnceCell<std::sync::Arc<CssEngine>>,
    tailwind_urls: Mutex<std::collections::HashSet<String>>,
    /// A stylesheet's "post" plugin output by the id they saw, with a hash of
    /// what they were given: they run once per change, as Vite's module
    /// transform, not per request. Shared bytes: a response is a reference
    /// to the entry, not a copy of it.
    css_post: Mutex<HashMap<String, (u64, Bytes)>>,
    /// The files each sheet's "post" plugins watched, by the sheet's graph
    /// url: its imports like its compile's watch files, kept here because a
    /// cached post output runs no plugin to name them again.
    post_watch: Mutex<HashMap<String, Vec<String>>>,
    /// Imports that exist only because the importer's plugins watched the
    /// file, by importer: edges for HMR, which no page preloads and the
    /// crawl does not count as modules. Not a sheet's (its imports are
    /// edges for HMR as a whole, and Tailwind's sheet watches every source).
    watch_edges: Mutex<WatchEdges>,
    tailwind_sheets: css_serve::TailwindSheets,
    has_postcss: bool,
    scss_additional_data: Option<String>,
    sass_additional_data: Option<String>,
    css_config: Option<oj_config::CssConfig>,
    /// `ssr.external` / `ssr.noExternal` for the dev ssr environment. The
    /// webworker target is dropped: it bundles everything only in a build.
    ssr_externals: oj_config::SsrExternals,
    /// The top-level `resolve.alias` finds (Vite's `config.resolve.alias`).
    alias_finds: Vec<String>,
    /// The same with their replacements, for a specifier Node is handed.
    aliases: Vec<(String, String)>,
    /// The ssr environment's resolved `resolve.builtins`; None for Vite's
    /// default (nodeLikeBuiltins, see [`ssr::is_ssr_builtin`]).
    ssr_builtins: Option<Vec<ssr::Builtin>>,
    /// Dev asset URLs: `server.origin` and base prefix, svg inline limit.
    asset_urls: assets_serve::DevAssetUrls,
    /// Vite's `/@vite/env` module (see [`assets_serve::vite_env_module`]).
    vite_env_js: String,
    /// `html.cspNonce`: stamped on every served page's script/style/link tags.
    csp_nonce: Option<String>,
    /// `resolve.alias`, root and public dir as seen by `@import`/`@use`/`url()`
    /// specifiers inside stylesheets (Vite's CSS resolvers).
    css_resolve: oj_css::CssResolveConfig,
    /// The client `resolve.alias`, which an aliased `import.meta.glob` pattern
    /// resolves through.
    glob_alias: Arc<[(String, String)]>,
    preload_snapshot: Vec<String>,
    proxy: Vec<(String, oj_config::ProxyEntry)>,
    /// Per `proxy` entry: the compiled pattern of a `^` (regex) context, `None`
    /// for a plain prefix. Built once so request matching does not recompile.
    proxy_regex: Vec<Option<regex::Regex>>,
    http: reqwest::Client,
    /// For `server.proxy` entries with `secure: false`: accepts any certificate.
    /// Built on first use, so projects that never opt in pay nothing.
    http_insecure: std::sync::OnceLock<reqwest::Client>,
    /// rustls client configs for proxied `wss://` targets, built once per server:
    /// index 0 verifies, index 1 is `secure: false`.
    proxy_tls: [std::sync::OnceLock<Result<std::sync::Arc<rustls::ClientConfig>, String>>; 2],
    virtual_modules: std::collections::BTreeMap<String, String>,
    /// The keys of `virtual_modules`, shared with per-request rewrite closures
    /// (the map is fixed at boot; cloning the keyset per compile was waste).
    virtual_ids: Arc<std::collections::BTreeSet<String>>,
    /// Memo of is_cjs_dep_file's per-file verdict (a read + syntax probe):
    /// dep files do not change within a session, like `dir_cache`.
    cjs_dep_memo: Mutex<HashMap<PathBuf, bool>>,
    /// See [`plugin_routes::importer_format`].
    importer_formats: plugin_routes::ImporterFormats,
    /// See `canonicalize_memo`.
    canon_memo: Mutex<std::collections::HashMap<String, PathBuf>>,
    jsx_overrides: std::collections::BTreeMap<String, String>,
    jsx: oj_compiler::JsxConfig,
    /// The config's `@stylexjs/unplugin`, run natively (see [`stylex`]).
    stylex: Option<Arc<oj_stylex::plugin::StylexPlugin>>,
    /// The last processed dev stylesheet and what it was built from.
    stylex_css: Mutex<Option<(stylex::SheetStamp, String)>>,
    /// The `import.meta.env` / `define` replacements every dev compile applies.
    import_meta_env: Arc<oj_compiler::ImportMetaEnv>,
    /// The keys `import_meta_env` redirects to `/@oj/env.js`, with their
    /// values in force; `None` bakes every key as Vite does.
    runtime_env: Option<Arc<runtime_env::RuntimeEnv>>,
    host_policy: HostPolicy,
    hmr_gate: Option<Arc<HmrGate>>,
    /// Fires when the HMR gate flushes, so the Start server releases the page
    /// reload it held (the plain path's held changes go through `decide` instead).
    gate_flush_tx: broadcast::Sender<()>,
    /// Process start, epoch milliseconds: the gate status `startedAt` the editor
    /// compares across dev server restarts.
    started_at_ms: u64,
    hmr_enabled: bool,
    /// The files whose change restarts the server ([`restart_files`]).
    restart_files: Vec<PathBuf>,
    restarter: Arc<watch::Restarter>,
    /// The engines the debug GC endpoint fans over (plugin hosts, CSS, SSR,
    /// Start, addon keeper); every long-lived spawn joins it.
    engine_registry: oj_js::EngineRegistry,
    plugins: Option<std::sync::Arc<PluginHost>>,
    plugin_serve: Arc<PluginServe>,
    /// The ssr environment's container on `plugins`, opened at boot as Vite's
    /// createServer creates every environment before it listens.
    plugins_ssr: Option<std::sync::Arc<PluginHost>>,
    /// The files the ssr pipeline compiled: the ssr environment's module
    /// graph, which its hotUpdate reads.
    ssr_modules: Mutex<std::collections::HashSet<PathBuf>>,
    /// Into the watcher thread's inbox (`WatchMsg`): directories of files
    /// served from outside the root (`ensure_watched_file`).
    watch_tx: std::sync::mpsc::Sender<WatchMsg>,
    watch_feed: WatchFeed,
    /// `--typecheck`: the warm checker `/@oj/typecheck` asks.
    typecheck: Option<Arc<typecheck::Typecheck>>,
    plugins_have_transform: bool,
    plugins_have_load: bool,
    /// Some active plugin has `resolveId`: an import oj cannot resolve may
    /// still be one a plugin serves (`/@id/`), else it fails like Vite's.
    plugins_have_resolve_id: bool,
    /// A bare import goes to the `pre` plugins' resolveId before oj's resolver
    /// when one of these matches it; `None` offers every one.
    pre_resolve_id_res: Option<Vec<plugins::HookFilter>>,
    /// [`Self::pre_resolve_id_res`] for the ssr environment.
    ssr_pre_resolve_id_res: Option<Vec<plugins::HookFilter>>,
    /// The files oj's resolver gave a plugin's `this.resolve`, by bare
    /// specifier.
    resolver_answers: Mutex<HashMap<String, std::collections::HashSet<String>>>,
    // A dep is transformed only when its source matches one of these (the plugins'
    // own transform `filter.code` patterns); app source always goes through.
    dep_transform_res: Vec<plugins::HookFilter>,
    // A dep goes through plugin `load` only when its path matches one of these
    // (the plugins' own object-form load `filter.id` patterns).
    dep_load_res: Vec<plugins::HookFilter>,
    // A relative or absolute import is offered to plugin `resolveId` before oj's
    // resolver when it matches one of these (object-form resolveId `filter.id`).
    resolve_id_res: Vec<plugins::HookFilter>,
    /// A plugin hooks `transformIndexHtml`: dev pages run the host's transform,
    /// its hooks interleaved with Vite's; otherwise oj's native one (dev_html).
    plugins_have_transform_index_html: bool,
    /// The inline modules the native dev HTML transform lifted out of pages.
    html_proxy: dev_html::HtmlProxyCache,
    /// `envPrefix`, for the HTML env hook's undefined-variable warning.
    env_prefixes: Vec<String>,
    html_env: std::collections::BTreeMap<String, String>,
    rt: tokio::runtime::Handle,
    base: Option<String>,
    optimized: Arc<optimize::OptimizedDeps>,
    /// The `optimizeDeps` knobs for directly-served deps (exclude routes a
    /// dep through plugin hooks; needsInterop forces the interop rewrite) —
    /// threaded, not process-global.
    optimize_view: Arc<optimize::OptimizeView>,
    /// A frame broadcast while no client was connected (an error, or the
    /// reload after a dep re-optimization) is kept and delivered to the next
    /// client (Vite's ws `bufferedError`, generalized).
    buffered_frame: Mutex<Option<String>>,
    /// Modules whose last transform failed on an unresolvable relative import
    /// (Vite's `_hasResolveFailedErrorModules`): a file appearing on disk re-processes them.
    resolve_failed: Mutex<std::collections::HashSet<String>>,
    /// `assets/client.js` with the `server.hmr` options and the socket token
    /// filled in (Vite's clientInjections), rendered once at startup.
    client_js: Bytes,
    /// Validator for `/@oj/client.js` (fixed per process).
    client_js_etag: String,
    oj_paths: OjPublicPaths,
    /// Per module url, the `import.meta.glob` patterns it expands (absolute): a file
    /// created or deleted under one recompiles + hot-updates the module (Vite parity).
    glob_importers: Mutex<HashMap<String, Vec<oj_compiler::glob::GlobMatcher>>>,
    /// Vite's `appType` (`spa` | `mpa` | `custom`): whether an unmatched
    /// navigation falls back to `index.html`, and whether html is served at all.
    app_type: String,
    /// Vite's `server.watch.ignored` as compiled globs (each pattern as written and
    /// rooted at the project); a matching change is dropped before HMR or restart handling.
    watch_ignored: Vec<glob::Pattern>,
    /// Per-process secret a browser page must present as `?token=` to open the HMR
    /// socket (Vite's `webSocketToken`); non-browser clients (no `Origin`) connect freely.
    ws_token: String,
    ws_token_check: bool,
}

impl ServerState {
    /// Whether a plugin may make a plain `.svg` import a component (svgr),
    /// so the import stays a module request rather than a `?url` asset. A
    /// `load` hook counts as much as a `transform`: Vite offers every
    /// plugin's load before `vite:asset`'s (plugins/asset.ts `load`, which
    /// answers the URL module), and vite-plugin-svgr is a `pre` plugin whose
    /// `load` reads the file itself, so with `include: "**/*.svg"` it claims
    /// the plain id and the asset plugin never sees it. Whether the file was
    /// claimed is decided after the hooks ran, on their output.
    ///
    /// A load hook is asked the way Vite's container asks it: by its filter
    /// (`getCachedFilterForPlugin`), so a plugin whose `load` filter cannot
    /// match the svg's id (a virtual-module plugin) leaves it the URL asset,
    /// with no round trip to the host; and only if Vite runs the hook before
    /// `vite:asset` (a hook with `order: "pre"`, else an `enforce: "pre"`
    /// plugin), since a later plugin's `load` never sees a plain svg there.
    /// A function-form `load` on a `pre` plugin (lovable-tagger's) is offered
    /// every id, as under Vite.
    pub(crate) fn svg_may_be_componentized(&self, file: &Path) -> bool {
        if self.plugins_have_transform {
            return true;
        }
        self.plugins_have_load
            && self
                .plugins
                .as_ref()
                .is_some_and(|host| host.hook_wants_load_before_asset(&file.to_string_lossy()))
    }

    /// [`Self::svg_may_be_componentized`] for a served url (the importer's
    /// rewrite and the page's preloads see urls, not files).
    pub(crate) fn svg_url_may_be_componentized(&self, url: &str) -> bool {
        self.svg_may_be_componentized(&rewrite::file_of_url(&self.root, url))
    }
}

/// Live plugin-host serve state (configureServer middleware port + whether runner-backed
/// DevEnvironments serve the documents), read per request: a host whose init outlives the
/// boot deadlines fills it late via [`spawn_late_plugin_serve`].
#[derive(Default)]
pub struct PluginServe {
    /// One packed snapshot so every reader gets (port, runner_environments) from the same
    /// write: low 16 bits = middleware loopback port (0 = none), bit 16 = runner envs.
    state: std::sync::atomic::AtomicU32,
    /// The activation handler: runs synchronously inside `set` BEFORE a late activation
    /// becomes visible, so no request can observe the flipped mode while the catch-up is unarmed.
    on_activate: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Whether a LATE activation happened. Set before the handler runs, so a late
    /// registrar can still catch an activation that beat it (see `set_on_activate`).
    late_activated: std::sync::atomic::AtomicBool,
}

const RUNNER_ENVS_BIT: u32 = 1 << 16;

impl std::fmt::Debug for PluginServe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginServe")
            .field("mw_port", &self.mw_port())
            .field("runner_environments", &self.runner_environments())
            .finish()
    }
}

impl PluginServe {
    fn pack(info: &plugins::ServeInfo) -> u32 {
        let port = info.middleware_port.map(u32::from).unwrap_or(0);
        if port != 0 && info.runner_environments {
            port | RUNNER_ENVS_BIT
        } else {
            port
        }
    }
    fn from_info(info: &plugins::ServeInfo) -> Self {
        // The boot fill is not an activation (no reader existed before this
        // value), so it must not count as `late_activated`.
        let s = Self::default();
        s.state
            .store(Self::pack(info), std::sync::atomic::Ordering::SeqCst);
        s
    }
    fn set(&self, info: &plugins::ServeInfo) {
        let packed = Self::pack(info);
        // A late activation runs the handler first: a reader seeing the new mode finds
        // the catch-up armed. The flag precedes the handler for late registrars.
        if packed & 0xFFFF != 0 && self.mw_port().is_none() {
            self.late_activated
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(hook) = self
                .on_activate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                hook();
            }
        }
        self.state
            .store(packed, std::sync::atomic::Ordering::SeqCst);
    }
    /// Register the activation handler (see `on_activate`). At most one; a registration
    /// after activation is never called, so late callers must check `activated_late` after.
    pub fn set_on_activate(&self, hook: Box<dyn Fn() + Send + Sync>) {
        *self
            .on_activate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }
    /// Whether a late (post-boot) activation already happened: the check for
    /// a caller whose `set_on_activate` may have lost the race with it.
    pub fn activated_late(&self) -> bool {
        self.late_activated
            .load(std::sync::atomic::Ordering::SeqCst)
    }
    /// The configureServer middleware's loopback port, when it is up.
    pub fn mw_port(&self) -> Option<u16> {
        match self.state.load(std::sync::atomic::Ordering::SeqCst) & 0xFFFF {
            0 => None,
            p => u16::try_from(p).ok(),
        }
    }
    /// Runner-backed Vite DevEnvironments serve the documents (the Environment-API
    /// path): the Start path may keep its SSR runner cold.
    pub fn runner_environments(&self) -> bool {
        self.state.load(std::sync::atomic::Ordering::SeqCst) & RUNNER_ENVS_BIT != 0
    }
}

/// Flips [`PluginServe`] on the host's late `{ ojServeInfo }` push: `set` runs the
/// activation handler, then one catch-up resync full-reloads runner-backed environments
/// for edits missed while down. Survives revives; exits only when the host is gone for good.
fn spawn_late_plugin_serve(plugin_serve: Arc<PluginServe>, host: Arc<PluginHost>) {
    tokio::spawn(async move {
        let mut updates = host.serve_info_updates();
        let mut gone = host.host_gone_updates();
        let mut warned = false;
        // Last applied info: a spurious wake re-applies nothing, while a revived
        // generation's new info re-activates (the revive resets the watch to None first).
        let mut applied: Option<(Option<u16>, bool)> = None;
        // Permanent death makes no watch change of its own, so a slow re-check
        // bounds how long the task can pin the host after it.
        let mut recheck = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(60),
        );
        loop {
            let info = *updates.borrow_and_update();
            if info.is_none() {
                // The revive reset: whatever the next generation pushes is a
                // fresh activation, even on a port equal to the last one.
                applied = None;
            }
            let key = info.map(|i| (i.middleware_port, i.runner_environments));
            if let Some(info) = info.filter(|_| key != applied) {
                applied = key;
                plugin_serve.set(&info);
                if let Some(p) = plugin_serve.mw_port() {
                    println!(
                        "  plugin middleware: forwarding unmatched requests to :{p} (host came up after boot)"
                    );
                    catch_up_resync(&host, p).await;
                }
            }
            // A death ends the task only when no revive is left. This task's own Arc keeps
            // the sender alive, so `updates.changed()` alone can never observe the death.
            if *gone.borrow_and_update() && !host.can_revive() {
                let why = if applied.is_none() {
                    "the plugin host exited before initializing; plugin-served routes will not activate"
                } else {
                    "the plugin host exited with no respawns left; plugin-served routes are down until the dev server restarts"
                };
                eprintln!("oj: warning: {why}");
                oj_diag::emit(
                    oj_diag::Event::new(oj_diag::Kind::HostExhausted, why)
                        .source(oj_diag::Source::Host),
                );
                return;
            }
            let await_init = !warned && applied.is_none();
            tokio::select! {
                changed = updates.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                changed = gone.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                _ = recheck.tick() => {}
                _ = tokio::time::sleep_until(host.init_warn_at()), if await_init => {
                    if !host.is_initialized() {
                        eprintln!(
                            "oj: warning: the plugin host has not finished initializing after {}s; plugin-served routes are inactive until it does",
                            plugins::INIT_WARN.as_secs()
                        );
                    }
                    warned = true;
                }
            }
        }
    });
}

/// The catch-up resync after a (re)activation on port `p`. The ack means only
/// "enqueued"; "resynced" is claimed only on the host's completion push, baseline
/// snapshotted BEFORE the enqueue.
async fn catch_up_resync(host: &Arc<PluginHost>, p: u16) {
    let mut done = host.resync_done_updates();
    let baseline = *done.borrow_and_update();
    if !resync_plugin_mw_with_retry(p).await {
        eprintln!(
            "oj: warning: the worker environment resync was not acknowledged; edits made while the plugin middleware was down may be stale until the next edit or a restart"
        );
        return;
    }
    println!("  plugin middleware: worker environment resync enqueued");
    let bound = plugins::PROBE_WINDOW;
    let enqueued_at = std::time::Instant::now();
    if await_resync_completion(&mut done, baseline, bound).await {
        println!("  plugin middleware: worker environments resynced (full reload)");
        return;
    }
    eprintln!(
        "oj: warning: the worker environment resync was enqueued but did not complete within {}s (invalidate queue stuck?); edits made while the plugin middleware was down may be stale until the next edit or a restart",
        bound.as_secs()
    );
    // Keep the receiver alive so a LATE drain is reported with its
    // true delay; the gone watch ends the wait (this Arc pins the sender).
    let host = Arc::clone(host);
    tokio::spawn(async move {
        loop {
            if *done.borrow_and_update() > baseline {
                println!(
                    "  plugin middleware: worker environments resynced late, {}s after the enqueue (full reload)",
                    enqueued_at.elapsed().as_secs()
                );
                return;
            }
            tokio::select! {
                changed = done.changed() => { if changed.is_err() { return; } }
                _ = host.host_gone_wait() => return,
            }
        }
    });
}

pub struct BuiltApp {
    pub router: Router,
    /// A server built on this one (Start dev) answers its own requests from
    /// here: inside the cors and host gates, ahead of everything else. See
    /// [`RouteHookSlot`].
    pub route_hook: RouteHookSlot,
    /// Vite's `server.headers`: the router's own files carry them, and so
    /// does a file the route hook serves as Vite's sirv would.
    pub dev_headers: Arc<Vec<(header::HeaderName, header::HeaderValue)>>,
    pub host: std::net::IpAddr,
    pub port: u16,
    pub strict_port: bool,
    pub proxy_prefixes: Vec<String>,
    /// Live plugin-middleware state (port + runner environments), shared with
    /// the router's state; a slow plugin host activates it after boot.
    pub plugin_serve: Arc<PluginServe>,
    /// This server's restarts, checked before they replace it.
    pub restarter: Arc<Restarter>,
    pub root: PathBuf,
    pub started: Instant,
    /// Sender for the `/__ws` broadcast: the channel the editor reads
    /// HMR + narration frames from. The start path pushes narration here.
    pub reload_tx: broadcast::Sender<String>,
    /// The client plugin host, for the shutdown hooks (buildEnd, closeBundle).
    pub plugin_host: Option<Arc<PluginHost>>,
    /// `server.open`: launch the browser once bound.
    pub open: bool,
    /// `server.https`: serve TLS with ALPN h2 + http/1.1 (Vite's secure dev
    /// server shape) instead of plain http.
    pub https: Option<oj_config::HttpsConfig>,
    /// `base`, `None` for `/`.
    pub base: Option<String>,
    /// The HMR gate (the editor-driven hold), when enabled: the Start
    /// server holds its page reload behind it like the plain path holds updates.
    pub hmr_gate: Option<HmrGateHandle>,
    /// The dev server's content index, shared with Start.
    pub content: Arc<ContentIndex>,
    hmr_ping_ms: Arc<std::sync::atomic::AtomicU64>,
    /// The SSR resolve/load pipeline, for the in-process SSR module runner.
    pub ssr: SsrBridge,
    pub watch_feed: WatchFeed,
    watch_tx: std::sync::mpsc::Sender<WatchMsg>,
    watch_ready: tokio::sync::watch::Receiver<bool>,
    typecheck: Option<Arc<typecheck::Typecheck>>,
    /// The server's state, for what the store's commands read off a
    /// session: the crawl's end, the writer's backlog, verification.
    state: Arc<ServerState>,
}

impl BuiltApp {
    /// Resolves once the eager crawl has compiled the whole graph (at once
    /// with `lazy`, which crawls nothing).
    pub async fn crawled(&self) {
        let _ = self.state.crawl_done.clone().wait_for(|done| *done).await;
    }

    /// Resolves once every entry handed to the store's writer is on disk
    /// (and queued for the substituter, with pushes on), or after `within`.
    /// Returns whether the backlog drained.
    pub async fn flush_store(&self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while self
            .state
            .pending_writes
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
        {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        true
    }

    /// The modules the eager crawl served, as the graph holds them.
    pub fn served_modules(&self) -> usize {
        crawl::served_module_paths(&self.state).len()
    }

    /// What hit verification found this session ([`DevServer::verify`]).
    pub fn verification(&self) -> store_verify::Verification {
        self.state.verification.lock().unwrap().clone()
    }

    /// The substituter this server reads through, if any.
    pub fn remote_store(&self) -> Option<Arc<store_remote::RemoteStore>> {
        self.state.remote_store.clone()
    }

    /// The Vite-protocol socket's keepalive interval for sockets that
    /// connect from now on (none: no pings), over `OJ_HMR_PING_MS`.
    pub fn set_hmr_ping(&self, ping: Option<Duration>) {
        self.hmr_ping_ms
            .store(hmr::ping_millis(ping), std::sync::atomic::Ordering::SeqCst);
    }

    /// Resolves once the watcher covers the root (chokidar's `ready`), or
    /// once it failed to start.
    pub async fn watcher_ready(&self) {
        let _ = self.watch_ready.clone().wait_for(|ready| *ready).await;
    }

    /// The dev listener, bound only once the watcher covers the root. Vite
    /// creates its watcher in createServer, before listen, so an edit made
    /// after the server first answers is always seen; binding earlier lost
    /// one that landed in between (a `.env` edit right after a restart).
    pub async fn bind_listener(&self) -> anyhow::Result<(tokio::net::TcpListener, u16)> {
        self.watcher_ready().await;
        let (listener, port) = bind_dev_listener(self.host, self.port, self.strict_port).await?;
        self.listener_bound(port);
        Ok((listener, port))
    }

    /// [`BuiltDev::bind_listener`] without telling the plugin hosts, whose
    /// `httpServer` emits "listening" when told: for a server that binds
    /// before it can answer and tells them itself, with the port and the
    /// interface this returns ([`plugins::dev_listener_bound`]), once it
    /// does.
    pub async fn bind_listener_unannounced(
        &self,
    ) -> anyhow::Result<(tokio::net::TcpListener, u16, String)> {
        self.watcher_ready().await;
        let (listener, port, interface) =
            bind_dev_socket(self.host, self.port, self.strict_port).await?;
        self.listener_bound(port);
        Ok((listener, port, interface))
    }

    fn listener_bound(&self, port: u16) {
        if let Some(typecheck) = &self.typecheck {
            typecheck.warm_after_first_serve();
        }
        typecheck::advertise(
            &self.root,
            self.host,
            port,
            self.https.is_some(),
            self.typecheck.is_some(),
        );
    }

    /// [`BuiltDev::serve`] as a future that owns what it needs, to run
    /// beside the rest of a boot.
    pub fn serve_owned(
        &self,
        listener: tokio::net::TcpListener,
        app: axum::Router,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send + 'static {
        let app = match &self.typecheck {
            Some(typecheck) => typecheck.count_requests(app),
            None => app,
        };
        let https = self.https.clone();
        async move { tls::serve_router(listener, app, https.as_ref()).await }
    }

    /// Serves `app` (this app's router, possibly wrapped) on the listener
    /// `bind_listener` returned, counting its requests for the type checker,
    /// whose first check waits for the first page.
    pub async fn serve(
        &self,
        listener: tokio::net::TcpListener,
        app: axum::Router,
    ) -> anyhow::Result<()> {
        let app = match &self.typecheck {
            Some(typecheck) => typecheck.count_requests(app),
            None => app,
        };
        tls::serve_router(listener, app, self.https.as_ref()).await
    }

    /// Stops the file watcher and returns once it is gone, so nothing under
    /// the root (its removal included) can reach HMR or a restart after.
    pub fn close_watcher(&self) {
        let (ack, done) = std::sync::mpsc::channel();
        if self.watch_tx.send(WatchMsg::Close(ack)).is_ok() {
            let _ = done.recv_timeout(Duration::from_secs(10));
        }
    }
}

pub async fn bind_dev_listener(
    host: std::net::IpAddr,
    preferred: u16,
    strict: bool,
) -> anyhow::Result<(tokio::net::TcpListener, u16)> {
    let (listener, port, interface) = bind_dev_socket(host, preferred, strict).await?;
    // Plugin hosts' stub httpServer emits "listening" on this (Vite parity:
    // the socket really accepts, address() reports the real bind).
    plugins::dev_listener_bound(port, &interface);
    Ok((listener, port))
}

/// The dev socket: `preferred`, or the next free port after it unless
/// `strict`. With the port and the interface it is bound to.
async fn bind_dev_socket(
    host: std::net::IpAddr,
    preferred: u16,
    strict: bool,
) -> anyhow::Result<(tokio::net::TcpListener, u16, String)> {
    for port in preferred..=u16::MAX {
        let addr = SocketAddr::from((host, port));
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => {
                let local = listener.local_addr();
                let bound = local.as_ref().map(|a| a.port()).unwrap_or(port);
                let interface = local
                    .as_ref()
                    .map(|a| a.ip().to_string())
                    .unwrap_or_else(|_| host.to_string());
                return Ok((listener, bound, interface));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                if strict {
                    return Err(anyhow::anyhow!("Port {port} is already in use"));
                }
                eprintln!("Port {port} is in use, trying another one...");
            }
            Err(e) => return Err(e).with_context(|| format!("cannot bind {addr}")),
        }
    }
    Err(anyhow::anyhow!(
        "no available port found between {preferred} and 65535"
    ))
}

/// Inputs of the client `import.meta.env` / `process.env.NODE_ENV` defines. Rebuilt
/// after plugin-host boot with the config()-hook env delta.
struct ClientDefines<'a> {
    app: oj_env::AppEnv,
    config: &'a oj_config::OjConfig,
}

impl ClientDefines<'_> {
    fn has_prefix(&self, key: &str) -> bool {
        self.app.has_prefix(key)
    }

    /// `delta`: env changes plugin `config()` hooks made.
    fn build(&self, delta: &[(String, String)]) -> Defines {
        let mut defines = self.app.import_meta_env_defines(
            oj_env::get(),
            delta,
            self.config.base.as_deref().unwrap_or("/"),
            false,
        );
        // Vite defines process.env.NODE_ENV in dev too (nodeEnv = NODE_ENV || mode);
        // DEV/PROD follow it: `NODE_ENV=production vite dev` is PROD.
        let node_env = self.app.node_env();
        defines.extend(oj_config::config_defines(self.config));
        defines.extend(oj_config::environment_defines(self.config, "client"));
        let node_env_json =
            serde_json::to_string(&node_env).unwrap_or_else(|_| "\"development\"".into());
        for key in [
            "process.env.NODE_ENV",
            "global.process.env.NODE_ENV",
            "globalThis.process.env.NODE_ENV",
        ] {
            if !defines.iter().any(|(k, _)| k == key) {
                defines.push((key.to_string(), node_env_json.clone()));
            }
        }
        // The oxc replacer refuses duplicate keys outright (silently disabling
        // every define), so dedupe keeping the last occurrence; and a
        // `define` of `import.meta.env.X` joins the `import.meta.env` object,
        // as Vite's import analysis folds the user's env defines into it.
        oj_env::fold_env_keys_into_object(defines)
    }
}

/// What the final client define list yields for the server state.
struct InstalledDefines {
    html_env: std::collections::BTreeMap<String, String>,
    /// Salts the persistent cache: a cached compile embeds the defines.
    digest: String,
}

impl InstalledDefines {
    fn of(defines: &Defines) -> Self {
        let html_env = oj_env::html_env_map(defines);
        let mut hasher = blake3::Hasher::new();
        for (k, v) in defines {
            hasher.update(k.as_bytes());
            hasher.update(&[0]);
            hasher.update(v.as_bytes());
            hasher.update(&[0]);
        }
        let digest = hasher.finalize().to_hex().to_string();
        InstalledDefines { html_env, digest }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PluginsFormat {
    Oj,
    Vite,
}

impl PluginsFormat {
    fn as_str(self) -> &'static str {
        match self {
            PluginsFormat::Oj => "oj",
            PluginsFormat::Vite => "vite",
        }
    }
}

struct PluginFile {
    path: PathBuf,
    format: PluginsFormat,
    label: String,
}

/// The app's plugin file. Without one there is no plugin host: Vite's dev
/// HTML transform runs natively (dev_html).
fn plugin_file(root: &Path, config_file: Option<&Path>) -> Option<PluginFile> {
    let source = plugins::plugin_source(root, config_file)?;
    match source {
        plugins::PluginSource::OjPlugins(p) => Some(PluginFile {
            label: p.file_name().unwrap().to_string_lossy().into_owned(),
            path: p,
            format: PluginsFormat::Oj,
        }),
        plugins::PluginSource::ViteConfig(p) => Some(PluginFile {
            path: p,
            format: PluginsFormat::Vite,
            label: "vite.config".to_string(),
        }),
    }
}

/// An empty `oj.plugins.mjs` in the cache, for a host with no plugin file:
/// `server.proxy` runs in the host.
fn empty_plugin_file(root: &Path) -> Option<PluginFile> {
    let path = oj_cache::cache_root(root).join("empty.plugins.mjs");
    std::fs::create_dir_all(path.parent()?).ok()?;
    std::fs::write(&path, "export default [];\n").ok()?;
    Some(PluginFile {
        path,
        format: PluginsFormat::Oj,
        label: "no plugin file".to_string(),
    })
}

/// Before any engine can spawn: reap children a SIGKILLed predecessor (OOM
/// kill, supervisor escalation) left behind and start this process's file;
/// plugin-hook children register (own process group each) so restarts and
/// shutdown can kill whole plugin-spawned trees. Repeating it is harmless.
fn prepare_engines(root: &Path) {
    prepare_cache_root(root);
    child_groups::init_registry(&oj_cache::cache_root(root).join("children"));
    deno_process::oj_hook::set(child_groups::register, child_groups::unregister);
    // The engine's own signal path (deno_signals) exits the process itself on an
    // unhandled SIGHUP/SIGTERM/SIGINT, beating the tokio shutdown task; sweep there
    // too or a supervisor restart strands every plugin child (workerd) on pid 1.
    deno_process::oj_hook::set_shutdown_sweep(|| {
        watch::note_shutting_down();
        child_groups::kill_all();
    });
}

/// The plugin host's engine, booting and importing vite while the config is
/// read, instead of after. Not when the last evaluation found no plugin to
/// host (the boot then drops the host, once the config confirms it). A fresh
/// evaluation runs on it and the host takes the run over: the config and its
/// hooks run once, as in Vite.
fn host_prewarm(
    root: &Path,
    config_file: Option<&Path>,
    mode: &str,
    registry: &oj_js::EngineRegistry,
) -> Option<plugins::HostPrewarm> {
    let warm = plugin_file(root, config_file)
        .filter(|f| f.format == PluginsFormat::Vite)
        .filter(|_| plugins::cached_active_plugins(root, config_file, mode) != Some(0))
        .and_then(|_| PluginHost::prewarm(root, Some(registry.clone())))?;
    warm.offer_to_extraction(root);
    Some(warm)
}

/// A host engine started before the dev server builds (Start reads the config
/// alongside), which the build takes.
struct EarlyHost {
    root: PathBuf,
    registry: oj_js::EngineRegistry,
    prewarm: Option<plugins::HostPrewarm>,
}

static EARLY_HOST: std::sync::Mutex<Option<EarlyHost>> = std::sync::Mutex::new(None);

/// Starts the dev server's plugin host engine now, offered to the config's
/// first evaluation, for a caller that reads the config before the dev server
/// builds (Start): that evaluation is the host's, as Vite resolves once.
pub fn start_host_engine_early(
    root: &Path,
    config_file: Option<&Path>,
    mode: &str,
    port: Option<u16>,
    host: Option<&str>,
) {
    prepare_engines(root);
    plugins::set_cli_inline(root, cli_inline(port, host));
    let registry = oj_js::EngineRegistry::new();
    let prewarm = host_prewarm(root, config_file, mode, &registry);
    *EARLY_HOST.lock().unwrap_or_else(|e| e.into_inner()) = Some(EarlyHost {
        root: root.to_path_buf(),
        registry,
        prewarm,
    });
}

fn take_early_host(root: &Path) -> Option<EarlyHost> {
    let mut slot = EARLY_HOST.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_some_and(|e| e.root == root) {
        slot.take()
    } else {
        None
    }
}

/// The dev host's environment mode (Vite's `environment.mode`).
const HOST_ENV_MODE: &str = "dev";

/// The inline config a Vite CLI run with these flags would carry (cli.ts:
/// `server: cleanGlobalCLIOptions(options)`): only what was passed.
fn cli_inline(port: Option<u16>, host: Option<&str>) -> serde_json::Value {
    let mut server = serde_json::Map::new();
    if let Some(port) = port {
        server.insert("port".into(), port.into());
    }
    if let Some(host) = host {
        server.insert("host".into(), host.into());
    }
    if server.is_empty() {
        return serde_json::json!({});
    }
    serde_json::json!({ "server": server })
}

/// The dev plugin host's spawn payload (its own environment is the client).
#[allow(clippy::too_many_arguments)]
fn plugin_host_payload(
    root: &Path,
    config: &oj_config::OjConfig,
    server_cfg: &oj_config::ServerConfig,
    dev_mode: &str,
    port: u16,
    cli: &serde_json::Value,
    format: PluginsFormat,
    is_start: bool,
    native_import_protection: bool,
) -> String {
    let mut cfg = serde_json::json!({
        "config": {
            "root": root.display().to_string(),
            "base": config.base.clone().unwrap_or_else(|| "/".into()),
            "mode": dev_mode,
            "command": "serve",
            "define": config.define,
            // For an oj-config-format app this is the only place the host learns
            // `server.proxy` ({from,to} rewrites cross; a FUNCTION rewrite rides the
            // host's own loaded config). strictPort etc: plugins read oj's real values.
            "server": {
                "port": port,
                "strictPort": oj_config::server_strict_port(config),
                "host": server_cfg.host,
                "proxy": server_cfg.proxy,
            },
            // `{}` rather than null: the host deep-merges this over the user's resolved
            // config, and null would erase its environments (and per-environment define).
            "environments": config.environments.clone().unwrap_or_default(),
        },
        "env": { "command": "serve", "mode": dev_mode },
        "environment": { "name": "client", "mode": HOST_ENV_MODE },
        "pluginsFormat": format.as_str(),
        // Optimizer include snapshot from Vite's prior _metadata.json: BOTH the preseed
        // child and buildEnvironments fold it into optimizeDeps.include so the seeded
        // configHash matches and a cold boot never re-optimizes in-host (server.restart()).
        "preseedIncludePath": oj_cache::cache_root(root).join("preseed-include.json").to_string_lossy(),
        "ojStartMode": is_start,
        // oj checks Start's imports itself, so the host leaves Start's import
        // protection plugins out.
        "ojNativeImportProtection": native_import_protection,
        // `--debug boot`: the host's own `[oj-phase]` lines.
        "bootPhases": oj_env::get().knobs.boot_phases,
        // What the command line set (`--port`, `--host`): Vite's CLI puts these in
        // the inline config its config hooks run under.
        "cliInline": cli,
    });
    if format == PluginsFormat::Vite {
        // The extractor's verdict rides the spawn payload: TRUE is authoritative, FALSE
        // falls through to the host's own declaration check; omitted for oj plugin files.
        cfg["runnerBacked"] = serde_json::json!(oj_config::ssr_runner_backed(config));
    }
    cfg.to_string()
}

/// Spawn the client plugin host. Nothing left after native filtering = an idle
/// process on the hot path: drop it (dropping the Arc kills it). EXCEPT with
/// `server.proxy`: a function rewrite/configure/bypass needs a JS home.
#[allow(clippy::too_many_arguments)]
async fn spawn_plugin_host(
    root: &Path,
    file: &PluginFile,
    payload: &str,
    registry: &oj_js::EngineRegistry,
    prewarm: Option<plugins::HostPrewarm>,
    keep_for_proxy: bool,
    is_start: bool,
    boot_preseed: Option<tokio::sync::watch::Receiver<bool>>,
) -> anyhow::Result<Option<Arc<PluginHost>>> {
    let label = &file.label;
    // Vite's createServer creates and inits every environment before its
    // configureServer hooks run, the ssr one included: the host's own init
    // opens the ssr container (the framework plugins oj reimplements left out
    // under Start).
    let spawned = PluginHost::spawn_dev(
        root,
        &file.path,
        payload,
        Some(registry.clone()),
        prewarm,
        &[("ssr", is_start)],
        boot_preseed,
    )
    .await;
    // A config whose plugins cannot load fails the boot, as it fails Vite's
    // createServer: never a server running without the app's plugins.
    let host = spawned.map_err(|e| anyhow::anyhow!("the plugin host failed to start: {e}"))?;
    let count = host.plugin_count().await;
    // A plugin that fails the host's init (a throwing config hook, an
    // environment it cannot apply to) fails the boot, as it fails Vite's
    // createServer: never a server running without the app's plugins.
    if *host.host_gone_updates().borrow() {
        host.shutdown();
        anyhow::bail!("the plugin host failed to initialize (see the error above)");
    }
    // With no plugin active in any environment, the dev HTML transform runs
    // natively and the host goes, unless it hosts `server.proxy`.
    if count == 0 && host.top_level_plugin_count().await == 0 {
        if keep_for_proxy {
            println!("  plugins: {label} (none active; host kept for server.proxy or build.assetsInlineLimit)");
            return Ok(Some(host));
        }
        host.shutdown();
        println!("  plugins: {label} (none active; served natively)");
        return Ok(None);
    }
    println!("  plugins: {label}");
    Ok(Some(host))
}

/// Fold config()-hook env mutations (e.g. a plugin flipping a VITE_* flag) and the
/// `define` entries the hooks returned (Vite merges them into config.define; the
/// plugin's value wins) into the client defines before any module compiles.
async fn fold_plugin_defines(host: &PluginHost, defines: &ClientDefines<'_>) -> Option<Defines> {
    let prefixed: Vec<(String, String)> = host
        .env_delta()
        .await
        .into_iter()
        .filter(|(k, _)| defines.has_prefix(k))
        .collect();
    let plugin_defines = host.config_defines().await;
    if prefixed.is_empty() && plugin_defines.is_empty() {
        return None;
    }
    let overridden: std::collections::HashSet<&str> =
        plugin_defines.iter().map(|(k, _)| k.as_str()).collect();
    let mut merged = defines.build(&prefixed);
    merged.retain(|(k, _)| !overridden.contains(k.as_str()));
    merged.extend(plugin_defines.iter().cloned());
    Some(oj_env::fold_env_keys_into_object(merged))
}

/// Which plugin hooks exist, so per-module and per-save RPCs nothing consumes
/// are skipped (the tagger case: no transform, no HMR hooks).
#[derive(Default)]
struct PluginCaps {
    use_module_parsed: bool,
    collects_from_transforms: bool,
    have_transform: bool,
    have_load: bool,
    have_resolve_id: bool,
    pre_resolve_id_res: Option<Vec<plugins::HookFilter>>,
    dep_transform_res: Vec<plugins::HookFilter>,
    dep_load_res: Vec<plugins::HookFilter>,
    resolve_id_res: Vec<plugins::HookFilter>,
    have_transform_index_html: bool,
}

/// The bare imports a host's `pre` resolveId hooks may claim: `None` offers
/// every one. A pattern oj cannot carry offers every one, never none.
async fn pre_resolve_filters(
    host: &PluginHost,
    have_resolve_id: bool,
) -> Option<Vec<plugins::HookFilter>> {
    if !have_resolve_id {
        return Some(Vec::new());
    }
    host.pre_resolve_id_filters().await
}

impl PluginCaps {
    async fn probe(host: &PluginHost) -> Self {
        let use_module_parsed = host.has_module_parsed().await;
        let collects_from_transforms = host.collects_from_transforms().await;
        let have_transform = host.has_transform().await;
        let have_load = host.has_load().await;
        let have_resolve_id = host.has_resolve_id().await;
        let pre_resolve_id_res = pre_resolve_filters(host, have_resolve_id).await;
        let dep_transform_res = host.dep_transform_filters().await;
        let dep_load_res = host.dep_load_filters().await;
        let resolve_id_res = host.resolve_id_filters().await;
        // Prime the per-plugin filter plan (hook_wants_* gates read it live): a filtered
        // hook's RPC is skipped for app modules its filter can never claim.
        let _ = host.build_hook_plan().await;
        let have_transform_index_html = host.has_transform_index_html().await;
        PluginCaps {
            use_module_parsed,
            collects_from_transforms,
            have_transform,
            have_load,
            have_resolve_id,
            pre_resolve_id_res,
            dep_transform_res,
            dep_load_res,
            resolve_id_res,
            have_transform_index_html,
        }
    }
}

fn hmr_gate_of(server_cfg: &oj_config::ServerConfig) -> Option<Arc<HmrGate>> {
    let knobs = &oj_env::get().knobs;
    let enabled = server_cfg.hmr_gate == Some(true) || knobs.hmr_gate;
    if !enabled {
        return None;
    }
    let full_reload = knobs.hmr_full_reload;
    println!(
        "  hmr gate: on ({})",
        if full_reload {
            "full-reload"
        } else {
            "granular"
        }
    );
    Some(Arc::new(HmrGate {
        full_reload,
        max_hold: Duration::from_millis(240_000),
        inner: Mutex::new(GateInner::default()),
        held_reload: std::sync::atomic::AtomicBool::new(false),
    }))
}

struct HmrSetup {
    enabled: bool,
    ws_path: String,
    ws_token: String,
    ws_token_check: bool,
    client_js: String,
}

fn hmr_setup(
    config: &oj_config::OjConfig,
    server_cfg: &oj_config::ServerConfig,
    gated: bool,
) -> HmrSetup {
    let enabled = server_cfg
        .hmr
        .as_ref()
        .map(|h| !h.is_disabled())
        .unwrap_or(true);
    if !enabled {
        println!("  hmr: disabled (server.hmr: false)");
    }
    let options = match &server_cfg.hmr {
        Some(oj_config::HmrConfig::Options(o)) => Some(o.clone()),
        _ => None,
    };
    if options
        .as_ref()
        .is_some_and(|o| o.port.is_some() && o.client_port.is_none())
    {
        println!(
            "  hmr.port is not applied (the socket shares the dev server port); set hmr.clientPort for the port the browser dials"
        );
    }
    let ws_path = hmr_socket_path(options.as_ref());
    let ws_token = new_ws_token();
    // In gated mode an external editor attaches from a browser page, so the token
    // is not demanded there (as with Vite's legacy.skipWebSocketTokenCheck).
    let ws_token_check = !gated
        && config
            .legacy
            .as_ref()
            .and_then(|l| l.skip_web_socket_token_check)
            != Some(true);
    let forward_console =
        resolve_forward_console(server_cfg.forward_console.as_ref(), &oj_env::get().knobs);
    let client_js = render_client_js(
        CLIENT_JS,
        options.as_ref(),
        &ws_path,
        &ws_token,
        &forward_console,
    );
    HmrSetup {
        enabled,
        ws_path,
        ws_token,
        ws_token_check,
        client_js,
    }
}

/// Waits on a plugin host answer from synchronous code (an asset URL is named
/// both in async handlers and on a compile's blocking thread). A multi-thread
/// runtime blocks in place; elsewhere (a current-thread runtime, no runtime)
/// a scoped thread drives the future on a runtime of its own.
fn block_on_host<T: Send>(
    f: impl std::future::Future<Output = Result<T, String>> + Send,
) -> Result<T, String> {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
            return tokio::task::block_in_place(|| handle.block_on(f));
        }
    }
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("assetsInlineLimit: {e}"))?
                    .block_on(f)
            })
            .join()
            .unwrap_or_else(|_| Err("assetsInlineLimit: the waiting thread panicked".into()))
    })
}

/// How the app's Vite applies tsconfig `paths`: vite-tsconfig-paths among
/// the plugins (with `resolve.tsconfigPaths` too, Vite's own resolver after
/// it), Vite 8's own `resolve.tsconfigPaths`, or neither, where Vite's dev
/// server applies none. Plugins unknown (no plugin host
/// ran) count as none: Vite with no config applies no `paths`.
pub fn tsconfig_paths(config: &oj_config::OjConfig) -> oj_resolver::TsconfigPaths {
    let resolve = config.resolve.as_ref();
    let plugin = resolve.and_then(|r| r.tsconfig_paths_plugin) == Some(true);
    let native = resolve.and_then(|r| r.tsconfig_paths) == Some(true);
    match (plugin, native) {
        (true, true) => oj_resolver::TsconfigPaths::PluginNative,
        (true, false) => oj_resolver::TsconfigPaths::Plugin,
        (false, true) => oj_resolver::TsconfigPaths::Native,
        (false, false) => oj_resolver::TsconfigPaths::Neither,
    }
}

/// Vite's top-level `tsconfig` option, as a path.
pub fn tsconfig_file(config: &oj_config::OjConfig) -> Option<PathBuf> {
    config
        .resolve
        .as_ref()
        .and_then(|r| r.tsconfig_file.as_deref())
        .map(PathBuf::from)
}

/// The client environment's resolver, as the dev server builds it.
pub fn client_resolver(root: &Path, config: &oj_config::OjConfig) -> OjResolver {
    OjResolver::with_settings(root, client_settings(config))
}

/// A dev environment's resolver for plugins (`this.resolve`, `this.load`), with
/// the options Vite gives that environment (`resolveEnvironmentResolveOptions`).
/// Unlike [`ssr_resolver`] nothing is adjusted for the Node runtime: a
/// runner-backed environment's conditions are what its plugins see in Vite.
/// `reported` is the environment's resolved conditions and mainFields when the
/// plugin host has Vite's resolved config; else the config's own lists and the
/// consumer's defaults answer.
pub(crate) fn environment_resolver(
    root: &Path,
    config: &oj_config::OjConfig,
    name: &str,
    consumer_server: bool,
    dev: bool,
    reported: Option<&plugins::ReportedResolve>,
) -> OjResolver {
    // Vite's isSsrTargetWebworkerEnvironment keeps the client defaults.
    let server =
        consumer_server && !(name == "ssr" && oj_config::ssr_externals(config).webworker());
    let reported_list = |pick: fn(&plugins::ReportedResolve) -> &Option<Vec<String>>| {
        reported.and_then(|r| pick(r).clone())
    };
    let conditions = match reported_list(|r| &r.conditions) {
        Some(list) => oj_config::reported_conditions(list, dev),
        None => oj_config::environment_resolve_conditions(config, name, server, dev),
    };
    let main_fields = reported_list(|r| &r.main_fields)
        .or_else(|| oj_config::environment_main_fields(config, name));
    let extensions = reported_list(|r| &r.extensions)
        .or_else(|| oj_config::environment_extensions(config, name));
    let dedupe =
        reported_list(|r| &r.dedupe).unwrap_or_else(|| oj_config::environment_dedupe(config, name));
    OjResolver::with_settings(
        root,
        oj_resolver::ResolveSettings {
            conditions,
            // Vite gives every environment the top-level alias.
            alias: oj_config::top_level_alias(config),
            dedupe,
            extensions,
            main_fields,
            preserve_symlinks: oj_config::resolve_preserve_symlinks(config),
            server,
            tsconfig_paths: tsconfig_paths(config),
            tsconfig_file: tsconfig_file(config),
        },
    )
}

/// The client environment's resolve settings, as the dev server builds them.
fn client_settings(config: &oj_config::OjConfig) -> oj_resolver::ResolveSettings {
    oj_resolver::ResolveSettings {
        conditions: oj_config::resolve_conditions(config, "client"),
        alias: oj_config::resolve_alias(config, "client"),
        dedupe: oj_config::environment_dedupe(config, "client"),
        extensions: oj_config::resolve_extensions(config),
        main_fields: oj_config::resolve_main_fields(config),
        preserve_symlinks: oj_config::resolve_preserve_symlinks(config),
        server: false,
        tsconfig_paths: tsconfig_paths(config),
        tsconfig_file: tsconfig_file(config),
    }
}

/// Everything besides the source bytes that changes a module's compiled
/// output, folded into the persistent module cache's salt. Metro's rule:
/// hash the toolchain, not just the file. Covers, by content digest: the
/// dependency epoch (lockfiles, patches, package.json, also the
/// plugin-version epoch), the config graph (vite config plus every file it
/// imported, an `oj.plugins.mjs`), every `tsconfig*.json` at the root, the
/// PostCSS config and browserslist, and the resolver settings with alias targets
/// hashed root- or workspace-relative so the salt is worktree-independent.
fn module_cache_config_salt(
    root: &Path,
    settings: &oj_resolver::ResolveSettings,
    config_path: Option<&Path>,
) -> String {
    // Spelled (uncanonicalized) workspace: alias targets come from config
    // resolution against the root's own spelling, and the salt only needs
    // internal consistency, not realpath identity.
    let workspace = oj_cache::store::workspace_root(root);
    let mut hasher = blake3::Hasher::new();
    // The root's own place in the workspace: entries name in-workspace files
    // outside the root by their `/@fs/@mono/<rel>` url, which a reader
    // expands against ITS workspace, so two checkouts whose roots sit at
    // different depths (a stray `node_modules` above one of them) must not
    // share a key.
    hasher.update(b"\0pos=");
    hasher.update(
        oj_cache::store::rel_key(&workspace, root)
            .unwrap_or_default()
            .as_bytes(),
    );
    optimize::hash_lockfiles(root, &mut hasher);
    hash_linked_packages(root, &workspace, &mut hasher);
    // Every tsconfig at the root, not the top one alone: the resolver follows
    // `references` and `extends`, and Vite's template keeps `paths` in
    // tsconfig.app.json.
    let mut inputs = vec![root.join("package.json")];
    if let Ok(entries) = std::fs::read_dir(root) {
        inputs.extend(entries.flatten().map(|e| e.path()).filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("tsconfig") && n.ends_with(".json"))
        }));
    }
    inputs.extend(settings.tsconfig_file.iter().cloned());
    // A plain stylesheet compiles through the app's PostCSS config and its
    // browserslist targets, and its entry persists like a module's.
    inputs.extend(crate::css_serve::find_postcss_config(root));
    inputs.push(root.join(".browserslistrc"));
    inputs.sort();
    inputs.dedup();
    for file in &inputs {
        if let Ok(bytes) = std::fs::read(file) {
            hasher.update(oj_cache::store::salt_key(root, &workspace, file).as_bytes());
            hasher.update(&bytes);
        }
    }
    // The plugin chain: the vite config and what it imports, and an
    // `oj.plugins.mjs` when the app has one (which `plugin_source` runs in
    // the vite config's place; its own imports are not recorded, so an edit
    // to a file it imports is not a re-salt).
    let mut config_files: Vec<PathBuf> = config_path.map(Path::to_path_buf).into_iter().collect();
    if let Some(config) = config_path {
        config_files.extend(plugins::config_dependencies_of(config));
    }
    config_files.extend(plugins::plugins_file(root));
    config_files.sort();
    config_files.dedup();
    for file in &config_files {
        if let Ok(bytes) = std::fs::read(file) {
            let id = oj_cache::store::salt_key(root, &workspace, file);
            hasher.update(id.as_bytes());
            hasher.update(&bytes);
        }
    }
    // Each list under its own tag, each entry NUL-terminated: two lists
    // whose entries merely concatenate alike salt apart.
    hasher.update(b"\0resolve");
    for (tag, list) in [
        (b"c" as &[u8], Some(&settings.conditions)),
        (b"d", Some(&settings.dedupe)),
        (b"e", settings.extensions.as_ref()),
        (b"m", settings.main_fields.as_ref()),
    ] {
        hasher.update(b"\0");
        hasher.update(tag);
        for entry in list.into_iter().flatten() {
            hasher.update(entry.as_bytes());
            hasher.update(b"\0");
        }
    }
    for (find, replacement) in &settings.alias {
        hasher.update(b"a");
        hasher.update(find.as_bytes());
        hasher.update(b"=");
        hasher
            .update(oj_cache::store::salt_key(root, &workspace, Path::new(replacement)).as_bytes());
    }
    hasher.update(&[b's', settings.preserve_symlinks as u8]);
    hasher.update(format!("\0tp={:?}", settings.tsconfig_paths).as_bytes());
    if let Some(file) = &settings.tsconfig_file {
        hasher.update(b"\0tf=");
        hasher.update(oj_cache::store::salt_key(root, &workspace, file).as_bytes());
    }
    format!("cfg={}", hasher.finalize().to_hex())
}

/// The persistent cache's tool identity: the package version and a digest
/// of the sources it was built from (`OJ_SOURCE_ID`, from the build
/// script), so two builds of one version never serve each other's compiler
/// output through a shared store.
pub const fn tool_version() -> &'static str {
    concat!(env!("CARGO_PKG_VERSION"), "+", env!("OJ_SOURCE_ID"))
}

/// Packages linked into `node_modules` from outside any registry layout (a
/// workspace package, `npm link`, a `file:` dependency): a plugin among
/// them changes without a lockfile or manifest change, so each one's
/// manifest and the files it names as entries are salted by content. A
/// registry install (pnpm's `.pnpm` links, a plain directory) is the
/// lockfile's to describe. Other files of a linked package are not read: a
/// plugin spread over many modules is served by the next release's
/// manifest or version bump, as webpack's `buildDependencies` leaves it.
fn hash_linked_packages(root: &Path, workspace: &Path, hasher: &mut blake3::Hasher) {
    // The root's own node_modules and the workspace's (npm and yarn
    // workspaces hoist a linked package above the app).
    let mut dirs = vec![root.join("node_modules")];
    if workspace != root {
        dirs.push(workspace.join("node_modules"));
    }
    let mut links: Vec<PathBuf> = Vec::new();
    for modules in dirs {
        for entry in std::fs::read_dir(&modules).into_iter().flatten().flatten() {
            let path = entry.path();
            let scoped = entry.file_name().to_string_lossy().starts_with('@');
            if scoped && !path.is_symlink() {
                links.extend(
                    std::fs::read_dir(&path)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|e| e.path()),
                );
            } else {
                links.push(path);
            }
        }
    }
    links.retain(|p| p.is_symlink());
    links.sort();
    links.dedup();
    for link in links {
        let Ok(target) = std::fs::canonicalize(&link) else {
            continue;
        };
        if target.components().any(|c| c.as_os_str() == "node_modules") {
            continue;
        }
        let Ok(manifest) = std::fs::read(target.join("package.json")) else {
            continue;
        };
        hasher.update(b"\0link=");
        hasher.update(oj_cache::store::salt_key(root, workspace, &link).as_bytes());
        hasher.update(&manifest);
        for entry in manifest_entry_files(&manifest) {
            if let Ok(bytes) = std::fs::read(target.join(&entry)) {
                hasher.update(b"\0");
                hasher.update(entry.as_bytes());
                hasher.update(&bytes);
            }
        }
    }
}

/// The relative files a package manifest names as entries: `main`,
/// `module` and every string leaf under `exports`, at most 32.
fn manifest_entry_files(manifest: &[u8]) -> Vec<String> {
    fn leaves(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s) if s.starts_with("./") || !s.contains('/') => {
                out.push(s.trim_start_matches("./").to_string());
            }
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Object(map) => map.values().for_each(|v| leaves(v, out)),
            serde_json::Value::Array(items) => items.iter().for_each(|v| leaves(v, out)),
            _ => {}
        }
    }
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(manifest) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in ["main", "module", "exports"] {
        if let Some(value) = json.get(key) {
            leaves(value, &mut out);
        }
    }
    out.sort();
    out.dedup();
    out.truncate(32);
    out
}

/// Whether a stored entry's code or sourcemap names one of `dirs` as a path:
/// the directory followed by a separator, so a root `/app` is not found in
/// a route string `"/app-settings"`. A directory with no name of its own
/// (`/`, the workspace of a sandbox image with a top-level `node_modules`)
/// names nothing: every path would match it.
pub(crate) fn names_checkout(stored: &CachedModule, dirs: &[&Path]) -> bool {
    dirs.iter().any(|dir| {
        if dir.file_name().is_none() {
            return false;
        }
        let needle = format!("{}/", dir.to_string_lossy().trim_end_matches('/'));
        stored.code.contains(&needle)
            || stored
                .map_json
                .as_deref()
                .is_some_and(|m| m.contains(&needle))
    })
}

/// Feeds the unbundled Node SSR path, and the SSR build's externalization
/// probe (Vite resolves a dependency before externalizing it). Conditions
/// never cross runtimes: a runner-backed ssr environment's list describes
/// workerd, so this Node consumer takes Vite's Node server defaults instead.
pub fn ssr_resolver(root: &Path, config: &oj_config::OjConfig) -> OjResolver {
    OjResolver::with_settings(
        root,
        oj_resolver::ResolveSettings {
            conditions: if oj_config::ssr_runner_backed(config) {
                oj_config::node_server_conditions(config, true)
            } else {
                oj_config::resolve_conditions(config, "ssr")
            },
            alias: oj_config::resolve_alias(config, "ssr"),
            dedupe: oj_config::resolve_dedupe(config),
            extensions: oj_config::resolve_extensions(config),
            // The ssr environment's own list only: environments never inherit
            // the top-level mainFields in Vite, and a resolved config carries
            // the CLIENT defaults there (`browser` first).
            main_fields: oj_config::ssr_resolve_main_fields(config),
            preserve_symlinks: oj_config::resolve_preserve_symlinks(config),
            // Vite's server environment: no `browser` main field or remap.
            server: true,
            tsconfig_paths: tsconfig_paths(config),
            tsconfig_file: tsconfig_file(config),
        },
    )
}

/// How Vite's module runner resolves a bare import it externalizes
/// (fetchModule's tryNodeResolve): mainFields `["main"]`, the ssr external
/// conditions with `import` (getConditions), extensions `.js`, `.cjs` and
/// `.json`, `resolve.dedupe`, and no alias (an aliased import is never
/// external).
pub fn ssr_external_resolver(root: &Path, config: &oj_config::OjConfig) -> OjResolver {
    let mut conditions = oj_config::ssr_external_conditions(config, true);
    conditions.push("import".to_string());
    OjResolver::with_settings(
        root,
        oj_resolver::ResolveSettings {
            conditions,
            alias: Vec::new(),
            dedupe: oj_config::resolve_dedupe(config),
            extensions: Some([".js", ".cjs", ".json"].map(String::from).to_vec()),
            main_fields: Some(vec!["main".to_string()]),
            preserve_symlinks: oj_config::resolve_preserve_symlinks(config),
            server: true,
            tsconfig_paths: oj_resolver::TsconfigPaths::Off,
            tsconfig_file: None,
        },
    )
}

/// Vite: `allow: raw?.fs?.allow ?? [searchForWorkspaceRoot(root)]`. The workspace
/// root is the DEFAULT, not an addition: a user allow list replaces it.
fn fs_allow_list(
    root: &Path,
    server_cfg: &oj_config::ServerConfig,
) -> std::collections::HashSet<PathBuf> {
    let roots: Vec<PathBuf> = match server_cfg.fs.as_ref().and_then(|f| f.allow.as_ref()) {
        Some(allow) => allow
            .iter()
            .map(|p| {
                let pb = PathBuf::from(p);
                if pb.is_absolute() {
                    pb
                } else {
                    root.join(&pb)
                }
            })
            .collect(),
        None => vec![workspace_root(root)],
    };
    let mut set = std::collections::HashSet::new();
    for r in roots {
        insert_allow_root(&mut set, r);
    }
    // Every node_modules on the root's lookup path: a bare import resolves
    // into one, and Vite serves whatever its resolver resolved (its safe
    // module paths). Allowing a dep's package only once its importer compiled
    // made a reload after a restart 403: the browser fetches the imports it
    // remembers before the new process has compiled their importer.
    for dir in root.ancestors() {
        let node_modules = dir.join("node_modules");
        if node_modules.is_dir() {
            insert_allow_root(&mut set, node_modules);
        }
    }
    set
}

#[allow(clippy::too_many_arguments)]
fn optimized_deps(
    root: &Path,
    config: &oj_config::OjConfig,
    dev_mode: &str,
    node_env: &str,
    host: Option<Arc<plugins::PluginHost>>,
    plugin_names: Vec<String>,
    rolldown: &tokio::runtime::Handle,
    store: bool,
) -> optimize::OptimizedDeps {
    let (include, exclude, entries) = oj_config::optimize_deps_lists(config);
    optimize::OptimizedDeps::prepare(
        root,
        tool_version(),
        optimize::OptimizeInput {
            no_discovery: config.optimize_deps.as_ref().and_then(|o| o.no_discovery),
            hold_until_crawl_end: config
                .optimize_deps
                .as_ref()
                .and_then(|o| o.hold_until_crawl_end),
            include,
            exclude,
            entries,
            build_inputs: oj_config::build_inputs(config),
            build_out_dir: oj_config::build_out_dir(config),
            dedupe: oj_config::environment_dedupe(config, "client"),
            alias: oj_config::resolve_alias(config, "client"),
            force: oj_config::optimize_deps_force(config),
            bundler_options: oj_config::optimize_deps_bundler_options(config),
            rolldown_options: config
                .optimize_deps
                .as_ref()
                .and_then(|o| o.rolldown_options.clone()),
            conditions: oj_config::resolve_conditions(config, "client"),
            main_fields: optimize::optimizer_main_fields(config),
            extensions: oj_config::resolve_extensions(config)
                .unwrap_or_else(oj_resolver::default_extensions),
            preserve_symlinks: oj_config::resolve_preserve_symlinks(config),
            mode: dev_mode.to_string(),
            node_env: node_env.to_string(),
            plugin_names,
            needs_interop: oj_config::optimize_deps_needs_interop(config),
            tsconfig_paths: tsconfig_paths(config),
            tsconfig_file: tsconfig_file(config),
        },
        host,
        rolldown,
        store,
    )
}

/// Plugin server events, the cache writer thread and the file watcher.
fn spawn_state_tasks(
    state: &Arc<ServerState>,
    mut write_rx: tokio::sync::mpsc::Receiver<(String, String, Arc<CachedModule>)>,
    watch_rx: std::sync::mpsc::Receiver<WatchMsg>,
    watch_ready: tokio::sync::watch::Sender<bool>,
) {
    if let Some(host) = &state.plugins {
        host.set_ws_sender(state.reload_tx.clone());
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
        host.set_server_events_sender(ev_tx);
        let st = Arc::clone(state);
        tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                handle_plugin_server_event(&st, &ev).await;
            }
        });
        let (rpc_tx, mut rpc_rx) = tokio::sync::mpsc::unbounded_channel();
        host.set_rpc_request_sender(rpc_tx);
        let st = Arc::clone(state);
        tokio::spawn(async move {
            while let Some(rpc) = rpc_rx.recv().await {
                let st = Arc::clone(&st);
                tokio::spawn(async move {
                    let result = answer_host_rpc(&st, &rpc).await;
                    if let Some(host) = &st.plugins {
                        host.rpc_reply(rpc.id, result);
                    }
                });
            }
        });
    }
    if let Some(host) = &state.plugins {
        host.set_trace_reads(state.persistent_cache);
    }
    // The shared modules directory's budget, once per boot and off its
    // path: stale temp files of killed processes, then the oldest entries
    // past the budget.
    if state.persistent_cache {
        let st = Arc::clone(state);
        std::thread::spawn(move || st.cache.prune_shared(oj_cache::SHARED_MODULES_MAX_BYTES));
    }
    // Without the store nothing is ever sent (`store_module` checks first):
    // no writer thread, and the channel's sender simply outlives it.
    if state.persistent_cache {
        let state = Arc::clone(state);
        std::thread::spawn(move || {
            while let Some((key, url, module)) = write_rx.blocking_recv() {
                // Disk gets the worktree-independent form (ws:/mono:
                // relative metadata paths); memory keeps the absolute one.
                let stored = module.relocated_for_store(&state.root, &state.workspace_root_dir);
                // Debug info may name a checkout where the metadata does not (a
                // file the compiler named by its real path): such an entry is
                // this checkout's alone.
                if names_checkout(&stored, &[&state.root, &state.workspace_root_dir]) {
                    state.cache.put_local(&key, &stored);
                } else {
                    state.cache.put(&key, &stored);
                    // Push relocatable entries to the remote substituter
                    // (queued, never blocking this thread on the network).
                    if let Some(remote) = &state.remote_store {
                        if stored.is_relocatable() {
                            remote.push_module(&key, &stored, &url);
                        }
                    }
                }
                state
                    .pending_writes
                    .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            }
        });
    }
    spawn_watcher(Arc::clone(state), watch_rx, watch_ready);
}

/// The plugin host's async reverse RPC: `htmlStyle(id, code)` compiles an
/// inline style of a page the host is transforming.
async fn answer_host_rpc(
    state: &Arc<ServerState>,
    rpc: &plugins::HostRpc,
) -> Result<serde_json::Value, String> {
    let arg = |i: usize| rpc.args.get(i).and_then(|v| v.as_str()).unwrap_or("");
    match rpc.method.as_str() {
        "htmlStyle" => css_serve::compile_html_style(state, arg(0), arg(1).to_string())
            .await
            .map(serde_json::Value::String),
        // Settles once the dependency scan knows the deps (Vite's
        // `depsOptimizer.scanProcessing`).
        "depScan" => {
            state.optimized.ready().await;
            Ok(serde_json::Value::Bool(true))
        }
        other => Err(format!("unknown host rpc: {other}")),
    }
}

/// `server.warmup`: precompile the client files.
fn spawn_warmup(state: &Arc<ServerState>, config: &oj_config::OjConfig) {
    let (client_files, ssr_files) = oj_config::server_warmup_files(config);
    if client_files.is_empty() && ssr_files.is_empty() {
        return;
    }
    let state = Arc::clone(state);
    tokio::spawn(async move {
        for file in warmup_paths(&state.root, &client_files) {
            let url = url_of(&state.root, &file);
            if let Err(error) = ensure_module(&state, &file, &url).await {
                eprintln!("oj: warmup {url}: {error}");
            }
        }
        // SSR dev compiles are not cached (each /@ssr-module re-transforms); the
        // durable warm-up is spawning the SSR plugin host off the first request.
        if !ssr_files.is_empty() {
            if let Some(host) = ssr_plugin_host(&state).await {
                let _ = host.build_hook_plan().await;
            }
        }
    });
}

fn build_router(
    state: Arc<ServerState>,
    server_cfg: &oj_config::ServerConfig,
    hmr_ws_path: &str,
) -> (
    Router,
    RouteHookSlot,
    Arc<Vec<(header::HeaderName, header::HeaderValue)>>,
) {
    let mut app =
        Router::new()
            .route("/@oj/client.js", get(serve_client_js))
            .route(
                "/@vite/env",
                get(|State(state): State<Arc<ServerState>>| async move {
                    js(state.vite_env_js.clone())
                }),
            )
            .route(
                "/@oj/refresh-runtime.js",
                get(|State(state): State<Arc<ServerState>>| async move {
                    js(state.oj_paths.refresh_runtime_js.clone())
                }),
            )
            .route(
                "/@react-refresh",
                get(|State(state): State<Arc<ServerState>>| async move {
                    js(state.oj_paths.react_refresh_js.clone())
                }),
            )
            .route(
                "/@vite/client",
                get(|State(state): State<Arc<ServerState>>| async move {
                    // Vite's `send` answers its client `no-cache`.
                    (
                        [(header::CACHE_CONTROL, "no-cache")],
                        js(state.oj_paths.vite_client_js.clone()),
                    )
                }),
            )
            .route(
                "/@oj/refresh-preamble.js",
                get(|State(state): State<Arc<ServerState>>| async move {
                    js(state.oj_paths.refresh_preamble_js.clone())
                }),
            )
            .route("/@oj/routes.js", get(serve_oj_routes))
            .route(runtime_env::MODULE_PATH, get(runtime_env::serve_env_module))
            .route(
                runtime_env::CONTROL_PATH,
                get(runtime_env::serve_env_control).post(runtime_env::serve_env_control),
            )
            // `--debug mem`: force a full V8 collection in every live engine so memory
            // probes measure retained heap (issue #202). 404 unless enabled.
            .route("/@oj/debug/gc", get(debug_gc))
            .route("/@oj/debug/mem", get(debug_mem_stats))
            .route("/@oj/diagnostics", get(serve_diagnostics))
            .route(
                "/@oj/typecheck",
                get(typecheck::serve_typecheck).post(typecheck::serve_typecheck),
            )
            .route("/@oj/server-fn.js", get(|| async { js(SERVER_FN_JS) }))
            .route(
                "/@oj/lingui-macro-shim.js",
                get(|| async { js(LINGUI_MACRO_SHIM_JS) }),
            )
            .route("/@ssr-resolve", get(ssr_resolve))
            .route("/@ssr-module", get(ssr_module))
            .route(HMR_WS_PATH, get(ws_upgrade))
            .route(HMR_FLUSH_PATH, post(hmr_flush))
            .route(HMR_GATE_PATH, get(hmr_gate_status))
            .route_layer(axum::middleware::from_fn_with_state(
                Arc::clone(&state),
                page_navigation_middleware,
            ))
            .fallback(serve_fallback);
    // `server.hmr.path`: the client dials this path instead of /__ws (Vite
    // serves its socket at base + hmr.path).
    if hmr_ws_path != HMR_WS_PATH && hmr_ws_path != "/" && !hmr_ws_path.starts_with("/@oj/") {
        app = app.route(hmr_ws_path, get(ws_upgrade));
    }
    // The base strip must run before route matching. A layer runs after its
    // router picked a route, so it sits on an outer router whose only route is
    // the inner one, which then matches the stripped path.
    if let Some(base) = state.base.clone() {
        let routes = app.with_state(Arc::clone(&state));
        app = Router::new()
            .fallback_service(routes)
            .layer(axum::middleware::from_fn_with_state(
                Arc::<str>::from(base),
                base_middleware,
            ));
    }
    // Layer order is reversed at request time (last added runs first). Vite's
    // sequence is cors, host validation, proxy: proxied requests bypass neither gate.
    if !state.proxy.is_empty() {
        app = app.layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state),
            proxy_middleware,
        ));
    }
    app = app.layer(axum::middleware::from_fn_with_state(
        Arc::clone(&state),
        vite_hmr_upgrade,
    ));
    let extra_headers: Vec<(header::HeaderName, header::HeaderValue)> = server_cfg
        .headers
        .as_ref()
        .map(|h| {
            h.iter()
                .filter_map(|(k, v)| Some((k.parse().ok()?, v.parse().ok()?)))
                .collect()
        })
        .unwrap_or_default();
    let extra_headers = Arc::new(extra_headers);
    if !extra_headers.is_empty() {
        app = app.layer(axum::middleware::from_fn_with_state(
            Arc::clone(&extra_headers),
            apply_dev_headers,
        ));
    }
    // A server built on this one answers here: after cors and the host
    // check, as every Vite middleware runs after those two (a framework's
    // SSR handler included), and outside `server.headers`, which Vite sets
    // on the files it serves itself, not on a framework's responses.
    let route_hook = RouteHookSlot::default();
    app = app.layer(axum::middleware::from_fn_with_state(
        Arc::clone(&route_hook),
        route_hook_middleware,
    ));
    if !state.host_policy.allow_all {
        app = app.layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state),
            host_check_middleware,
        ));
    }
    if let Some(cors) = CorsPolicy::from_config(server_cfg.cors.as_ref()) {
        app = app.layer(axum::middleware::from_fn_with_state(
            Arc::new(cors),
            cors_middleware,
        ));
    }
    (app.with_state(state), route_hook, extra_headers)
}

/// Load the serve config and adopt the vite.config's values.
fn load_dev_config(
    root: &Path,
    config_file: Option<&Path>,
    dev_mode: &str,
) -> anyhow::Result<oj_config::OjConfig> {
    oj_env::check_mode(dev_mode).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut config =
        oj_config::load_with(root, "serve", dev_mode).map_err(|e| anyhow::anyhow!("{e}"))?;
    plugins::adopt_vite_config_values(&mut config, root, config_file, "serve", dev_mode)
        .map_err(|e| anyhow::anyhow!(e))?;
    boot_phase("vite config values adopted");
    Ok(config)
}

impl DevServer {
    pub async fn run(self) -> anyhow::Result<()> {
        // Vite installs its SIGTERM listener inside createServer, before
        // configureServer hooks can spawn anything; installing ours after
        // boot left every mid-boot signal killing oj with children stranded.
        let host_slot: Arc<std::sync::OnceLock<Arc<PluginHost>>> = Arc::default();
        tokio::spawn(close_plugins_on_shutdown(host_slot.clone()));
        let built = self.build_app().await?;
        let (listener, port) = built.bind_listener().await?;
        println!("  {} dev server", oj_brand());
        println!("  root: {}", built.root.display());
        let url = format!(
            "{}://localhost:{}/",
            tls::url_scheme(built.https.as_ref()),
            port
        );
        println!("  {}", link(&url, &cell(&url)));
        if !built.proxy_prefixes.is_empty() {
            println!("  proxy: {}", built.proxy_prefixes.join(", "));
        }
        println!("  ready in {:?}", built.started.elapsed());
        if let Some(host) = built.plugin_host.clone() {
            let _ = host_slot.set(host);
        }
        if built.open {
            open_browser(&url);
        }
        let router = otel::traced(
            built.router.clone(),
            tls::url_scheme(built.https.as_ref()),
            built.base.as_deref(),
        );
        built.serve(listener, router).await?;
        Ok(())
    }

    fn dev_mode(&self) -> String {
        self.mode
            .clone()
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "development".to_string())
    }

    pub async fn build_app(self) -> anyhow::Result<BuiltApp> {
        self.build_app_with(|_| {}).await
    }

    /// [`DevServer::build_app`], handing `on_plugin_host` the plugin host the
    /// moment it is up (`None` when the app runs none), before the rest of the
    /// build: other environments open their containers on it meanwhile.
    pub async fn build_app_with(
        self,
        on_plugin_host: impl FnOnce(Option<Arc<PluginHost>>) + Send,
    ) -> anyhow::Result<BuiltApp> {
        let root = self
            .root
            .canonicalize()
            .with_context(|| format!("app root not found: {}", self.root.display()))?;

        // The CLI's --config, resolved against the app root; threaded to every
        // config read instead of parked in a global.
        let config_file: Option<PathBuf> = self.config.as_ref().map(|cfg| {
            if cfg.is_absolute() {
                cfg.clone()
            } else {
                root.join(cfg)
            }
        });

        boot_phase("build_app begin");
        prepare_engines(&root);
        let dev_mode = self.dev_mode();
        plugins::set_cli_inline(&root, cli_inline(self.port, self.host.as_deref()));
        let early = take_early_host(&root);
        let engine_registry = early
            .as_ref()
            .map(|e| e.registry.clone())
            .unwrap_or_default();
        let plugin_file = plugin_file(&root, config_file.as_deref());
        // The plugin host's engine boots and imports vite while the config is
        // extracted, instead of after: neither needs the other until the host's
        // payload, which the extracted values build.
        // Not when the last extraction found no plugin to host (the boot
        // then drops the host below, once the config confirms it).
        let prewarm = match early {
            Some(early) => early.prewarm,
            None => host_prewarm(&root, config_file.as_deref(), &dev_mode, &engine_registry),
        };
        let config = load_dev_config(&root, config_file.as_deref(), &dev_mode);
        plugins::withdraw_host_engine(&root);
        let config = config?;
        let has_proxy = config
            .server
            .as_ref()
            .and_then(|s| s.proxy.as_ref())
            .is_some_and(|p| !p.is_empty());
        // A function `build.assetsInlineLimit` (top-level or an environment's)
        // lives in the plugin host, which dev asks per file, so the host
        // stays even with no plugin to run.
        let build_cfg = config.build.as_ref();
        let inline_limit_fn = build_cfg
            .and_then(|b| b.assets_inline_limit_fn)
            .unwrap_or(false)
            || build_cfg
                .and_then(|b| b.assets_inline_limit_envs.as_ref())
                .and_then(|e| e.as_object())
                .is_some_and(|e| e.values().any(|v| v == "fn"));
        // Every plugin the config declares is one oj does natively (its
        // React plugin, say): no host, and the prewarmed engine goes.
        let (plugin_file, prewarm) = match plugin_file {
            Some(f)
                if f.format == PluginsFormat::Vite
                    && config.vite_active_plugins == Some(0)
                    && !has_proxy
                    && !inline_limit_fn =>
            {
                println!("  plugins: {} (none active; served natively)", f.label);
                (None, None)
            }
            other => (other, prewarm),
        };
        let plugin_file =
            plugin_file.or_else(|| has_proxy.then(|| empty_plugin_file(&root)).flatten());

        // Vite's resolveConfig refuses an `envPrefix` with an empty entry.
        let env_prefixes =
            oj_config::resolve_env_prefix(&config).map_err(|e| anyhow::anyhow!(e))?;
        // None for `envDir: false`: no `.env` file is read.
        let env_dir = oj_config::env_dir(&config, &root);
        let client_defines = ClientDefines {
            app: oj_env::AppEnv::resolve_in(
                oj_env::get(),
                env_dir.as_deref(),
                &dev_mode,
                env_prefixes.clone(),
                "development",
            ),
            config: &config,
        };
        let defines = client_defines.build(&[]);

        let server_cfg = config.server.clone().unwrap_or_default();
        let port = self.port.or(server_cfg.port).unwrap_or(5199);
        let strict_port = oj_config::server_strict_port(&config);
        let host = resolve_host(self.host.as_deref().or(server_cfg.host.as_deref()));
        let proxy: Vec<(String, oj_config::ProxyEntry)> = server_cfg
            .proxy
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let proxy_regex: Vec<Option<regex::Regex>> = proxy
            .iter()
            .map(|(ctx, _)| proxy_context_regex(ctx))
            .collect();

        // TanStack Start owns its module graph and SSR; oj runs the plugin host only
        // for configureServer middleware, in start mode so lifecycle hooks are tolerated.
        let is_start = is_tanstack_start_app(&root);
        let import_protection = is_start
            .then(|| import_protection::ImportProtection::for_dev(&root, &config))
            .flatten();
        let payload = plugin_host_payload(
            &root,
            &config,
            &server_cfg,
            &dev_mode,
            port,
            &cli_inline(self.port, self.host.as_deref()),
            plugin_file.as_ref().map_or(PluginsFormat::Oj, |f| f.format),
            is_start,
            import_protection.is_some(),
        );
        // Optimizer quarantine: a cold deps cache would run Vite's dep optimizer (rolldown,
        // process-scoped native retention) inside oj; pre-seed in a one-shot child so the
        // host finds the caches warm and never builds in-process (see preseed.rs). The
        // host starts alongside it: only building its environments waits for the seed.
        let boot_preseed = (plugin_file
            .as_ref()
            .is_some_and(|f| f.format == PluginsFormat::Vite)
            && oj_config::ssr_runner_backed(&config))
        .then(|| preseed::spawn_boot_preseed(&root, &dev_mode));
        // Before the host: a runner environment's boot-time imports (the
        // Cloudflare plugin's, from configureServer) compile StyleX through it.
        let stylex = stylex::plugin_for(&root, &config, "serve").map_err(|e| anyhow::anyhow!(e))?;
        boot_phase("plugin host spawning");
        // A realm the config already ran in without a run to take over is
        // no host's: a fresh engine then.
        let prewarm = prewarm.filter(|_| plugins::host_engine_reusable(&root, "serve", &dev_mode));
        let plugin_host = match &plugin_file {
            Some(file) => {
                spawn_plugin_host(
                    &root,
                    file,
                    &payload,
                    &engine_registry,
                    prewarm,
                    has_proxy || inline_limit_fn,
                    is_start,
                    boot_preseed,
                )
                .await?
            }
            None => None,
        };
        // Before the host is handed to anything that resolves through it.
        if let (Some(host), Some(import_protection)) = (&plugin_host, import_protection) {
            host.set_import_protection(import_protection);
        }
        boot_phase("plugin host ready");
        // Vite runs the configResolved hooks on the resolved config it then
        // serves from (resolveConfig), so their edits reach everything below.
        // A run the host took over read the values before them: read again.
        let reread = match &plugin_host {
            Some(host) => match host.resolved_values().await {
                Some(values) => plugins::store_resolved_values(&root, &values),
                // A host of its own resolve: what a kept run stored goes.
                None => {
                    plugins::forget_kept_run(&root);
                    false
                }
            },
            None => false,
        };
        let config = if reread {
            match load_dev_config(&root, config_file.as_deref(), &dev_mode) {
                Ok(config) => config,
                Err(e) => {
                    if let Some(host) = &plugin_host {
                        host.shutdown();
                    }
                    return Err(e);
                }
            }
        } else {
            config
        };
        let build_cfg = config.build.as_ref();
        let inline_limit_fn = build_cfg
            .and_then(|b| b.assets_inline_limit_fn)
            .unwrap_or(false)
            || build_cfg
                .and_then(|b| b.assets_inline_limit_envs.as_ref())
                .and_then(|e| e.as_object())
                .is_some_and(|e| e.values().any(|v| v == "fn"));
        // Vite's resolveConfig refuses an `envPrefix` with an empty entry.
        let env_prefixes =
            oj_config::resolve_env_prefix(&config).map_err(|e| anyhow::anyhow!(e))?;
        // None for `envDir: false`: no `.env` file is read.
        let env_dir = oj_config::env_dir(&config, &root);
        let client_defines = ClientDefines {
            app: oj_env::AppEnv::resolve_in(
                oj_env::get(),
                env_dir.as_deref(),
                &dev_mode,
                env_prefixes.clone(),
                "development",
            ),
            config: &config,
        };
        let mut defines = if reread {
            client_defines.build(&[])
        } else {
            defines
        };
        let server_cfg = config.server.clone().unwrap_or_default();
        let (port, strict_port, host, proxy, proxy_regex) = if reread {
            let proxy: Vec<(String, oj_config::ProxyEntry)> = server_cfg
                .proxy
                .clone()
                .unwrap_or_default()
                .into_iter()
                .collect();
            let proxy_regex: Vec<Option<regex::Regex>> = proxy
                .iter()
                .map(|(ctx, _)| proxy_context_regex(ctx))
                .collect();
            // These values were resolved under the command line's (Vite's
            // inline config): a hook that set the port or host afterwards
            // wins, as in Vite.
            (
                server_cfg.port.or(self.port).unwrap_or(5199),
                oj_config::server_strict_port(&config),
                resolve_host(server_cfg.host.as_deref().or(self.host.as_deref())),
                proxy,
                proxy_regex,
            )
        } else {
            (port, strict_port, host, proxy, proxy_regex)
        };
        on_plugin_host(plugin_host.clone());
        let plugin_names = match &plugin_host {
            Some(host) => host.plugin_names().await,
            None => Vec::new(),
        };
        let serve_info = match &plugin_host {
            Some(host) => host.serve_info().await,
            None => plugins::ServeInfo::default(),
        };
        let plugin_serve = Arc::new(PluginServe::from_info(&serve_info));
        if let Some(p) = plugin_serve.mw_port() {
            println!("  plugin middleware: forwarding unmatched requests to :{p}");
        } else if let Some(host) = &plugin_host {
            // No middleware port yet: the host's init may outlive the boot deadlines.
            // Activate on its late serve-info push; never degrade silently.
            spawn_late_plugin_serve(Arc::clone(&plugin_serve), Arc::clone(host));
        }
        let mut caps = PluginCaps::default();
        if let Some(host) = &plugin_host {
            if let Some(folded) = fold_plugin_defines(host, &client_defines).await {
                defines = folded;
            }
        }
        // Built once from the final client defines and never replaced; nothing
        // compiles before this point. `environments.ssr.define` layers over the
        // shared define for SSR compiles only (Vite's per-environment define).
        // The `%KEY%` map keeps the literals: a runtime key's value in force
        // is laid over it per page (`ServerState::html_env_now`).
        let installed = InstalledDefines::of(&defines);
        let runtime_env = self.runtime_env.clone().map(|cfg| {
            Arc::new(runtime_env::RuntimeEnv::new(
                cfg,
                &defines,
                dev_base(config.base.as_deref()).as_deref(),
            ))
        });
        if let Some(env) = &runtime_env {
            if let Some(carried) = &oj_env::get().knobs.runtime_env_set {
                env.restore_set(carried);
            }
            println!("  {}", env.banner());
        }
        let ssr_defines =
            oj_env::fold_env_keys_into_object(oj_config::environment_defines(&config, "ssr"));
        let import_meta_env = Arc::new(match &runtime_env {
            Some(env) => oj_compiler::ImportMetaEnv::with_runtime(
                defines,
                ssr_defines,
                env.compiler_defines(),
            ),
            None => oj_compiler::ImportMetaEnv::new(defines, ssr_defines),
        });
        let client_resolver = Arc::new(client_resolver(&root, &config));
        let ssr_resolver = Arc::new(ssr_resolver(&root, &config));
        if let Some(host) = &plugin_host {
            host.set_import_meta_env(Arc::clone(&import_meta_env));
            // Before buildStart, whose `this.resolve` already answers per environment.
            host.set_resolvers(plugins::EnvResolvers {
                root: root.clone(),
                config: Arc::new(config.clone()),
                client: Arc::clone(&client_resolver),
                production: client_defines.app.node_env() == "production",
                optimized_dep: Default::default(),
            });
            // Vite awaits the client buildStart while initing the server, after
            // config resolution, so the defines are final for any `this.load`.
            // A rejection fails startup rather than serving. A host kept only
            // for `server.proxy` has no plugins to start.
            if !is_start && host.plugin_count().await > 0 {
                if let Err(e) = host.build_start().await {
                    host.shutdown();
                    anyhow::bail!("plugin buildStart failed:\n{e}");
                }
            }
            caps = PluginCaps::probe(host).await;
        }
        // What a restart of this server boots from, checked before it replaces it.
        let restarter = Arc::new(watch::Restarter::new(
            root.clone(),
            config_file.clone(),
            dev_mode.clone(),
            is_start,
        ));
        // The ssr container the host's init opened, its
        // `environments.ssr.define` (and config()-hook deltas) layered over
        // the shared define for SSR compiles.
        let plugins_ssr = plugin_host
            .as_ref()
            .and_then(|host| host.environment("ssr"));
        if let Some(ssr) = &plugins_ssr {
            ssr.build_hook_plan().await;
            let ssr_defines = ssr.config_defines().await;
            if !ssr_defines.is_empty() {
                import_meta_env.merge_ssr(ssr_defines);
            }
            boot_phase("ssr environment open");
        }
        let ssr_pre_resolve_id_res = match &plugins_ssr {
            Some(ssr) => pre_resolve_filters(ssr, ssr.has_resolve_id().await).await,
            None => Some(Vec::new()),
        };

        let jsx = jsx_config_of(&config);
        let jsx_overrides = match &plugin_host {
            Some(host) => {
                resolve_jsx_overrides(host, &root, jsx.import_source.as_deref().unwrap_or("react"))
                    .await
            }
            None => std::collections::BTreeMap::new(),
        };

        let hmr_gate = hmr_gate_of(&server_cfg);
        let hmr = hmr_setup(&config, &server_cfg, hmr_gate.is_some());
        let app_type = config.app_type.clone().unwrap_or_else(|| "spa".to_string());
        if app_type != "spa" {
            println!("  appType: {app_type}");
        }
        let fs_strict = server_cfg.fs.as_ref().and_then(|f| f.strict) != Some(false);
        if !fs_strict {
            println!("  server.fs.strict: false (files outside the allow list are served)");
        }
        let watch_ignored = watch_ignored_patterns(
            &root,
            server_cfg
                .watch
                .as_ref()
                .and_then(|w| w.ignored.as_deref())
                .unwrap_or(&[]),
        );
        let open = server_cfg.open == Some(true);

        let started = Instant::now();
        let (reload_tx, _) = broadcast::channel::<String>(64);
        let (crawl_tx, crawl_rx) = tokio::sync::watch::channel(false);
        let (watch_tx, watch_rx) = std::sync::mpsc::channel::<WatchMsg>();
        let (write_tx, write_rx) =
            tokio::sync::mpsc::channel::<(String, String, Arc<CachedModule>)>(65536);
        let (watch_ready_tx, watch_ready) = tokio::sync::watch::channel(false);
        let public_dir = oj_config::public_dir(&config, &root);
        let css_resolve = oj_css::CssResolveConfig {
            root: root.clone(),
            public_dir: public_dir.clone().unwrap_or_default(),
            alias: oj_config::resolve_alias(&config, "client"),
            dedupe: oj_config::environment_dedupe(&config, "client"),
            // Dev lowers to build.cssTarget too (Vite's lightningcss options
            // are resolved once from it); dev output is never minified.
            targets: oj_config::build_css_targets(&config),
            minify: false,
            production: false,
            modules: css_modules_options(&config),
            lightning: css_lightning_options(&config),
        };
        if let Some(plugin) = &stylex {
            stylex::notify_clients(plugin, reload_tx.clone());
        }
        let mut asset_urls = assets_serve::DevAssetUrls::new(
            config.server.as_ref().and_then(|s| s.origin.as_deref()),
            config.base.as_deref(),
            config.build.as_ref().and_then(|b| b.assets_inline_limit),
        )
        .with_environments(
            config
                .build
                .as_ref()
                .and_then(|b| b.assets_inline_limit_envs.as_ref()),
            config
                .build
                .as_ref()
                .and_then(|b| b.assets_inline_limit_fn)
                .unwrap_or(false),
        );
        if let Some(host) = plugin_host.clone().filter(|_| inline_limit_fn) {
            asset_urls.decider = Some(assets_serve::InlineDecider(Arc::new(move |env, file| {
                let host = Arc::clone(&host);
                let (env, file) = (env.to_string(), file.to_path_buf());
                // Waits as long as the host takes, as Vite's call never fails.
                let answer =
                    block_on_host(async move { host.assets_inline_limit(&env, &file).await })?;
                Ok(match answer {
                    Ok(inline) => assets_serve::InlineRule::Decide(inline),
                    Err(limit) => assets_serve::InlineRule::Limit(limit),
                })
            })));
        }
        let state = Arc::new(ServerState {
            engine_registry: engine_registry.clone(),
            root: root.clone(),
            remote_store: store_remote::RemoteStore::from_env(),
            workspace_root_dir: rewrite::workspace_of(&root),
            public_dir,
            vite_deps_prefix: optimize::vite_deps_url_prefix(
                &root,
                &oj_config::cache_dir(&config, &root),
            ),
            reload_tx: reload_tx.clone(),
            graph: Mutex::new(ModuleGraph::new()),
            require_resolver: Arc::new(client_resolver.require_variant()),
            resolver: client_resolver,
            ssr_resolver,
            ssr_external_resolver: Arc::new(ssr_external_resolver(&root, &config)),
            ssr_aliases: oj_config::resolve_alias(&config, "ssr"),
            persistent_cache: self.store,
            verify_hits: self.store && self.verify,
            verification: Mutex::new(store_verify::Verification::default()),
            pending_writes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            config_file: config_file.clone(),
            cache: if !self.store {
                // Nothing is read from or written to it: no salt to compute
                // (the config graph, every tsconfig, the lockfile by content).
                PersistentCache::new(oj_cache::cache_root(&root), tool_version())
            } else {
                PersistentCache::new(oj_cache::cache_root(&root), tool_version())
                    // Relocatable entries go to the shared per-user store, where
                    // worktree B hits what worktree A compiled; pinned entries
                    // (/@fs imports and friends) stay in this app's cache.
                    .with_shared(oj_cache::store::store_root().map(|s| s.join("modules")))
                    .with_salt_extra(&installed.digest)
                    // Everything else that shapes compiled output: the plugin
                    // chain and its options (config graph, lockfile epoch), the
                    // resolver config, tsconfig paths. A config edit is a clean
                    // miss, never a stale hit.
                    .with_salt_extra(&module_cache_config_salt(
                        &root,
                        &client_settings(&config),
                        plugins::vite_config_file(&root, config_file.as_deref()).as_deref(),
                    ))
                    // A cached compile embeds the JSX runtime import; a changed
                    // importSource/runtime must not serve the old module.
                    .with_salt_extra(&format!("jsx={jsx:?}"))
                    // A cached module embeds its asset URLs (origin, base,
                    // inlined svgs).
                    .with_salt_extra(&format!(
                        "asset-urls={:?}:{:?}:{:?}",
                        config.server.as_ref().and_then(|s| s.origin.as_deref()),
                        config.base,
                        config.build.as_ref().map(|b| (
                            b.assets_inline_limit,
                            b.assets_inline_limit_envs.as_ref(),
                            b.assets_inline_limit_fn,
                        )),
                    ))
            },
            cache_writes: write_tx,
            plugins_use_module_parsed: caps.use_module_parsed,
            collector_plugins: caps.collects_from_transforms,
            parsed_fired: Mutex::new(std::collections::HashSet::new()),
            restored_bases: Mutex::new(std::collections::HashSet::new()),
            memory: Mutex::new(MemoryCache::new(memory_cache_budget())),
            mtime_keys: Mutex::new(HashMap::new()),
            content: Arc::default(),
            hmr_ping_ms: Arc::new(std::sync::atomic::AtomicU64::new(hmr::ping_millis(
                hmr_ping(oj_env::get().knobs.hmr_ping_ms),
            ))),
            compile_locks: Mutex::new(HashMap::new()),
            crawl_done: crawl_rx,
            tailwind: tokio::sync::OnceCell::new(),
            preprocess: tokio::sync::OnceCell::new(),
            svelte: tokio::sync::OnceCell::new(),
            tailwind_urls: Mutex::new(std::collections::HashSet::new()),
            css_post: Mutex::new(HashMap::new()),
            post_watch: Mutex::new(HashMap::new()),
            watch_edges: Mutex::new(WatchEdges::default()),
            tailwind_sheets: Default::default(),
            has_postcss: has_postcss_config(&root),
            scss_additional_data: oj_config::css_additional_data(&config, "scss"),
            sass_additional_data: oj_config::css_additional_data(&config, "sass"),
            css_config: config.css.clone(),
            asset_urls: asset_urls.clone(),
            vite_env_js: assets_serve::vite_env_module(
                &config,
                &import_meta_env
                    .client_defines()
                    .into_iter()
                    .find_map(|(k, v)| (k == "import.meta.env").then_some(v))
                    .unwrap_or_else(|| "{}".to_string()),
            ),
            ssr_builtins: ssr::Builtin::ssr_list(&config),
            alias_finds: oj_config::top_level_alias(&config)
                .into_iter()
                .map(|(find, _)| find)
                .collect(),
            aliases: oj_config::top_level_alias(&config),
            ssr_externals: oj_config::SsrExternals {
                target: None,
                ..oj_config::ssr_externals(&config)
            },
            glob_alias: Arc::from(css_resolve.alias.clone()),
            css_resolve,
            csp_nonce: oj_config::html_csp_nonce(&config),
            fs_allow: Arc::new(Mutex::new(fs_allow_list(&root, &server_cfg))),
            ssr_imports: Mutex::default(),
            fs_strict,
            fs_deny: compile_fs_deny(&oj_config::server_fs_deny(&config)),
            dir_cache: Arc::new(Mutex::new(DirCache::new())),
            preload_snapshot: load_graph_snapshot(&root),
            proxy,
            proxy_regex,
            http: plugin_mw::browser_hop_client(false),
            http_insecure: std::sync::OnceLock::new(),
            proxy_tls: [std::sync::OnceLock::new(), std::sync::OnceLock::new()],
            virtual_ids: Arc::new(
                config
                    .virtual_modules
                    .iter()
                    .flat_map(|m| m.keys().cloned())
                    .collect(),
            ),
            cjs_dep_memo: Mutex::new(HashMap::new()),
            importer_formats: plugin_routes::ImporterFormats::new(
                config
                    .legacy
                    .as_ref()
                    .and_then(|l| l.inconsistent_cjs_interop)
                    == Some(true),
            ),
            canon_memo: Mutex::new(std::collections::HashMap::new()),
            virtual_modules: config.virtual_modules.clone().unwrap_or_default(),
            jsx_overrides,
            jsx,
            stylex,
            stylex_css: Mutex::new(None),
            import_meta_env,
            runtime_env,
            host_policy: HostPolicy::from_config(&server_cfg, self.host.as_deref()),
            hmr_gate,
            gate_flush_tx: broadcast::channel::<()>(16).0,
            started_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            hmr_enabled: hmr.enabled,
            restart_files: restart_files(
                &root,
                env_dir.as_deref(),
                &dev_mode,
                config_file.as_deref(),
            ),
            restarter: Arc::clone(&restarter),
            plugins: plugin_host.clone(),
            plugin_serve: Arc::clone(&plugin_serve),
            plugins_ssr,
            ssr_modules: Mutex::default(),
            watch_tx: watch_tx.clone(),
            watch_feed: WatchFeed::default(),
            typecheck: if self.typecheck {
                typecheck::Typecheck::start(&root)
            } else {
                None
            },
            plugins_have_transform: caps.have_transform,
            plugins_have_load: caps.have_load,
            plugins_have_resolve_id: caps.have_resolve_id,
            pre_resolve_id_res: caps.pre_resolve_id_res,
            ssr_pre_resolve_id_res,
            resolver_answers: Mutex::default(),
            dep_transform_res: caps.dep_transform_res,
            dep_load_res: caps.dep_load_res,
            resolve_id_res: caps.resolve_id_res,
            plugins_have_transform_index_html: caps.have_transform_index_html,
            html_proxy: Default::default(),
            env_prefixes,
            html_env: installed.html_env,
            rt: tokio::runtime::Handle::current(),
            base: dev_base(config.base.as_deref()),
            buffered_frame: Mutex::new(None),
            resolve_failed: Mutex::new(std::collections::HashSet::new()),
            client_js_etag: format!(
                "\"{}\"",
                &blake3::hash(hmr.client_js.as_bytes()).to_hex()[..16]
            ),
            client_js: Bytes::from(hmr.client_js),
            oj_paths: OjPublicPaths::new(dev_base(config.base.as_deref()).as_deref()),
            glob_importers: Mutex::new(HashMap::new()),
            app_type,
            watch_ignored,
            ws_token: hmr.ws_token,
            ws_token_check: hmr.ws_token_check,
            optimized: Arc::new(optimized_deps(
                &root,
                &config,
                &dev_mode,
                client_defines.app.node_env(),
                plugin_host.clone(),
                plugin_names,
                &self.rolldown,
                self.store,
            )),
            optimize_view: {
                let (_include, exclude, _entries) = oj_config::optimize_deps_lists(&config);
                Arc::new(optimize::OptimizeView::new(
                    exclude,
                    oj_config::optimize_deps_needs_interop(&config),
                ))
            },
        });
        if state.persistent_cache && state.collector_plugins {
            println!("oj: store: a plugin collects state from transforms; app modules compile each session, dependencies serve from the store");
        }
        spawn_state_tasks(&state, write_rx, watch_rx, watch_ready_tx);
        // A dep re-optimization that changed previously served chunks (or
        // whose batch failed) commits a new map: drop every compiled module
        // (their rewrites carry the old URLs) and reload the page, Vite's
        // "optimized dependencies changed. reloading". A commit that left
        // served chunks byte-identical never reaches here.
        state.optimized.set_crawl_end(state.crawl_done.clone());
        if let Some(host) = &state.plugins {
            let weak = Arc::downgrade(&state);
            // vite:resolve's tryOptimizedResolve, then finalizeBareSpecifier.
            host.set_optimized_dep(Box::new(move |source, dir, resolved| {
                use plugins::OptimizedAnswer;
                let Some(state) = weak.upgrade() else {
                    return OptimizedAnswer::File;
                };
                if !is_bare_specifier(source) {
                    return OptimizedAnswer::File;
                }
                if state.optimized.scan_pending() {
                    return OptimizedAnswer::ScanPending;
                }
                if let Some(id) = optimized_dep_id(&state, source) {
                    return OptimizedAnswer::Id(id);
                }
                // A missed dep is registered and answers with its future
                // bundle; one that skips optimization is versioned.
                if may_register_import(&state, dir, source) {
                    if let Some(meta) = register_missing_import(&state, source, resolved) {
                        return OptimizedAnswer::Id(dep_id_of(&state, &meta));
                    }
                } else if is_optimizable_dep_file(resolved) && !source.contains('?') {
                    let version = state.optimized.browser_version();
                    if !version.is_empty() {
                        return OptimizedAnswer::Id(format!("{}?v={version}", resolved.display()));
                    }
                }
                state
                    .resolver_answers
                    .lock()
                    .unwrap()
                    .entry(source.to_string())
                    .or_default()
                    .insert(resolved.display().to_string());
                OptimizedAnswer::File
            }));
        }
        {
            let weak = Arc::downgrade(&state);
            state.optimized.set_on_commit(Box::new(move |newly| {
                let Some(state) = weak.upgrade() else { return };
                state.mtime_keys.lock().unwrap().clear();
                state.memory.lock().unwrap().clear();
                if newly.is_empty() {
                    println!("oj: optimized dependencies changed; reloading");
                } else {
                    println!(
                        "oj: new dependencies optimized: {}; reloading",
                        newly.join(", ")
                    );
                }
                hmr::send_or_buffer(
                    &state,
                    full_reload_frame("optimized dependencies changed", None, None),
                );
            }));
        }
        if let Some(typecheck) = &state.typecheck {
            typecheck.follow(&state.watch_feed);
        }
        spawn_warmup(&state, &config);
        if self.lazy {
            // Lazy mode (Vite's default): compile on demand. Mark the crawl "done" so
            // preload injection and chunk assembly never block on a crawl that will not run.
            let _ = crawl_tx.send(true);
        } else {
            spawn_crawl(Arc::clone(&state), crawl_tx);
        }

        let proxy_prefixes: Vec<String> = state.proxy.iter().map(|(p, _)| p.clone()).collect();
        let content = Arc::clone(&state.content);
        let hmr_ping_ms = Arc::clone(&state.hmr_ping_ms);
        let hmr_gate = state.hmr_gate.as_ref().map(|_| HmrGateHandle {
            state: Arc::clone(&state),
        });
        let ssr = SsrBridge {
            state: Arc::clone(&state),
        };
        let watch_feed = state.watch_feed.clone();
        let typecheck = state.typecheck.clone();
        let base = state.base.clone();
        let verify_state = Arc::clone(&state);
        let (router, route_hook, dev_headers) = build_router(state, &server_cfg, &hmr.ws_path);
        Ok(BuiltApp {
            state: verify_state,
            router,
            route_hook,
            dev_headers,
            host,
            port,
            strict_port,
            proxy_prefixes,
            plugin_serve,
            restarter,
            root,
            started,
            reload_tx,
            plugin_host,
            open,
            https: server_cfg.https.clone(),
            base,
            hmr_gate,
            content,
            hmr_ping_ms,
            ssr,
            watch_feed,
            watch_tx,
            watch_ready,
            typecheck,
        })
    }
}

pub fn warmup_paths(root: &Path, patterns: &[String]) -> Vec<PathBuf> {
    // Patterns are root-relative (Vite's warmup semantics). Exclusions match the
    // ROOT-RELATIVE walked path, so './' spellings never split positive vs negative.
    let normalize = |p: &str| p.trim_start_matches("./").to_string();
    let mut files = std::collections::BTreeSet::new();
    let mut excluded = Vec::new();
    for pattern in patterns {
        let (negative, pattern) = pattern
            .strip_prefix('!')
            .map(|p| (true, p))
            .unwrap_or((false, pattern.as_str()));
        let pattern = normalize(pattern);
        if negative {
            if let Ok(pattern) = glob::Pattern::new(&pattern) {
                excluded.push(pattern);
            }
        } else {
            let walk = format!(
                "{}/{}",
                glob::Pattern::escape(&root.to_string_lossy()),
                pattern
            );
            if let Ok(matches) = glob::glob(&walk) {
                files.extend(matches.flatten().filter(|file| file.is_file()));
            }
        }
    }
    files
        .into_iter()
        .filter(|file| {
            let rel = file.strip_prefix(root).unwrap_or(file);
            !excluded.iter().any(|p| p.matches_path(rel))
        })
        .collect()
}

/// Vite parity: close runs the dev server's `close()` (which plugins wrap to dispose
/// runtimes they started), then `buildEnd` and `closeBundle`. oj has no graceful drain,
/// so these run on the signal (bounded), plugin-spawned children are killed, and the
/// process exits with the shell's code.
/// Every serving path needs this handler: exiting on a bare signal instead strands
/// plugin children (miniflare's workerd) as pid-1 orphans on supervisor restarts.
/// The host arrives through a slot so callers can install the handler before
/// boot; a signal that lands first still sweeps children, skipping the hooks.
pub async fn close_plugins_on_shutdown(host: Arc<std::sync::OnceLock<Arc<PluginHost>>>) {
    // Held until exit: Deno kills oj for a signal no Deno handler prevents (e.g. signal-exit's re-raise).
    #[cfg(unix)]
    let (code, _held) = match (
        deno_signals::signal_stream(libc::SIGINT),
        deno_signals::signal_stream(libc::SIGTERM),
        deno_signals::signal_stream(libc::SIGHUP),
    ) {
        (Ok(mut int), Ok(mut term), Ok(mut hup)) => {
            // SIGHUP too: own-group children don't share the terminal's session.
            let code = tokio::select! {
                _ = int.recv() => 130,
                _ = term.recv() => 143,
                _ = hup.recv() => 129,
            };
            (code, Some((int, term, hup)))
        }
        _ => {
            let _ = tokio::signal::ctrl_c().await;
            (130, None)
        }
    };
    #[cfg(not(unix))]
    let code = {
        let _ = tokio::signal::ctrl_c().await;
        130
    };
    // From here the sweep below kills every child, a restart check's engine
    // job included: a check failing now failed because the server is stopping.
    watch::note_shutting_down();
    // A signal during boot finds no host yet: skip the hooks, still sweep.
    if let Some(host) = host.get() {
        if tokio::time::timeout(Duration::from_secs(5), close_plugins(host))
            .await
            .is_err()
        {
            eprintln!("oj: plugin close on shutdown timed out after 5s; killing plugin children");
        }
    }
    // Own-group children no longer sit in the terminal's foreground group, so
    // the signal that ends oj never reaches them; forward it.
    child_groups::kill_all();
    otel::shutdown();
    std::process::exit(code);
}

/// Vite's server.close() for the plugins: the dev server's close, then
/// buildEnd and closeBundle. Failures are reported, never fatal.
pub async fn close_plugins(host: &PluginHost) {
    if let Err(e) = host.close_dev_server().await {
        eprintln!("oj: dev server close on shutdown failed: {e}");
    }
    // Vite closes every environment's container at once (allSettled):
    // buildEnd by buildStart's rule (the ssr one only for the plugins that
    // start per environment), then closeBundle for all, handed buildEnd's error.
    let ssr = host.environment("ssr");
    tokio::join!(
        close_environment("client", Some(host)),
        close_environment("ssr", ssr.as_deref())
    );
}

async fn close_environment(env: &str, container: Option<&PluginHost>) {
    if let Some(container) = container {
        if let Err(e) = container.close_environment().await {
            eprintln!("oj: plugin close ({env}) failed: {e}");
        }
    }
}

pub fn resolve_host(host: Option<&str>) -> std::net::IpAddr {
    match host {
        Some("true") | Some("0.0.0.0") | Some("::") | Some("[::]") => [0, 0, 0, 0].into(),
        Some("localhost") | None => [127, 0, 0, 1].into(),
        Some(h) => h.parse().unwrap_or([127, 0, 0, 1].into()),
    }
}

async fn serve_oj_routes(State(state): State<Arc<ServerState>>) -> Response {
    let root = state.root.clone();
    let resolver = Arc::clone(&state.resolver);
    let fs_allow = Arc::clone(&state.fs_allow);
    let dir_cache = Arc::clone(&state.dir_cache);
    let synthetic = root.join("oj-routes.tsx");
    let compile_opts = dev_compile_opts(&state);
    let public_dir = state.public_dir.clone();
    let compiled = tokio::task::spawn_blocking(move || {
        let dir = root.clone();
        let mut rewrite = |s: &str| {
            rewrite_specifier(
                &root,
                public_dir.as_deref(),
                crate::rewrite::Importer::dir(&dir),
                &resolver,
                &fs_allow,
                &dir_cache,
                s,
                true,
            )
        };
        oj_compiler::compile_module(&synthetic, OJ_ROUTES_JS, &compile_opts, Some(&mut rewrite))
            .map(|o| o.code_with_inline_map())
            .map_err(|e| format!("{e}"))
    })
    .await;
    match compiled {
        Ok(Ok(code)) => (
            [
                (header::CONTENT_TYPE, "text/javascript"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            code,
        )
            .into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("oj: routes manifest: {e}"),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("compile task failed: {e}"),
        )
            .into_response(),
    }
}

fn dev_compile_opts(state: &ServerState) -> oj_compiler::CompileOptions {
    let mut opts = oj_compiler::CompileOptions::dev();
    opts.jsx = state.jsx.clone();
    opts.env = Some(Arc::clone(&state.import_meta_env));
    opts.root = Some(state.root.clone());
    opts.alias = Arc::clone(&state.glob_alias);
    // With `resolve.tsconfigPaths`, Vite's resolve plugin maps a glob through
    // the importer's tsconfig `paths` after the aliases.
    let resolver = Arc::clone(&state.resolver);
    opts.glob_paths = Some(oj_compiler::GlobPaths(Arc::new(
        move |importer, pattern| resolver.glob_mapped(importer, pattern),
    )));
    opts.stylex = state.stylex.clone();
    opts
}

/// The compiler's JSX settings for a config (`oxc.jsx` / `esbuild.jsx*`).
pub fn jsx_config_of(config: &oj_config::OjConfig) -> oj_compiler::JsxConfig {
    let s = oj_config::jsx_settings(config);
    oj_compiler::JsxConfig {
        runtime: s.runtime,
        import_source: s.import_source,
        pragma: s.pragma,
        pragma_frag: s.pragma_frag,
    }
}

async fn resolve_jsx_overrides(
    host: &PluginHost,
    root: &Path,
    import_source: &str,
) -> std::collections::BTreeMap<String, String> {
    let mut overrides = std::collections::BTreeMap::new();
    let importer = root.join("index.html");
    let importer = importer.to_string_lossy();
    for spec in [
        format!("{import_source}/jsx-dev-runtime"),
        format!("{import_source}/jsx-runtime"),
    ] {
        if let Ok(Some(id)) = host.resolve_id(&spec, &importer).await {
            if id != spec {
                overrides.insert(spec, id);
            }
        }
    }
    overrides
}

#[cfg(test)]
mod adapter_tests;
#[cfg(test)]
mod tests;
