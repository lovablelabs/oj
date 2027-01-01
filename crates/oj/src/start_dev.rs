// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{
        ws::{Message, WebSocket},
        FromRequestParts, Request, State, WebSocketUpgrade,
    },
    http::{header, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use futures_util::SinkExt;
use oj_cache::start_codegen::{Held, InputSnapshot};
use oj_server::needs_css_compile;
use oj_server::{hmr_ping, send_within, silent_deadline};
use tokio::sync::broadcast;

use crate::start_chunks::{respond, Chunk, ServedBundles};
use crate::start_host::{StartEngine, StartRequest, StartResponse};

struct StartState {
    /// The dev server's restarts, checked before they replace it.
    restarter: Arc<oj_server::Restarter>,
    /// The scripts' env (see `script_env`), resolved once at boot for the
    /// watch-reload codegen and rebundles.
    script_env: Arc<[(String, String)]>,
    /// How the dev server's route tree generations have gone.
    route_tree: Arc<DevRouteTree>,
    /// Where the app's Start keeps its routes and generated route tree.
    routes: RoutePaths,
    /// The session's client bundler, shared by the boot bundle and rebundles.
    bundler: Arc<ClientBundler>,
    proxy_prefixes: Vec<String>,
    /// Vite's `base` without its trailing slash; empty at the root.
    base: String,
    /// Live plugin-middleware state, shared with oj_server: the middleware port
    /// and whether worker environments serve the documents. A slow plugin host
    /// (many plugins, Miniflare) activates it after boot, so every read goes
    /// through it per request instead of a boot-time snapshot.
    plugin_serve: Arc<oj_server::PluginServe>,
    /// The in-process Start runner (the embedded engine + module host).
    engine: Arc<StartEngine>,
    /// Loopback port for the plugin middleware's `x-oj-forward-to` pipe: a
    /// tiny HTTP shim that calls the engine, standing in for the node
    /// runner's loopback server.
    loopback_port: u16,
    /// Content hashes of the regen outputs as last pushed to the worker
    /// environments. Tracked in state (not per-run before/after snapshots):
    /// the framework's own router-generator plugin in the plugin host also
    /// rewrites the route tree on watchChange, and racing it per run would
    /// randomly hide a change it wrote first.
    /// The dev server's content index; the regen outputs' `Pushed` baseline
    /// is what the worker environments last saw.
    content: Arc<oj_server::ContentIndex>,
    /// The client bundle the pages load, and the ones before it whose chunks
    /// a page still open on an older entry imports (see [`ServedBundles`]).
    bundle: std::sync::RwLock<ServedBundles>,
    /// Gzip bodies of the live client chunks, by content hash.
    gzip: crate::start_chunks::GzipCache,
    live_reload: PathBuf,
    /// `server.hmr.overlay` (default true), filled into the live-reload client.
    hmr_overlay: bool,
    /// Vite's `html.cspNonce`: the nonce the live-reload client's tag carries
    /// when the document's own tags name none (see [`inject_reload_client`]),
    /// as the tags Vite injects into a page carry it.
    csp_nonce: Option<String>,
    /// How often a page socket sends [`PING_FRAME`] (`OJ_HMR_PING_MS`); none
    /// turns the keepalive and the client's watchdog off.
    hmr_ping: Option<Duration>,
    workspace_root: PathBuf,
    /// Vite's `publicDir` (`None` when disabled): its files answer ahead of
    /// the router and the SSR handler, see [`public_file`].
    public_dir: Option<PathBuf>,
    /// Vite's `server.headers`, which its sirv sets on a public file.
    dev_headers: Arc<Vec<(header::HeaderName, header::HeaderValue)>>,
    /// The pages' reloads, as counts (see start_reloads).
    reloads: Arc<crate::start_reloads::Epochs>,
    /// The client bundle's last failure as a `{type:"error", err}` frame,
    /// Vite's bundled dev `lastBuildError`: sent to every page when a bundle
    /// fails, replayed to each page that connects until one succeeds.
    build_error: std::sync::RwLock<Option<String>>,
    /// Frames for every open page, sent as they are: the build's failures,
    /// and the name of a chunk a page asked for that is gone (`chunk_gone`).
    error_tx: broadcast::Sender<String>,
    // The oj_server /__ws broadcast: the channel the editor reads boot +
    // update narration frames from (the start path's own /@oj-start/hmr socket
    // only drives the app iframe's live reload).
    ws_tx: broadcast::Sender<String>,
    /// The narration as state, which a /__ws socket hears after a lag.
    update_progress: Arc<oj_server::UpdateProgress>,
    /// A page's `import.meta.hot.send` (event, JSON data), to the plugins'
    /// `server.ws.on(event)` listeners.
    to_plugins: ToPlugins,
    /// The inner server's handling of a page's custom frames and its count
    /// of pages for `--viewer-bridge`.
    client_events: oj_server::ClientEvents,
    css_host: Option<Arc<oj_server::css_engine::CssEngine>>,
    /// The files the sheets the pages link read as they were compiled (a
    /// partial a sheet `@import`s): an edit to one changes a sheet a page
    /// shows, although no module of the bundle names it.
    sheet_deps: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    /// The dev mode (`oj dev --mode`), handed to every node script respawn.
    mode: String,
    /// The HMR gate, when the editor drives it: rebuilds still happen at once, the
    /// page reload waits for the flush.
    gate: Option<oj_server::HmrGateHandle>,
    /// Set on a source change while the runner is lazy (worker environments
    /// serve the documents; the runner is only a fallback, kept cold); the next
    /// request that can reach the runner reloads it first (`ensure_runner_fresh`).
    /// Also set by the plugin-serve activation handler when the middleware comes
    /// up after boot, so edits from the degraded window (which reloaded the
    /// runner eagerly, or raced the flip and took neither path) never leave a
    /// stale fallback. In an Arc so the handler closure captures only the flag,
    /// not the whole state (PluginServe is state-held: that would cycle).
    runner_dirty: Arc<std::sync::atomic::AtomicBool>,
    /// The last client bundle's complete input set (closure.json: every module
    /// id the bundler touched, plus watch files and config deps). A batch that
    /// misses it entirely cannot change the bundle, so the rebundle is skipped
    /// (rollup watch semantics; Vite's module graph plays this role). Empty
    /// means unknown, which always rebundles.
    client_closure: std::sync::RwLock<std::collections::HashSet<PathBuf>>,
    /// Every `import.meta.glob` the bundle expanded (glob-scopes.json). A
    /// new file one matches grows its expansion, so it rebundles; a new file
    /// anywhere else cannot change a bundle whose inputs all resolved,
    /// and is ignored -- Vite's add handling, which only re-expands the
    /// importers of the globs an added file matches (resolution shifts land
    /// when an importer changes or the bundle failed, there as here).
    client_glob_scopes: std::sync::RwLock<Vec<oj_compiler::glob::GlobMatcher>>,
    /// The same globs by the module that expands each: a file created or
    /// deleted under one re-expands that module everywhere it is served (the
    /// SSR graph, the plugin's worker environments), as Vite's import-glob
    /// `hotUpdate` adds the importer to the update. The client engine finds
    /// them itself: `StartCodePlugin`'s transform registers each glob's base
    /// as the importer's watch file.
    client_glob_importers: std::sync::RwLock<Vec<(PathBuf, oj_compiler::glob::GlobMatcher)>>,
    /// False after a failed rebundle: the closure may be a torso (the build
    /// stopped early), so every next batch rebundles until one succeeds.
    bundle_ok: std::sync::atomic::AtomicBool,
    /// A runner-rendered document handed a page the Start client bundle. The
    /// worker environments' documents never do: TanStack's own manifest
    /// answers there, and its script is the unbundled dev client entry, so
    /// those pages run the client module graph, as under Vite.
    bundle_loaded: std::sync::atomic::AtomicBool,
    /// Edits changed the bundle's inputs while no page loaded it, and no
    /// rebundle ran for them; the next runner document brings it current.
    bundle_deferred: std::sync::atomic::AtomicBool,
    /// How many runs documents wait for (the deferred bundle building, the
    /// boot's rebuild of what moved under the boot bundle): a runner document
    /// waits for none to be left rather than handing out a stale bundle.
    deferred_build: tokio::sync::watch::Sender<usize>,
    /// The coalescing rebundle worker's queue (at most one pending run) and
    /// its wake.
    rebundles: Arc<std::sync::Mutex<Option<PendingRebundle>>>,
    rebundle_wake: Arc<tokio::sync::Notify>,
    /// The dev server's SSR bridge, here for its module-graph lookup: files
    /// the generic pipeline serves (a dev worker script fetched by URL) are
    /// in no other graph the reload decision consults.
    ssr: oj_server::SsrBridge,
    /// Hot updates outrun the client output: a rebundle whose changes all
    /// went out as patches writes no output (on a large app that is most of
    /// the time between two saves), and the refresher brings it current once
    /// edits pause. A document waits for it (`HotUpdates::stale`), so a
    /// reload never loads the bundle from before an edit.
    ///
    /// Wakes the refresher; `urgent` skips its wait for edits to pause (a
    /// document or a page's reload waits on it).
    refresh_wake: tokio::sync::Notify,
    urgent: std::sync::atomic::AtomicBool,
    /// Refreshes started.
    refreshes: std::sync::atomic::AtomicU64,
    /// A page found no hot-update boundary: the refreshes started count it
    /// saw. The first refresh started after that reloads the pages once its
    /// output is current (Vite's reload-needed flush).
    reload_wanted: std::sync::Mutex<Option<u64>>,
    /// Whether a gate flush releases at once or waits for the rebundle run
    /// in flight (see `FlushTiming`).
    flush_timing: Arc<crate::start_reloads::FlushTiming>,
}

impl StartState {
    fn page_needs_reload(&self) {
        let mark = self.refreshes.load(std::sync::atomic::Ordering::SeqCst);
        self.reload_wanted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert(mark);
        self.refresh_now();
    }

    fn refresh_now(&self) {
        self.urgent.store(true, std::sync::atomic::Ordering::SeqCst);
        self.refresh_wake.notify_one();
    }

    /// Waits until the client output covers every hot update (bounded: a
    /// stuck refresh must not hold documents forever).
    async fn client_output_fresh(&self) {
        let mut stale = self.bundler.hot.stale();
        if !*stale.borrow() {
            return;
        }
        self.refresh_now();
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(60), stale.wait_for(|s| !*s)).await;
    }

    /// Cloudflare worker environments serve the documents; the runner is only a
    /// fallback, kept cold and reloaded lazily (see `runner_dirty`) instead of
    /// eagerly on every edit. Live: a slow plugin host flips this after boot.
    fn lazy_runner(&self) -> bool {
        self.plugin_serve.runner_environments()
    }

    /// Whether any page can be running the Start client bundle: with the
    /// worker environments serving the documents, only one the fallback
    /// runner rendered.
    fn pages_run_bundle(&self) -> bool {
        !self.lazy_runner() || self.bundle_loaded.load(std::sync::atomic::Ordering::SeqCst)
    }
}

// What the watcher forwards and rebuilds on: not the generated route tree (its
// writes would loop the generator; `tree` is the configured path, whatever
// its name, as `generatedRouteTree` may name it) nor the generator's temp
// files under .tanstack/ (renamed into the tree), not declaration files (never
// runtime modules; generated message catalogs write them by the thousand), and
// not bare directory events (Linux inotify emits a parent-dir event alongside
// the file write; Vite never hands directories to hotUpdate hooks either).
fn watch_relevant(p: &Path, tree: &Path) -> bool {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    p != tree
        && !name.contains("routeTree.gen")
        && !is_declaration_file(name)
        && !p.components().any(|c| c.as_os_str() == ".tanstack")
        && !p.is_dir()
}

fn is_declaration_file(name: &str) -> bool {
    [".d.ts", ".d.mts", ".d.cts"]
        .iter()
        .any(|ext| name.ends_with(ext))
}

/// Paths whose change can flip which file `app_start_entry` resolves to: the
/// `src/start.*` ladder and any `package.json`, whose `imports` may map the
/// entry. Name-shaped matching over-approximates (a nested src dir, a dependency's package.json); the
/// re-probe a hit triggers is a handful of stats, and the server restarts
/// only when the resolved entry actually changed.
fn start_entry_candidate(p: &Path) -> bool {
    let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name == "package.json" {
        return true;
    }
    let under = |p: &Path, dir: &str| {
        p.parent()
            .and_then(|d| d.file_name())
            .is_some_and(|n| n == dir)
    };
    under(p, "src") && name.starts_with("start.")
}

// Vite's watcher distinguishes add/change/unlink; notify's batched events are
// classified at send time: gone from disk is a delete, an add this batch saw
// (`KnownFiles::adds`) is a create, anything else an update.
fn change_type(p: &Path, created: &std::collections::HashSet<PathBuf>) -> &'static str {
    if !p.exists() {
        "delete"
    } else if created.contains(p) {
        "create"
    } else {
        "update"
    }
}

// Static hint that the app uses @cloudflare/vite-plugin, readable before the
// plugin host boots (the definitive flag is the host's serve info, live on
// BuiltApp::plugin_serve). A plain text search of the config file: false for
// every non-Cloudflare app, so their boot path is untouched. Used only to gate
// the prewarm decision below.
fn config_mentions_cloudflare_plugin(root: &Path, config: &Option<PathBuf>) -> bool {
    let file = config
        .clone()
        .or_else(|| oj_server::plugins::vite_config_file(root, config.as_deref()));
    file.and_then(|f| std::fs::read_to_string(f).ok())
        .is_some_and(|s| s.contains("@cloudflare/vite-plugin"))
}

// A --config path is resolved against the app root, the way `build` resolves
// it, so `oj dev --config vite.config.mjs app` and `oj build --config ... app`
// mean the same file. An absolute path is already the answer.
fn config_path(root: &Path, config: Option<PathBuf>) -> Option<PathBuf> {
    config.map(|c| if c.is_absolute() { c } else { root.join(c) })
}

/// The OS watcher's delivery latency: how long the boot's revalidation gives
/// an edit it found to reach the watcher's feed once the watcher has read
/// everything that got there before (the feed's backlog is waited out
/// separately, see `watcher_covers`).
const PREWARM_RELOAD_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// The most the boot's revalidation waits for the watcher to catch up with
/// its feed before deciding on its reload alone.
const PREWARM_RELOAD_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether a watcher run covers the reload for the modules the boot's
/// revalidation dropped. The watcher's feed was open before the engine
/// warmed, so the edit that made them stale is on it, behind whatever the
/// watcher thread has yet to read (its initial scan of the root, on a slow
/// disk, is seconds): asked too early, the watcher has seen nothing, and a
/// reload sent from here doubled the run's own, or passed the gate's hold
/// the event was about to take. So: wait until the watcher is caught up,
/// give the OS its delivery latency, and ask again while that holds.
async fn watcher_covers(timing: &crate::start_reloads::FlushTiming) -> bool {
    let deadline = tokio::time::Instant::now() + PREWARM_RELOAD_WAIT;
    loop {
        // Checked every turn: a feed that goes busy within each grace would
        // otherwise cycle here past the deadline.
        if tokio::time::Instant::now() >= deadline {
            return timing.runs_cover_reloads();
        }
        if !timing.watcher_caught_up() {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            continue;
        }
        tokio::time::sleep(PREWARM_RELOAD_GRACE).await;
        if timing.watcher_caught_up() {
            return timing.runs_cover_reloads();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn start_dev(
    root: PathBuf,
    port: Option<u16>,
    host: Option<String>,
    config: Option<PathBuf>,
    mode: Option<String>,
    typecheck: bool,
    viewer_bridge: bool,
    forward_console_log: Option<PathBuf>,
    source_tags: bool,
    rolldown: tokio::runtime::Handle,
) -> anyhow::Result<()> {
    let root = root
        .canonicalize()
        .map_err(|e| anyhow::anyhow!("app root not found: {}: {e}", root.display()))?;
    // Vite's `--mode` for `serve`: selects `.env.<mode>`, import.meta.env.MODE and
    // the mode plugin hooks see, on the SSR loader and the client bundle alike.
    let mode = mode
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "development".to_string());

    // Same order `build` uses: resolve --config against the root once; it is
    // threaded to every config read from here on.
    let config_file = config_path(&root, config);
    let cf_hint = config_mentions_cloudflare_plugin(&root, &config_file);
    let cache = oj_cache::cache_root(&root).join("start");
    oj_server::prepare_cache_root(&root);
    oj_server::write_start_assets(&cache)?;
    oj_server::boot_phase("start_dev begin");

    // The dev server's plugin host engine, before the config is first read
    // below and in the dev server build alongside: that first evaluation runs
    // on it, so the config and its hooks run once, as in Vite.
    // The engine comes back for the route tree generation below, which runs
    // on it while it imports vite, instead of in a child node process.
    let host_engine = oj_server::start_host_engine_early(
        &root,
        config_file.as_deref(),
        &mode,
        port,
        host.as_deref(),
    );
    // Before boot: the long start boot is where supervisor signals land, and
    // plugin children (workerd) spawn well before the server listens.
    let host_slot = std::sync::Arc::new(std::sync::OnceLock::new());
    tokio::spawn(oj_server::close_plugins_on_shutdown(host_slot.clone()));
    // The client bundle's plugins run on the dev server's host, as soon as it is up.
    let (dev_host_tx, dev_host_rx) = tokio::sync::watch::channel(None);
    let built_task = tokio::spawn({
        let dev_server = oj_server::DevServer {
            root: root.clone(),
            port,
            host: host.clone(),
            config: config_file.clone(),
            lazy: false,
            typecheck,
            viewer_bridge,
            forward_console_log,
            source_tags,
            mode: Some(mode.clone()),
            runtime_env: None,
            preview_assets: oj_server::PreviewAssets::from_knobs(&oj_env::get().knobs),
            rolldown: rolldown.clone(),
        };
        async move {
            let built = dev_server
                .build_app_with(move |host| {
                    let _ = dev_host_tx.send(Some(host));
                })
                .await?;
            // Subscribed the moment the server (and its watcher) exists, not
            // after the client bundle joins: an edit landing during the rest
            // of boot queues for the Start watcher instead of being lost.
            let watch_rx = built.watch_feed.subscribe();
            anyhow::Ok((built, watch_rx))
        }
    });

    // The two codegen steps run SERIALIZED on purpose, not as a lost
    // concurrency opportunity: the route-tree generator writes
    // src/routeTree.gen.ts and rewrites route files in place (the generator
    // keeps `createFileRoute` ids in sync), while the server-fn resolver reads
    // every .ts/.tsx under src — the generated tree included — and the
    // resolver's codegen cache hashes those same files as its key. Running
    // them concurrently would let the resolver scan half-written files and
    // persist a cache key over content that was still moving.
    // The scripts' env, resolved once and shared by boot and every rebundle.
    let (script_vars, routes, socket) = {
        let inputs = script_inputs(oj_env::get(), &root, config_file.as_deref(), "serve", &mode)?;
        let vars: Arc<[(String, String)]> =
            script_vars(oj_env::get(), &root, &inputs.app_env).into();
        // The dev socket as the dev server build resolves it (`build_app_with`):
        // the command line over `server.host` and `server.port`.
        let server = inputs.config.server.clone().unwrap_or_default();
        let socket = (
            oj_server::resolve_host(host.as_deref().or(server.host.as_deref())),
            port.or(server.port).unwrap_or(5199),
            oj_config::server_strict_port(&inputs.config),
        );
        (vars, RoutePaths::of(&inputs.config, &root), socket)
    };
    // The dev socket, bound now rather than once the dev server is built and
    // the route tree and resolver are made: a host that waits for the port (a
    // sandbox's readiness probe) connects at once, and its request waits in
    // the socket's queue until the server accepts below, then in the hold
    // until the app answers, as a request during the client bundle already
    // does. The built server takes the socket over when it resolved the same
    // interface, port and strictness, and binds afresh otherwise. A bind that
    // fails now (a strict port in use) is reported by that later bind, as
    // before.
    let early_listener =
        match oj_server::bind_dev_listener_early(socket.0, socket.1, socket.2).await {
            Ok(early) => {
                oj_server::boot_phase(&format!("socket bound (port {})", early.port()));
                Some(early)
            }
            Err(e) => {
                oj_server::boot_phase(&format!("socket not bound early: {e}"));
                None
            }
        };
    let dev_route_tree = Arc::new(DevRouteTree::default());
    let route_tree = {
        let (root, cache, env) = (root.clone(), cache.clone(), Arc::clone(&script_vars));
        let routes = routes.clone();
        let dev_tree = Arc::clone(&dev_route_tree);
        // Moved in: the generation done, the engine is the host's alone (or
        // nobody's, when the dev server build drops the prewarmed one).
        let engine = host_engine;
        tokio::task::spawn_blocking(move || {
            generate_dev_route_tree(&dev_tree, &root, &routes, &cache, &env, engine.as_deref())
        })
    };
    // A tree the app's routes cannot make is the app's to fix, not a reason
    // to have no dev server: under Vite the router plugin logs the
    // generator's error and the server stays up on whatever tree is on disk
    // (the `catch` around `generator.run()` in router-plugin's
    // router-generator plugin). The tree is generated again once the routes
    // directory is not the one it failed on (`DevRouteTree`). A generator
    // that failed any other way still ends boot.
    match route_tree.await? {
        Ok(()) => oj_server::boot_phase("route tree ready"),
        Err(e) if e.is::<RouteTreeError>() => {
            oj_server::log_warn!("start", "{e}");
            oj_server::log_warn!(
                "start",
                "serving with the route tree as it is on disk until the route files change"
            );
            oj_server::boot_phase("route tree stale");
        }
        Err(e) => return Err(e),
    }
    let resolver = {
        let (root, cache) = (root.clone(), cache.clone());
        tokio::task::spawn_blocking(move || generate_server_fn_resolver(&root, &cache, true))
    };
    resolver.await??;
    oj_server::boot_phase("resolver ready");
    // Start's import protection where oj checks the imports itself: one
    // object for the client bundle and the server render, as the plugin
    // host's is when one runs (a dev server on no host has only this one).
    let import_protection;
    let bundler = {
        let inputs = script_inputs(oj_env::get(), &root, config_file.as_deref(), "serve", &mode)?;
        import_protection =
            oj_server::import_protection::ImportProtection::for_dev(&root, &inputs.config);
        let start = crate::start_bundle::StartConfig {
            base: crate::start_bundle::normalize_base(inputs.config.base.as_deref()),
            root: root.clone(),
            cache: cache.clone(),
            command: crate::start_bundle::Command::Serve,
            mode: mode.clone(),
            stylex: oj_server::stylex::plugin_for(&root, &inputs.config, "serve")
                .map_err(|e| anyhow::anyhow!(e))?,
            source_tags: oj_server::dev_source_tags(&root, &inputs.config, &mode, source_tags),
            import_protection: import_protection.clone(),
            config: inputs.config,
            app_env: inputs.app_env,
            rolldown,
        };
        Arc::new(
            ClientBundler::new(start, config_file.clone())
                .on_dev_host(dev_host_rx)
                .refusing_on(Arc::clone(&dev_route_tree.refusal)),
        )
    };
    // A Cloudflare app's documents come from the worker environments, which
    // render them from TanStack's own manifest: their pages load the dev
    // client entry, never the Start bundle. It is built when a runner
    // document first hands it out (`ensure_bundle_current`), so a session
    // whose worker serves every document never starts the bundler at all.
    let defer_bundle = cf_hint;
    let bundle = {
        let (bundler, cache, mode) = (Arc::clone(&bundler), cache.clone(), mode.clone());
        async move {
            if defer_bundle {
                oj_server::boot_phase("client bundle deferred (worker-rendered documents)");
                return Ok(Ok(None));
            }
            tokio::task::spawn_blocking(move || {
                bundle_client_entry_cached(&bundler, &cache, &mode).map(Some)
            })
            .await
        }
    };
    // The server listens and accepts once the dev server is built and its
    // watcher covers the root, not once the client bundle is: Vite's
    // `listen` awaits the plugins' `buildStart` and each environment's
    // `listen`, which starts the dependency optimizer and does not wait for
    // it, so its port accepts connections while the dependencies are still
    // being bundled and the requests that need them wait
    // (`depsOptimizer.scanProcessing`, an optimized file's `processing`).
    // The client bundle is that work here, and on a large app it took most
    // of a cold start: a host that waits for the port (a sandbox's readiness
    // probe) gave up on it and answered its visitors 502. Every request
    // waits for the router, the document's too (Vite answers that one at
    // once; here it names the bundle's chunks).
    let bundle = tokio::spawn(bundle);
    let (built, watch_rx) = built_task.await??;
    let (listener, port, interface) = built.bind_listener_unannounced_from(early_listener).await?;
    let (app_ready, held) = tokio::sync::watch::channel(None);
    let serving = tokio::spawn(built.serve_owned(listener, held_until_ready(held)));
    oj_server::boot_phase(&format!("listening (port {port})"));
    let bundle_res = bundle.await?;
    // A build error in the app's code (client-error.json records it) keeps
    // the server up, as Vite's bundled dev does: pages render the overlay and
    // the next edit rebundles. Anything else (the bundler failing to load)
    // still aborts the boot.
    let (pinned, boot_error) = match bundle_res? {
        Ok(Some(pinned)) => (pinned, None),
        Ok(None) => (oj_cache::start_bundle::PinnedBundle::empty(), None),
        Err(e) => match client_error_frame(&cache) {
            Some(frame) => {
                oj_server::log_error!(
                    "start",
                    "client bundle failed, serving the error overlay: {e:#}"
                );
                (oj_cache::start_bundle::PinnedBundle::empty(), Some(frame))
            }
            None => return Err(e),
        },
    };
    // The chunks dir holds the boot bundle's files and nothing older: a
    // restored bundle's chunks are linked in from the store, and an earlier
    // run's leftovers go (see `start_chunks::keep_chunk_files`).
    let chunks_dir = cache.join("client-chunks");
    crate::start_chunks::keep_chunk_files(&pinned, &chunks_dir);
    // The gate's hold decides when a change reaches the pages.
    let reloads = Arc::new(crate::start_reloads::Epochs::new(
        built
            .hmr_gate
            .clone()
            .map(|gate| -> crate::start_reloads::Held { Arc::new(move || gate.reload_is_held()) }),
    ));
    // The editor reads Vite's client channel (oj_server's /__ws), which in
    // Vite carries what the pages are told: a reload published to them is a
    // `full-reload` frame there, as an update they take in place is an
    // `update` one (`editor_update_frame`). Start's own socket tells the
    // pages; without these the editor would only hear the inner server's
    // module graph, which a page on the bundle does not run. A full-reload
    // gate's flush sends its own frame.
    if !built
        .hmr_gate
        .as_ref()
        .is_some_and(|gate| gate.full_reload())
    {
        let editor = built.reload_tx.clone();
        reloads.on_publish(Arc::new(move || {
            let _ = editor.send(EDITOR_RELOAD_FRAME.to_string());
        }));
    }
    // When a gate flush takes effect against the rebundle runs, and whether
    // the boot's revalidation below still owes the pages a reload.
    let flush_timing = Arc::new(crate::start_reloads::FlushTiming::default());
    oj_server::boot_phase("bundle+build joined");
    // The in-process Start runner: an embedded engine whose module host runs
    // the dev server's SSR pipeline (StartHost); it needs the built app's
    // SsrBridge, so it comes up once the server build joins.
    let hmr_overlay;
    let (engine, public_dir, csp_nonce) = {
        let mut config = oj_config::load(&root).unwrap_or_default();
        oj_server::plugins::adopt_vite_config_values(
            &mut config,
            &root,
            config_file.as_deref(),
            "serve",
            &mode,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        hmr_overlay = match config.server.as_ref().and_then(|s| s.hmr.as_ref()) {
            Some(oj_config::HmrConfig::Options(o)) => o.overlay.unwrap_or(true),
            _ => true,
        };
        let entry = configured_start_server_entry(&config, &root)
            .unwrap_or_else(|| cache.join("server-entry.tsx"));
        // On no plugin host there is no splitter but oj's, whatever the
        // config or the installed router-plugin says.
        let routes_split_in_host = built.plugin_host.is_some()
            && oj_server::plugins::start_routes_split_in_host(&root, &config).is_some();
        if routes_split_in_host {
            crate::start_bundle::route_tree::note_routes_split_in_host(&root, &config);
        } else if let Some(host) = built.plugin_host.as_deref() {
            // The route modules of the environments the host creates from
            // the app's Vite (a Cloudflare app's `ssr` environment renders in
            // workerd): the host's splitter plugins hand them to oj's
            // splitter, over the tree and groupings the Start host splits
            // its own with.
            host.set_route_splitter(Arc::new(
                crate::start_bundle::route_tree::RunnerRouteSplitter::new(
                    crate::start_bundle::route_tree::RouteFiles::new(oj_config::start_route_tree(
                        &config, &root,
                    ))
                    .with_add_extensions(
                        crate::start_bundle::route_tree::configured_add_extensions(&config),
                    ),
                    crate::start_bundle::route_tree::configured_groupings(&config),
                ),
            ));
        }
        let init_env = script_vars.to_vec();
        let public_dir = oj_config::public_dir(&config, &root);
        let engine = Arc::new(StartEngine::new(
            root.clone(),
            &cache,
            built.ssr.clone(),
            entry,
            oj_config::ssr_externals(&config),
            public_dir.clone(),
            crate::start_bundle::assets::client_inline_limit(&config),
            init_env,
            &crate::start_bundle::StartEntries::resolve(&config, &root),
            oj_config::start_route_tree(&config, &root),
            crate::start_bundle::route_tree::configured_add_extensions(&config),
            crate::start_bundle::route_tree::configured_groupings(&config),
            routes_split_in_host,
            import_protection,
        )?);
        (engine, public_dir, oj_config::html_csp_nonce(&config))
    };
    let loopback_port = spawn_engine_loopback(Arc::clone(&engine)).await?;
    oj_server::boot_phase("engine ready");
    // Whether the plugin's worker environments serve the documents is known
    // only once the plugin host announces its serve info (the `{ ojServeInfo }`
    // push, mirrored on the host's watch channel); a Cloudflare config holds
    // the prewarm until the serve info is KNOWN — bounded, so a host that
    // never comes up still gets a warm engine — and skips it iff the worker
    // environments render (warming the engine is wasted CPU then).
    let prewarm_hold = built.plugin_host.as_ref().map(|h| PrewarmHold {
        updates: h.serve_info_updates(),
        host_gone: h.host_gone_updates(),
        init_failed: h.init_failure_updates(),
        init_deadline: h.init_warn_at(),
        confirm: oj_server::plugins::PROBE_WINDOW,
    });
    // Filled once the router exists (BEFORE the server serves): the
    // runner-environment warm below drives one render by calling the service
    // directly, Vite's work-before-listen shape — its monkey-patched
    // httpServer.listen runs every environment.listen (dep-optimizer init +
    // fire-and-forget warmupFiles) before the socket binds, so warming never
    // queues behind bind. oj's first answer additionally waits on the client bundle,
    // which is exactly the wait this overlap removes. Calling the service
    // also sidesteps the bound-interface question a TCP self-request had
    // (::1 vs 127.0.0.1 vs a specific host): there is no socket to dial.
    let (app_tx, app_rx) = tokio::sync::oneshot::channel::<axum::Router>();
    // Sent once the prewarm knows oj's runner renders the documents: their
    // pages load the Start bundle, so a deferred one starts building then.
    let (runner_documents_tx, runner_documents_rx) = tokio::sync::oneshot::channel::<()>();
    {
        let engine = Arc::clone(&engine);
        let reloads = Arc::clone(&reloads);
        let flush_timing = Arc::clone(&flush_timing);
        let warm_host = built.plugin_host.clone();
        tokio::spawn(async move {
            if cf_hint {
                if let Some(mut hold) = prewarm_hold {
                    // Held until the serve info is KNOWN or there is wedge
                    // EVIDENCE (host death, a burned init window, the host's
                    // own init deadline) — see hold_prewarm_for_serve_info.
                    if let Some(known) = hold_prewarm_for_serve_info(&mut hold).await {
                        if known.middleware_port.is_some() && known.runner_environments {
                            // Warming oj's OWN engine is wasted here (the
                            // worker environments render the documents), but
                            // skipping entirely left the first request to pay
                            // the whole cold graph. One real render through
                            // the serving path fills the runner's module
                            // cache instead, beside the app's own
                            // `server.warmup` files, which the host warms in
                            // their environments as Vite's warmup does.
                            oj_server::boot_phase("prewarm: engine skipped (worker environments)");
                            let transforms = async {
                                if let Some(host) = warm_host.as_deref() {
                                    // The host DISPATCHES the warms and replies
                                    // immediately (Vite's warmup is equally
                                    // fire-and-forget).
                                    match host.warm_environments().await {
                                        Ok(Some(summary)) => oj_server::boot_phase(&format!(
                                            "runner transform warm dispatched ({summary})"
                                        )),
                                        Ok(None) => oj_server::boot_phase(
                                            "runner transform warm unavailable (nothing warmable)",
                                        ),
                                        Err(_) => oj_server::boot_phase(
                                            "runner transform warm unavailable",
                                        ),
                                    }
                                }
                            };
                            let render = async {
                                if let Ok(app) = app_rx.await {
                                    if runner_render_warm(app).await {
                                        oj_server::boot_phase("runner render warm complete");
                                    } else {
                                        oj_server::boot_phase(
                                            "runner render warm failed (best effort)",
                                        );
                                    }
                                }
                            };
                            tokio::join!(transforms, render);
                            return;
                        }
                    }
                }
            }
            let _ = runner_documents_tx.send(());
            // The render read to its end, so the deferred content's modules
            // are warm too.
            if let Ok(resp) = engine
                .handle(engine_request(
                    "GET".into(),
                    "/".into(),
                    &header::HeaderMap::new(),
                    None,
                    false,
                ))
                .await
            {
                let _ = resp.body_bytes().await;
            }
            oj_server::boot_phase("prewarm complete");
            // Tests stretch the gap between the warm render and the
            // revalidation, to land an edit in it.
            if let Some(delay) = std::env::var("OJ_START_PREWARM_DELAY_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
            {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            // Modules edited while the engine warmed are dropped; the pages
            // reload for them only when no watcher run does (an edit before
            // the watcher armed). An edit the watcher saw is rebuilt and
            // reloaded by its run: a reload from here too, after the gate's
            // flush consumed the hold (or parked, for the flush to publish
            // ahead of the run), reloaded the pages a second time, or onto
            // the bundle from before the edit. The watcher may not have
            // read that edit yet (`watcher_covers` waits for it to).
            if engine.revalidate().await {
                if watcher_covers(&flush_timing).await {
                    oj_server::boot_phase(
                        "revalidate: stale modules, reload left to the watcher's run",
                    );
                } else {
                    oj_server::boot_phase("revalidate: stale modules, reloading");
                    reloads.bump();
                }
            }
            oj_server::boot_phase("revalidate complete");
        });
    }
    let css_host = if app_uses_tailwind(&root) {
        oj_server::css_engine::CssEngine::tailwind(&root, Some(built.ssr.engine_registry()))
            .await
            .ok()
    } else {
        None
    };
    // The resolved gate (the knob or `server.hmrGate`). A full-reload gate
    // reloads on every release, so it drops the boot's engine at the next
    // rebundle; a granular one keeps hot updates and parks them for the
    // editor's flush.
    bundler.set_hot_enabled(hot_under_gate(
        built.hmr_gate.as_ref().map(|gate| gate.full_reload()),
    ));
    {
        let editor = built.reload_tx.clone();
        bundler.hot.set_editor(Arc::new(move |frame| {
            let _ = editor.send(frame);
        }));
    }
    if let Some(gate) = built.hmr_gate.clone() {
        let holder = gate.clone();
        bundler
            .hot
            .set_gate(Arc::new(move || gate.reload_is_held()));
        // The files the watcher below would rebuild for, as it holds them.
        let tree = routes.tree.clone();
        bundler.hot.set_holder(Arc::new(move |files| {
            let paths = changed_files(files, &tree);
            if !paths.is_empty() {
                holder.hold_reload(&paths);
            }
        }));
    }
    // The dev urls' prefix under `base` (see oj_server::start_dev_url_base).
    let base = oj_server::start_dev_url_base(bundler.base());
    let state = Arc::new(StartState {
        restarter: Arc::clone(&built.restarter),
        script_env: Arc::clone(&script_vars),
        route_tree: dev_route_tree,
        routes: routes.clone(),
        bundler,
        proxy_prefixes: built.proxy_prefixes.clone(),
        base,
        plugin_serve: Arc::clone(&built.plugin_serve),
        engine,
        loopback_port,
        bundle: std::sync::RwLock::new(ServedBundles::new(pinned, chunks_dir)),
        gzip: Default::default(),
        live_reload: cache.join("live-reload.js"),
        hmr_overlay,
        csp_nonce,
        hmr_ping: hmr_ping(oj_env::get().knobs.hmr_ping_ms),
        workspace_root: workspace_root(&root),
        public_dir,
        dev_headers: Arc::clone(&built.dev_headers),
        reloads: Arc::clone(&reloads),
        build_error: std::sync::RwLock::new(boot_error.clone()),
        error_tx: broadcast::channel(16).0,
        ws_tx: built.reload_tx.clone(),
        update_progress: Arc::clone(&built.update_progress),
        client_events: built.client_events.clone(),
        to_plugins: {
            let host = built.plugin_host.clone();
            Arc::new(move |event: &str, data: &str| {
                let Some(host) = host.clone() else { return };
                let (event, data) = (event.to_string(), data.to_string());
                tokio::spawn(async move {
                    let _ = host.ws_message(&event, &data).await;
                });
            })
        },
        gate: built.hmr_gate.clone(),
        css_host,
        sheet_deps: std::sync::Mutex::default(),
        mode: mode.clone(),
        runner_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        content: {
            let content = Arc::clone(&built.content);
            for p in regen_output_files(&routes.tree, &cache) {
                content.settle(&p, oj_server::Baseline::Pushed);
            }
            content
        },
        client_closure: std::sync::RwLock::new(load_client_closure(&cache)),
        client_glob_scopes: std::sync::RwLock::new(load_client_glob_scopes(&cache)),
        client_glob_importers: std::sync::RwLock::new(load_client_glob_importers(&cache)),
        // A failed boot bundle rebundles on every next batch until one succeeds.
        bundle_ok: std::sync::atomic::AtomicBool::new(boot_error.is_none()),
        bundle_loaded: std::sync::atomic::AtomicBool::new(false),
        bundle_deferred: std::sync::atomic::AtomicBool::new(defer_bundle),
        deferred_build: tokio::sync::watch::channel(0).0,
        rebundles: Arc::new(std::sync::Mutex::new(None)),
        rebundle_wake: Arc::new(tokio::sync::Notify::new()),
        ssr: built.ssr.clone(),
        refresh_wake: tokio::sync::Notify::new(),
        urgent: std::sync::atomic::AtomicBool::new(false),
        refreshes: std::sync::atomic::AtomicU64::new(0),
        reload_wanted: std::sync::Mutex::new(None),
        flush_timing,
    });

    // The activation handler: when the plugin middleware comes up after boot,
    // PluginServe::set runs this synchronously BEFORE readers can observe the
    // flipped mode, marking the fallback runner dirty. That closes the
    // two-time-read window (watcher stores runner_dirty only when lazy, the
    // rebundle worker reloads eagerly only when not lazy: an edit racing the
    // flip could take neither path) — the next request through the fallback
    // reloads the runner first. The worker environments get their own catch-up
    // (the full-reload resync) from oj_server's late-activation task.
    {
        let runner_dirty = Arc::clone(&state.runner_dirty);
        state.plugin_serve.set_on_activate(Box::new(move || {
            runner_dirty.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        // The hook registers after DevServer::build returned, and the
        // late-activation task is already running: an activation landing in
        // that window ran with the hook unarmed. The documented current-state
        // check re-arms once inline — only the dirty flag needs this catch-up,
        // the worker resync fires from the late-activation task itself,
        // independent of the hook. A normal boot-time fill is not "late" and
        // never triggers a spurious runner reload here.
        if state.plugin_serve.activated_late() {
            state
                .runner_dirty
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    // A gate flush (the editor's POST /__hmr_flush, or the hold cap) releases
    // the changes held for it. One that lands while a rebundle runs (the
    // editor flushes right after its writes) waits for that run: its end
    // releases everything once, onto its output (`FlushTiming`). Releasing at
    // the flush could publish a reload parked by something other than the
    // run (the boot's revalidation), onto the output from before it, and the
    // run's end would reload the pages a second time.
    if let Some(gate) = &state.gate {
        let mut flushes = gate.subscribe_flush();
        let weak = Arc::downgrade(&state);
        tokio::spawn(async move {
            // A lagged receiver missed flushes, not what they released: the
            // next publish covers them all.
            while !matches!(
                flushes.recv().await,
                Err(broadcast::error::RecvError::Closed)
            ) {
                let Some(state) = weak.upgrade() else { return };
                if state.flush_timing.flush_now() {
                    release_gate_flush(&state);
                } else if state.reloads.parked() {
                    // The run's end publishes the parked reload; the hot
                    // frames parked so far are moot under it.
                    state.bundler.hot.discard();
                } else {
                    // The frames parked so far go out now, ahead of the ones
                    // the run makes (the hold is consumed, so those pass
                    // straight through at its end): a later frame must not
                    // overtake an earlier one, or the page sees a gap.
                    state.bundler.hot.release();
                }
            }
        });
    }
    // Scanned once the watcher covers the root: a save before is moved, one
    // after reaches the watcher. Documents wait for the scan's rebuild.
    built.watcher_ready().await;
    oj_server::boot_phase("watcher ready, boot scan next");
    let boot = {
        let (state, cache) = (Arc::clone(&state), cache.clone());
        tokio::task::spawn_blocking(move || {
            boot_scan_delay_for_tests();
            // A save made while the server starts is the boot's to pick up
            // (the scan below, or the build that read it), not an edit the
            // editor will flush: no page has loaded anything yet. The dev
            // server's watcher and the bundler's engine, both watching by
            // now, hold such a save as they report it, and with no flush to
            // come it stayed held until the gate's cap, an `import()` of the
            // file waiting with it.
            if let Some(gate) = &state.gate {
                gate.cover_writes_so_far();
            }
            boot_changes(&state, &cache)
        })
        .await?
    };
    let boot = (!boot.0.is_empty() || !boot.1.is_empty()).then(|| {
        let (tx, rx) = tokio::sync::oneshot::channel();
        hold_documents(&state.deferred_build, rx);
        BootBatch {
            moved: boot.0,
            added: boot.1,
            done: tx,
        }
    });
    spawn_start_watcher(
        root.clone(),
        cache.clone(),
        Arc::clone(&state),
        watch_rx,
        boot,
    );
    // Once the serve info says oj's runner renders the documents (no worker
    // environment does, or the host never announced), their pages load the
    // Start bundle: build a deferred one then, as Vite's bundled dev builds
    // at startup, instead of making the first document wait for it.
    {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if runner_documents_rx.await.is_ok() {
                start_deferred_bundle(&state);
            }
        });
    }
    {
        let (root, mode) = (root.clone(), mode.clone());
        tokio::task::spawn_blocking(move || {
            start_bundle_store(&root, &mode)
                .prune(oj_cache::start_bundle::DEFAULT_PRUNE_BUDGET_BYTES);
        });
    }

    // This server's routes run inside the dev server's cors and host gates,
    // as Vite's corsMiddleware and hostValidationMiddleware come before every
    // other middleware (a framework's SSR handler, its own module urls and
    // the public dir included): a request from a host that is not allowed
    // gets no document either.
    {
        let state = Arc::clone(&state);
        let hook: oj_server::RouteHook =
            Arc::new(move |req, next| Box::pin(start_route(State(Arc::clone(&state)), req, next)));
        let _ = built.route_hook.set(hook);
    }
    let app = built.router.clone();

    let _ = app_tx.send(app.clone());
    oj_server::boot_phase("serving");
    // The plugins' `httpServer` hears "listening" now that a request is
    // answered: a plugin dials the server from that event (a warmup fetch, a
    // tunnel's handshake).
    oj_server::plugins::dev_listener_bound(port, &interface);
    if let Some(host) = built.plugin_host.clone() {
        let _ = host_slot.set(host);
    }
    let url = format!(
        "{}://localhost:{}/",
        oj_server::tls::url_scheme(built.https.as_ref()),
        port
    );
    oj_server::banner(
        Some("tanstack start"),
        Some(oj_server::boot_started().elapsed()),
        &[oj_server::local_url(&url)],
    );
    // Outermost, around this server's own routes too.
    let app = oj_server::otel::traced(
        app,
        oj_server::tls::url_scheme(built.https.as_ref()),
        built.base.as_deref(),
    );
    let _ = app_ready.send(Some(app));
    serving.await??;
    Ok(())
}

/// A router that holds each request until `ready` has the app's router,
/// which answers it then: Vite's server accepts as soon as it listens, and
/// the requests that need work still under way (its dependency optimizer)
/// wait for it. A request whose client went away is dropped with its
/// connection, where one left in the socket's queue would have filled it
/// (128 connections) under a prober that asks again every second.
fn held_until_ready(ready: tokio::sync::watch::Receiver<Option<axum::Router>>) -> axum::Router {
    use tower::util::ServiceExt;
    axum::Router::new().fallback(move |req: axum::extract::Request| {
        let mut ready = ready.clone();
        async move {
            let app = match ready.wait_for(Option::is_some).await {
                Ok(app) => app.clone(),
                Err(_) => None,
            };
            match app {
                Some(app) => match app.oneshot(req).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                },
                // The boot ended without a router: the process is going.
                None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
    })
}

/// Queues the bundle left unbuilt (a Cloudflare boot) or stale (edits while
/// no page loaded it, see `StartState::pages_run_bundle`), once: whoever
/// needs it first starts it, and `deferred_build` stays raised until it ran.
fn start_deferred_bundle(state: &Arc<StartState>) {
    if !state
        .bundle_deferred
        .swap(false, std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    hold_documents(&state.deferred_build, rx);
    state.flush_timing.rebundle_wanted();
    {
        let mut slot = state
            .rebundles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let run = slot.get_or_insert_with(PendingRebundle::default);
        run.force = true;
        run.done.push(tx);
    }
    state.rebundle_wake.notify_one();
}

/// Runner documents wait (`ensure_bundle_current`) until `done` fires or is
/// dropped.
fn hold_documents(
    holds: &tokio::sync::watch::Sender<usize>,
    done: tokio::sync::oneshot::Receiver<()>,
) {
    holds.send_modify(|n| *n += 1);
    let holds = holds.clone();
    tokio::spawn(async move {
        let _ = done.await;
        holds.send_modify(|n| *n -= 1);
    });
}

/// A runner document loads the Start client bundle: it waits for a deferred
/// one, its own or one boot already started (bounded, like
/// `client_output_fresh`), and edits from then on rebundle it as they come.
async fn ensure_bundle_current(state: &Arc<StartState>) {
    state
        .bundle_loaded
        .store(true, std::sync::atomic::Ordering::SeqCst);
    start_deferred_bundle(state);
    let mut building = state.deferred_build.subscribe();
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        building.wait_for(|n| *n == 0),
    )
    .await;
}

/// On the Cloudflare path the runner is only a fallback: edits mark it dirty
/// instead of reloading it, and the reload happens here, before a request can
/// reach it (the document fallback, and anything the plugin middleware may pipe
/// upstream via x-oj-forward-to).
async fn ensure_runner_fresh(state: &StartState) {
    if state.lazy_runner()
        && state
            .runner_dirty
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    {
        state.engine.reload(&[]).await;
    }
}

/// One real GET / through oj's own router service — the serving path a user
/// request takes (middleware forward, worker-environment render) minus the
/// socket, so the warm needs no serving listener and overlaps the
/// client bundle (Vite's work-before-listen ordering: its patched
/// httpServer.listen runs environment.listen, and with it warmupFiles,
/// before the socket binds). Executing app server code with no request in
/// sight is deliberate: Vite's `server.open` does the same (its own GET of
/// the entry with `Accept: text/html`), and a sandbox boot has exactly one
/// app to serve. The streamed body is drained — the render only completes
/// when its document does — and the result says whether a response actually
/// came back so the caller can log honestly. Best effort with a generous
/// bound; a cold monorepo render is minutes on a contended sandbox.
async fn runner_render_warm(app: axum::Router) -> bool {
    use futures_util::StreamExt;
    use tower::util::ServiceExt;
    let warm = async {
        let Ok(request) = axum::http::Request::builder()
            .uri("/")
            // The warm names no port in the origin: an app
            // middleware building absolute URLs from Host sees a portless
            // localhost during the warm (the render's output is discarded, so
            // only the module caches it fills matter).
            .header(axum::http::header::HOST, "localhost")
            .header(axum::http::header::ACCEPT, "text/html")
            .body(axum::body::Body::empty())
        else {
            return false;
        };
        let Ok(response) = app.oneshot(request).await;
        let ok = response.status().is_success();
        // Drain the stream chunk by chunk and discard: the render only
        // completes when its document does, without buffering a whole
        // streamed SSR body just to throw it away.
        let mut body = response.into_body().into_data_stream();
        while let Some(chunk) = body.next().await {
            if chunk.is_err() {
                break;
            }
        }
        ok
    };
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(600), warm).await,
        Ok(true)
    )
}

/// Where the app's Start keeps its routes and generated route tree: what
/// `tanstackStart({ srcDirectory, router })` resolves to, which wins over
/// tsr.config.json under Start (see `oj_config::start_route_tree`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RoutePaths {
    dir: PathBuf,
    tree: PathBuf,
    /// The generator options Start's generator ran with, as JSON, which
    /// generate.mjs passes inline (`OJ_ROUTER_OPTIONS`).
    options: Option<String>,
    /// Start's generator ran with a `virtualRouteConfig`.
    virtual_config: bool,
    /// The router and start entries the tree's footer imports its types
    /// from (start-plugin-core's route-tree-footer), as Start resolved them.
    entries: crate::start_bundle::StartEntries,
}

impl RoutePaths {
    fn of(config: &oj_config::OjConfig, root: &Path) -> Self {
        let options = config.vite_start_router.as_ref().map(|r| &r.options);
        RoutePaths {
            dir: oj_config::start_routes_dir(config, root),
            tree: oj_config::start_route_tree(config, root),
            options: options.map(|o| serde_json::Value::Object(o.clone()).to_string()),
            virtual_config: options.is_some_and(|o| o.contains_key("virtualRouteConfig")),
            entries: crate::start_bundle::StartEntries::resolve(config, root),
        }
    }

    /// The tree comes from a virtual route config: the option, or a subtree config file.
    fn virtual_tree(&self) -> bool {
        self.virtual_config
            || list_files_under(&self.dir).iter().any(|f| {
                f.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(is_virtual_config_file)
            })
    }
}

/// router-generator's physical `isVirtualConfigFile`: a file name matching
/// `/__virtual\.[mc]?[jt]s$/`.
fn is_virtual_config_file(name: &str) -> bool {
    name.rsplit_once("__virtual.")
        .is_some_and(|(_, ext)| matches!(ext, "ts" | "js" | "mts" | "mjs" | "cts" | "cjs"))
}

/// Whether a file under the routes directory is one the generator takes for
/// a route file, by its extension (router-generator's physical
/// `getRouteNodes`), `.vue` aside.
fn is_route_file(path: &Path) -> bool {
    path.extension()
        .and_then(|x| x.to_str())
        .is_some_and(|x| matches!(x, "ts" | "tsx" | "js" | "jsx"))
}

/// The route files under `dir` (the routes directory).
fn list_route_files(dir: &Path) -> std::collections::BTreeSet<PathBuf> {
    let mut out = std::collections::BTreeSet::new();
    fn walk(dir: &Path, out: &mut std::collections::BTreeSet<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if is_route_file(&p) {
                out.insert(p);
            }
        }
    }
    walk(dir, &mut out);
    out
}

/// Every file under `dir`, whatever its name.
fn list_files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out
}

fn workspace_root(app: &Path) -> PathBuf {
    let mut best = app.to_path_buf();
    let mut cur = app;
    while let Some(parent) = cur.parent() {
        if parent.join("node_modules").is_dir() {
            best = parent.to_path_buf();
        }
        cur = parent;
    }
    best
}

/// The content type of a served file: the kinds this server serves that
/// are no asset (a stylesheet with its charset, a script, JSON, wasm), and
/// every asset type from the table the dev server and the build share.
fn asset_mime(ext: &str) -> &'static str {
    match ext {
        "css" => "text/css; charset=utf-8",
        // Vite's sirv setHeaders: the TypeScript extensions are JavaScript
        // too, not the video/mp2t their registered type says.
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" => "text/javascript",
        "json" => "application/json",
        "wasm" => "application/wasm",
        _ => oj_compiler::assets::asset_mime(ext),
    }
}

/// A document's stamp: the reloads it has (`g`, see start_reloads) and,
/// with hot updates, the hot changes it has (`h`, see
/// `HotUpdates::behind`), read by the caller before the document waits for
/// its output. Both ride the live-reload client's url to its socket.
fn document_stamp(state: &StartState, hot_has: Option<u64>) -> String {
    let reloads = state.reloads.stamp();
    match hot_has {
        Some(h) => format!("{reloads}&h={h}"),
        None => reloads,
    }
}

/// The hot changes a document rendered now has: read before it waits for
/// output that carries them, so a change landing in between can only make
/// the page reload once more, never miss it.
fn hot_has_now(state: &StartState) -> Option<u64> {
    state
        .bundler
        .hot_enabled()
        .then(|| state.bundler.hot.changes())
}

/// The live-reload client's tag, under the dev `base` prefix, with the
/// document's stamp (see start_reloads) and the document's CSP nonce when it
/// has one (see [`inject_reload_client`]), written as Vite's
/// `injectNonceAttributeTagHook` writes it on the tags it injects.
fn reload_client(url_base: &str, stamp: &str, nonce: Option<&str>, page_hmr: bool) -> String {
    // The stamp's query (`g`, then `&h=`) sits in an attribute: `&` escaped.
    let stamp = stamp.replace('&', "&amp;");
    let nonce = nonce.map_or(String::new(), |n| format!(" nonce=\"{n}\""));
    // A document a worker environment rendered runs the client module graph:
    // the dev client holds the page's socket and its HMR (page-client.js and
    // this client both read the mark, and leave the socket to it).
    let hmr = if page_hmr {
        " data-oj-hmr=\"page\""
    } else {
        ""
    };
    format!(
        "<script type=\"module\" src=\"{url_base}/@oj-start/live-reload.js?g={stamp}\"{nonce}{hmr}></script>"
    )
}

/// The nonce a document's own `<script>` tags carry, read off the body as it
/// streams past. Start writes the router's `ssr.nonce` on every script tag it
/// renders (@tanstack/react-router's `Scripts` and `Asset`, and router-core's
/// `injectScript` in ssr/ssr-server.ts, which writes it single-quoted), so
/// the first script tag with one names the nonce the page's policy accepts.
/// A tag may straddle two chunks: the bytes from an unclosed `<` are kept for
/// the next one, dropped past [`ScriptNonceScan::CARRY_MAX`] so a stray `<`
/// in an inline script's text never grows the carry without end.
#[derive(Default)]
struct ScriptNonceScan {
    carry: Vec<u8>,
    found: Option<String>,
}

impl ScriptNonceScan {
    const CARRY_MAX: usize = 4096;

    fn feed(&mut self, chunk: &[u8]) {
        if self.found.is_some() {
            return;
        }
        // Scanned where it is, unless the last chunk left a tag open: then
        // the kept bytes and this chunk are read as one.
        let joined;
        let buf: &[u8] = if self.carry.is_empty() {
            chunk
        } else {
            let mut kept = std::mem::take(&mut self.carry);
            kept.extend_from_slice(chunk);
            joined = kept;
            &joined
        };
        let mut at = 0;
        while let Some(lt) = script_open(buf, at) {
            let Some(gt) = tag_end(&buf[lt..]) else {
                self.keep(&buf[lt..]);
                return;
            };
            let tag = String::from_utf8_lossy(&buf[lt..lt + gt]);
            if let Some(nonce) = oj_server::html_tag_attr(&tag, "nonce").filter(|n| !n.is_empty()) {
                self.found = Some(nonce.to_string());
                return;
            }
            at = lt + gt + 1;
        }
        // A chunk ending inside a tag's name (`<scr`), or in any tag the next
        // chunk closes: from the last `<` no `>` follows.
        if let Some(lt) = buf[at..].iter().rposition(|&b| b == b'<') {
            let rest = &buf[at + lt..];
            if !rest.contains(&b'>') {
                self.keep(rest);
            }
        }
    }

    fn keep(&mut self, rest: &[u8]) {
        if rest.len() <= Self::CARRY_MAX {
            self.carry = rest.to_vec();
        }
    }

    fn nonce(&self) -> Option<&str> {
        self.found.as_deref()
    }
}

/// The offset of the next `<script` start tag at or after `from`: the name
/// in any case, ended by whitespace, `>` or `/`, or by the buffer (a tag the
/// next chunk continues). Every document passes through here whole when it
/// has no nonce, so the search goes from `<` to `<` rather than byte by byte.
fn script_open(buf: &[u8], from: usize) -> Option<usize> {
    const NAME: &[u8] = b"script";
    let mut i = from;
    while let Some(lt) = buf.get(i..)?.iter().position(|&b| b == b'<') {
        let name = i + lt + 1;
        let found = buf.get(name..name + NAME.len())?;
        if found.eq_ignore_ascii_case(NAME)
            && buf
                .get(name + NAME.len())
                .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
        {
            return Some(i + lt);
        }
        i = name;
    }
    None
}

/// The offset of the `>` that ends the start tag `tag` begins with: one
/// inside a quoted attribute value (`data-x="a>b"`) is the value's.
fn tag_end(tag: &[u8]) -> Option<usize> {
    let mut quote = None;
    for (i, &b) in tag.iter().enumerate() {
        match (quote, b) {
            (None, b'"' | b'\'') => quote = Some(b),
            (None, b'>') => return Some(i),
            (Some(q), _) if q == b => quote = None,
            _ => {}
        }
    }
    None
}

/// The Start watcher's first batch: what moved under the boot bundle before
/// the watcher was up (`boot_changes`), and the sender documents wait on.
struct BootBatch {
    moved: std::collections::HashSet<PathBuf>,
    added: std::collections::HashSet<PathBuf>,
    done: tokio::sync::oneshot::Sender<()>,
}

/// The contents each file of the boot batch had when the batch was queued
/// (none: no file), which the boot's rebuild then read. An event the watcher
/// had queued for one of them reports those same contents.
#[derive(Default)]
struct BootCovered(std::collections::HashMap<PathBuf, Option<blake3::Hash>>);

impl BootCovered {
    fn of(paths: &std::collections::HashSet<PathBuf>) -> Self {
        Self(
            paths
                .iter()
                .map(|p| (p.clone(), Self::contents(p)))
                .collect(),
        )
    }

    fn contents(path: &Path) -> Option<blake3::Hash> {
        std::fs::read(path).ok().map(|bytes| blake3::hash(&bytes))
    }

    /// Takes out of `paths`, a batch of watcher events, the files that are
    /// still as the boot batch had them. A file is asked about once: its
    /// next event is a save of its own, whatever it wrote.
    fn drop_covered(&mut self, paths: &mut std::collections::HashSet<PathBuf>) {
        if self.0.is_empty() {
            return;
        }
        paths.retain(|p| match self.0.remove(p) {
            Some(at_boot) => Self::contents(p) != at_boot,
            None => true,
        });
    }
}

/// One rebundle run's inputs, handed from the watcher thread to the coalescing
/// rebundle worker. Batches landing while a rebundle is in flight merge into
/// the single pending run (paths union), so at most one run ever queues.
#[derive(Default)]
struct PendingRebundle {
    /// Every changed path of the merged batches (relevant and not), for the
    /// regen decisions; the HMR gate recorded them at the watcher event.
    paths: std::collections::HashSet<PathBuf>,
    /// The glob importers the batches' created and deleted files re-expand
    /// (`glob_importers_hit`): changed modules for the server graphs, though
    /// no file of theirs was written.
    globbed: std::collections::HashSet<PathBuf>,
    /// The worker-invalidate sends (early and settled) in flight for the
    /// merged batches: this run's browser reload waits for them, so a reload
    /// never lands while the worker environments still hold stale modules,
    /// and their replies say whether any worker graph actually served a
    /// changed module.
    invalidates: Vec<tokio::task::JoinHandle<bool>>,
    /// The newest merged batch number: its done-frame clears the editor pill.
    batch: u64,
    /// A runner document is about to hand pages the bundle that edits left
    /// stale (`bundle_deferred`): rebundle whatever the paths say.
    force: bool,
    /// The watcher told of this run: the editor has its progress frame, the
    /// gate holds its paths, a flush landing now is a run's to apply. Not
    /// so for the generated tree's own event queued alone, which the worker
    /// announces itself when the tree was edited and drops otherwise.
    announced: bool,
    /// Signalled once this run completes.
    done: Vec<tokio::sync::oneshot::Sender<()>>,
}

/// Spawn one worker-environment invalidate for a batch's relevant paths, off
/// the watcher thread. Returns the send's handle (None: no plugin middleware,
/// or nothing relevant) so the settled call site can make the browser reload
/// wait on it; the changed-paths Vec is only built once the port guard passed,
/// so non-Cloudflare sessions pay nothing per event.
fn spawn_mw_invalidate(
    rt: &tokio::runtime::Handle,
    state: &StartState,
    paths: &std::collections::HashSet<PathBuf>,
    created: &std::collections::HashSet<PathBuf>,
) -> Option<tokio::task::JoinHandle<bool>> {
    let port = state.plugin_serve.mw_port()?;
    let changed: Vec<(String, &'static str)> = paths
        .iter()
        .filter(|p| watch_relevant(p, &state.routes.tree))
        .map(|p| (p.to_string_lossy().into_owned(), change_type(p, created)))
        .collect();
    if changed.is_empty() {
        return None;
    }
    Some(rt.spawn(async move { oj_server::notify_plugin_mw_invalidate(port, &changed).await }))
}

/// The last successful bundle's input set (closure.json, start_bundle::dev).
/// Empty on any read or parse failure: unknown always rebundles.
fn load_client_closure(cache: &Path) -> std::collections::HashSet<PathBuf> {
    std::fs::read_to_string(cache.join("closure.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<PathBuf>>(&s).ok())
        .map(|v| v.into_iter().collect())
        .unwrap_or_default()
}

/// Every glob call the last bundle expanded, with Vite's matcher for each.
fn load_client_glob_scopes(cache: &Path) -> Vec<oj_compiler::glob::GlobMatcher> {
    load_glob_calls(&cache.join("glob-scopes.json"))
        .iter()
        .map(oj_compiler::glob::GlobCall::matcher)
        .collect()
}

/// Every glob call the last bundle expanded, by the module that expands it
/// (an entry's `importer`). A cache written before the importer was recorded
/// contributes nothing here: its globs still gate the rebundle.
fn load_client_glob_importers(cache: &Path) -> Vec<(PathBuf, oj_compiler::glob::GlobMatcher)> {
    let Some(entries) = std::fs::read_to_string(cache.join("glob-scopes.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(&s).ok())
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|e| {
            let importer = PathBuf::from(e.get("importer")?.as_str()?);
            let call = oj_compiler::glob::GlobCall::from_json(e)?;
            Some((importer, call.matcher()))
        })
        .collect()
}

/// The glob calls a bundle expanded, as the client bundle writes them beside
/// the closure (Vite's resolved patterns and options, see
/// `oj_compiler::glob::GlobCall`). Missing or unreadable is an empty list:
/// the closure check still rebundles for every known input, and the
/// bundle-ok flag for every failed one.
fn load_glob_calls(file: &Path) -> Vec<oj_compiler::glob::GlobCall> {
    let Some(entries) = std::fs::read_to_string(file)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(&s).ok())
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|e| match e.as_str() {
            // A cache an older oj wrote holds scan bases: anything under one.
            Some(base) => Some(oj_compiler::glob::GlobCall {
                patterns: vec![format!("{base}/**")],
                exhaustive: true,
                case_sensitive: true,
            }),
            None => oj_compiler::glob::GlobCall::from_json(e),
        })
        .collect()
}

/// A file a bundled glob matches but the bundle never read is one the glob's
/// expansion grows by (the one way a NEW file changes a bundle whose inputs
/// all resolved), however the watcher reported it: a file renamed into place
/// arrives as a rename, and chokidar calls any path it did not know an add.
/// Plain dev's glob importers use the same rule. The watcher spelling or its
/// real path, like the closure check.
fn added_to_glob(
    scopes: &[oj_compiler::glob::GlobMatcher],
    closure: &std::collections::HashSet<PathBuf>,
    p: &Path,
) -> bool {
    if scopes.is_empty() || closure.contains(p) || !p.is_file() {
        return false;
    }
    let real = std::fs::canonicalize(p).ok();
    if real.as_ref().is_some_and(|r| closure.contains(r)) {
        return false;
    }
    let matched = |p: &Path| {
        let file = p.to_string_lossy().replace('\\', "/");
        scopes.iter().any(|g| g.is_match(&file))
    };
    matched(p) || real.is_some_and(|r| matched(&r))
}

/// A file a bundled glob matched that is gone from disk: its importer's
/// expansion shrinks, the other way a file that is not an edit changes a
/// bundle. The bundler's engine has no module for a `?raw` or `?url` member
/// by its bare path, so the closure alone cannot tell; the glob can.
fn gone_from_glob(scopes: &[oj_compiler::glob::GlobMatcher], p: &Path) -> bool {
    if scopes.is_empty() || p.exists() {
        return false;
    }
    let file = p.to_string_lossy().replace('\\', "/");
    scopes.iter().any(|g| g.is_match(&file))
}

/// The modules whose `import.meta.glob` a created or deleted file of `paths`
/// matches: they re-expand, as plain dev's glob importers do and as Vite's
/// import-glob `hotUpdate` adds them to the update. A file that exists and
/// the bundle already read is an edit, which changes no expansion.
fn glob_importers_hit(
    importers: &[(PathBuf, oj_compiler::glob::GlobMatcher)],
    closure: &std::collections::HashSet<PathBuf>,
    paths: &std::collections::HashSet<PathBuf>,
) -> Vec<PathBuf> {
    if importers.is_empty() {
        return Vec::new();
    }
    let mut hit: Vec<PathBuf> = Vec::new();
    for p in paths {
        let known = closure.contains(p)
            || std::fs::canonicalize(p).is_ok_and(|real| closure.contains(&real));
        if p.exists() && known {
            continue;
        }
        let file = p.to_string_lossy().replace('\\', "/");
        for (importer, matcher) in importers {
            if matcher.is_match(&file) && !hit.contains(importer) {
                hit.push(importer.clone());
            }
        }
    }
    hit.sort();
    hit
}

/// The files the watcher knows, as chokidar's watched set: the boot scan
/// (`oj_server::watched_files`) plus every file an event has named since,
/// keyed by real path. Chokidar calls an event for a path it knows a change,
/// whatever the OS reported (an atomic save's rename onto a live file, an
/// unlink and recreate inside its atomic window, FSEvents' sticky created
/// flag), and an add for one it did not: a file renamed into place, or one
/// inside a directory that appeared (the shared watcher's synthesized
/// creates).
struct KnownFiles(std::collections::HashSet<PathBuf>);

impl KnownFiles {
    fn key(p: &Path) -> PathBuf {
        std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    }

    /// The paths `ev` adds: a create or a rename's target the watcher did
    /// not know. Every file `ev` names is known from here on.
    fn adds(&mut self, ev: &notify::Event) -> Vec<PathBuf> {
        let adding = matches!(
            ev.kind,
            notify::EventKind::Create(_)
                | notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
        );
        ev.paths
            .iter()
            .filter(|p| p.is_file() && self.0.insert(Self::key(p)) && adding)
            .cloned()
            .collect()
    }

    /// A settled batch's paths gone from disk are unknown again, as chokidar
    /// drops a path on unlink: recreating one later is an add.
    fn forget_gone(&mut self, paths: &std::collections::HashSet<PathBuf>) {
        for p in paths.iter().filter(|p| !p.exists()) {
            self.0.remove(p);
            if let Some(real) = p.parent().and_then(|d| std::fs::canonicalize(d).ok()) {
                if let Some(name) = p.file_name() {
                    self.0.remove(&real.join(name));
                }
            }
        }
    }
}

/// The files a stored generation's globs expand to today that its closure
/// could hold: the client bundle leaves the generated route tree and its own
/// directory (`cache`) out of closure.json, so a glob reaching them has not
/// grown, or every restore of such an app would miss.
fn restorable_glob_members(scopes: &Path, cache: &Path) -> Vec<PathBuf> {
    let left_out = crate::start_bundle::dev::left_out_of_closure(cache);
    load_glob_calls(scopes)
        .iter()
        .flat_map(oj_compiler::glob::GlobCall::files)
        .filter(|f| !left_out(f))
        .collect()
}

/// Tests stretch the moment between the watcher's start and the boot scan
/// (`OJ_BOOT_SCAN_DELAY_MS`), where a save is both in the scan and an event
/// queued for the watcher.
fn boot_scan_delay_for_tests() {
    if let Some(delay) = std::env::var("OJ_BOOT_SCAN_DELAY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(delay));
    }
}

/// What changed before the watcher covered the root, as (moved, created):
/// under the boot bundle, its files saved since it read them (or its
/// restore verified them) and the files its globs match today that it never
/// read, as the restore's own glob check finds them; under the routes
/// directory, what moved since the boot's route tree was generated from it
/// (a route created while the server booted is in no closure, and reaches
/// the client only through a tree generated again). A route of the bundle
/// saved since is the bundle's own question, answered by its bytes: the
/// directory's state tells a file written again with the same bytes from a
/// save, the bundle's digest does not.
fn boot_changes(
    state: &StartState,
    cache: &Path,
) -> (
    std::collections::HashSet<PathBuf>,
    std::collections::HashSet<PathBuf>,
) {
    let mut moved: std::collections::HashSet<PathBuf> =
        state.bundler.moved_inputs().into_iter().collect();
    let mut added = std::collections::HashSet::new();
    let inputs = state.bundler.input_files();
    if let Some((then, failed)) = state.route_tree.generated_from() {
        let now = route_files_state(&state.routes.dir);
        for path in routes_moved_since(&then, failed, &now) {
            if !then.contains_key(&path) {
                added.insert(path);
            } else if failed || !now.contains_key(&path) || !inputs.contains(&path) {
                moved.insert(path);
            }
        }
    }
    if inputs.is_empty() {
        return (moved, added);
    }
    let scopes = state
        .client_glob_scopes
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    added.extend(
        restorable_glob_members(&cache.join("glob-scopes.json"), cache)
            .into_iter()
            .filter(|f| added_to_glob(&scopes, &inputs, f)),
    );
    (moved, added)
}

/// Whether the client bundle hot-updates, given the editor's gate (`Some`
/// with its full-reload mode) or none. Only a full-reload gate turns hot
/// updates off: its releases reload the pages anyway.
fn hot_under_gate(gate_full_reload: Option<bool>) -> bool {
    gate_full_reload != Some(true)
}

/// Whether a batch can change the client bundle: a path in the closure (the
/// watcher spelling, or its real path, since the bundler records resolved
/// paths), a new file a bundled glob matches, a failed previous bundle, or
/// no closure to consult. A new file anywhere else is ignored, as Vite
/// ignores adds its module graphs and glob importers never reach: a new
/// file that would shadow an existing import's resolution lands when that
/// importer changes or a bundle fails, there as here.
fn client_bundle_affected(state: &StartState, paths: &[PathBuf]) -> bool {
    if !state.bundle_ok.load(std::sync::atomic::Ordering::SeqCst) {
        return true;
    }
    let closure = state
        .client_closure
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if closure.is_empty() {
        return true;
    }
    if paths.iter().any(|p| {
        closure.contains(p) || std::fs::canonicalize(p).is_ok_and(|real| closure.contains(&real))
    }) {
        return true;
    }
    let scopes = state
        .client_glob_scopes
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    paths
        .iter()
        .any(|p| added_to_glob(&scopes, &closure, p) || gone_from_glob(&scopes, p))
}

/// A batch's paths the client bundle reads: those in the closure (as it
/// spells them) and new files a bundled glob matches. Everything, when there
/// is no closure to consult. The bundler's engine rebuilds in full for one it
/// does not know as a module.
fn client_inputs(state: &StartState, paths: &[PathBuf]) -> Vec<PathBuf> {
    let closure = state
        .client_closure
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if closure.is_empty() || !state.bundle_ok.load(std::sync::atomic::Ordering::SeqCst) {
        return paths.to_vec();
    }
    let scopes = state
        .client_glob_scopes
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut inputs = Vec::new();
    for p in paths {
        if closure.contains(p) {
            inputs.push(p.clone());
        } else if let Some(real) = std::fs::canonicalize(p)
            .ok()
            .filter(|r| closure.contains(r))
        {
            inputs.push(real);
        } else if added_to_glob(&scopes, &closure, p) || gone_from_glob(&scopes, p) {
            inputs.push(p.clone());
        }
    }
    inputs
}

/// The files the regen steps write, which the watcher deliberately never
/// forwards: routeTree.gen events are filtered (`watch_relevant`) to stop
/// generator-feedback rebuild loops, and the server-fn resolver lives in the
/// cache dir the watcher does not even see. The rebundle worker snapshots
/// their content hashes around a run and pushes the ones the run actually
/// rewrote to the worker environments itself.
fn regen_output_files(tree: &Path, cache: &Path) -> [PathBuf; 2] {
    [tree.to_path_buf(), cache.join("server-fn-resolver.mjs")]
}

/// The regen outputs whose content moved past their `Pushed` baseline (what
/// the worker environments last saw), as invalidate changes; the baseline
/// takes the current content.
fn changed_regen_outputs(
    files: &[PathBuf],
    content: &oj_server::ContentIndex,
) -> Vec<(String, &'static str)> {
    use oj_server::Baseline::Pushed;
    files
        .iter()
        .filter(|f| {
            let last = content.baseline(f, Pushed);
            let current = content.settle(f, Pushed);
            match last {
                Some(last) => current != last,
                // Never seen (a config change moved the tree): only a file
                // that exists is a change worth pushing.
                None => current.is_some(),
            }
        })
        .map(|f| (f.to_string_lossy().into_owned(), "update"))
        .collect()
}

fn spawn_start_watcher(
    root: PathBuf,
    cache: PathBuf,
    state: Arc<StartState>,
    rx: std::sync::mpsc::Receiver<notify::Event>,
    mut boot: Option<BootBatch>,
) {
    let rt = tokio::runtime::Handle::current();
    let pending = Arc::clone(&state.rebundles);
    let wake = Arc::clone(&state.rebundle_wake);
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // The start entry's presence is a config-time input: upstream resolves
    // `#tanstack-start-entry` once in its plugin's `config` hook, and oj
    // probes it once per StartHost and per bundle run. A `src/start.*` that
    // appears or disappears mid-session would otherwise half-apply (the next
    // unrelated rebundle re-probes for the client while the SSR alias stays
    // fixed until restart), so a flip of the probed answer restarts the dev
    // server, as a config edit does. Edits to an existing entry are ordinary
    // module changes and never flip this.
    let watch_root = root.clone();
    let boot_entry = crate::start_host::app_start_entry(&watch_root);
    rt.spawn(refresh_worker(
        root.clone(),
        cache.clone(),
        Arc::clone(&state),
    ));
    rt.spawn(rebundle_worker(
        root,
        cache,
        Arc::clone(&state),
        Arc::clone(&pending),
        Arc::clone(&wake),
        Arc::clone(&shutdown),
    ));
    // Ends the rebundle worker when the watcher thread exits (the feed
    // disconnected), so it does not idle forever holding the state.
    struct StopWorker(Arc<std::sync::atomic::AtomicBool>, Arc<tokio::sync::Notify>);
    impl Drop for StopWorker {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            self.1.notify_one();
        }
    }
    let stop_worker = StopWorker(Arc::clone(&shutdown), Arc::clone(&wake));
    // The watcher thread only receives, classifies, settles and hands batches
    // off; it never blocks on a rebundle or an HTTP send (Vite's chokidar
    // callbacks run per event too). A second edit landing while the first
    // edit's rebundle is in flight is invalidated promptly instead of queueing
    // behind the bundler.
    std::thread::spawn(move || {
        use std::sync::mpsc::RecvTimeoutError;

        let _stop_worker = stop_worker;
        let mut batch = 0u64;
        // Attribute-only events (the atime update a read causes on Linux) are
        // not changes: the client rebundle reads every source file, which
        // otherwise looked like an edit of every source file and rebuilt again.
        let mut changes = oj_server::ContentChanges::new();
        // Scanned once the boot batch is queued; events queue on the feed
        // meanwhile (a file created during it can read as known, as in chokidar).
        let mut known: Option<KnownFiles> = None;
        // The boot batch's files as they were when it was queued.
        let mut covered = BootCovered::default();
        loop {
            if boot.is_none() && known.is_none() {
                known = Some(KnownFiles(oj_server::watched_files(&watch_root)));
                state.flush_timing.watcher_armed();
            }
            let mut created: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
            // What moved under the boot bundle before the watcher was up
            // reached no event: it is the first batch, or the client would
            // keep the bundle from before it while the server renders it.
            let mut boot_done = None;
            let first_batch = boot.take().map(|b| {
                created.extend(b.added.iter().cloned());
                boot_done = Some(b.done);
                let paths: std::collections::HashSet<PathBuf> =
                    b.moved.into_iter().chain(b.added).collect();
                covered = BootCovered::of(&paths);
                paths
            });
            let at_boot = first_batch.is_some();
            let mut paths: std::collections::HashSet<PathBuf> = if let Some(paths) = first_batch {
                paths
            } else {
                // The boot's revalidation asks whether this thread is caught
                // up with its feed (`FlushTiming::watcher_caught_up`): idle
                // while waiting on an empty one, not from the first event in
                // hand.
                let first = match rx.try_recv() {
                    Ok(ev) => Ok(ev),
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        state.flush_timing.watcher_idle(true);
                        rx.recv()
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                };
                state.flush_timing.watcher_idle(false);
                match first {
                    Ok(ev) => {
                        created.extend(known.as_mut().map(|k| k.adds(&ev)).unwrap_or_default());
                        changes.changed_paths(&ev).into_iter().collect()
                    }
                    Err(_) => break,
                }
            };
            // A request can arrive milliseconds after a save: invalidate the
            // worker environments on the first raw event, before the settle
            // window and the rebuild, so a fast follow-up document is not
            // rendered from stale modules. The settled batch is invalidated
            // again below; the host dedups by content identity, so the repeat
            // send only costs work when a write landed inside the settle
            // window and actually changed content. The OS watcher's own
            // delivery latency is the remaining, unclosable window. The
            // handle is kept: the host's reply says whether a worker graph
            // matched, and the dedup means the settled send alone can read
            // as a miss for a change this early send already carried.
            let early_invalidate = spawn_mw_invalidate(&rt, &state, &paths, &created);
            // The boot batch is queued at once; later events are the next one's.
            if let Some(known) = known.as_mut() {
                loop {
                    match rx.recv_timeout(std::time::Duration::from_millis(50)) {
                        Ok(ev) => {
                            created.extend(known.adds(&ev));
                            paths.extend(changes.changed_paths(&ev));
                        }
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                known.forget_gone(&paths);
                // A save made after the watcher started and before the boot
                // scan is in the boot batch and is an event queued here: the
                // boot's rebuild read it, so it is no change to build or
                // reload for again. Vite's watcher, created with
                // `ignoreInitial`, has no such second report of a file.
                covered.drop_covered(&mut paths);
            }
            if paths.is_empty() {
                continue;
            }
            if paths.iter().any(|p| start_entry_candidate(p))
                && crate::start_host::app_start_entry(&watch_root) != boot_entry
            {
                state.restarter.request_unchecked("the start entry changed");
            }
            // Rebuild only on a real source-file change. Ignore the generated
            // route tree and its atomic-write temp siblings, plus bare directory
            // events (Linux inotify emits a parent-dir event alongside the file
            // write, which would otherwise slip past a filename-only filter and
            // retrigger the generator on every reload). The tree counts when
            // it no longer reads as the generator wrote it (a hand edit): the
            // batch regenerates it and the server graphs drop the module, as
            // the router-generator plugin runs on its own file under Vite.
            // Which of the two an event for the tree is, the rebundle worker
            // tells (`without_own_tree_write`): it runs the generations, and
            // this thread's settle window can end before the one that wrote
            // the tree has recorded it. So the tree alone is queued for the
            // worker's look, with no hold, frame or invalidate, which the
            // worker takes up when the tree was edited.
            if !paths.iter().any(|p| watch_relevant(p, &state.routes.tree)) {
                if paths.contains(&state.routes.tree) && state.route_tree.tree_recorded() {
                    let mut slot = pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let run = slot.get_or_insert_with(PendingRebundle::default);
                    if run.paths.is_empty() {
                        batch += 1;
                        run.batch = batch;
                    }
                    run.paths.insert(state.routes.tree.clone());
                    drop(slot);
                    wake.notify_one();
                }
                continue;
            }
            // The gate holds at the watcher event, as plain dev does
            // (watch.rs): the editor flushes right after its writes, usually
            // while the rebuild below still runs, and a hold taken only at
            // rebuild end would wait out the cap for a flush that already
            // happened, serving the previous bundle for minutes.
            state.flush_timing.watcher_change();
            // Writes from before this process are owed no editor flush: the
            // boot batch is not held for one.
            if let Some(gate) = state.gate.as_ref().filter(|_| !at_boot) {
                let batch_paths: Vec<PathBuf> = paths.iter().cloned().collect();
                gate.hold_reload(&batch_paths);
            }
            // Narrate the compile batch to the editor: "Applying changes…" while
            // it rebuilds; the rebundle worker sends the done-frame so the pill
            // clears.
            batch += 1;
            let _ = state.ws_tx.send(
                state
                    .update_progress
                    .frame(batch, "watch", 0, 0, None, false),
            );
            // A file created or deleted under a module's `import.meta.glob`
            // re-expands that module: an edit of it as far as every server
            // graph is concerned, though its file was not written.
            let globbed: std::collections::HashSet<PathBuf> = {
                let importers = state
                    .client_glob_importers
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let closure = state
                    .client_closure
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                glob_importers_hit(&importers, &closure, &paths)
                    .into_iter()
                    .collect()
            };
            for importer in &globbed {
                let shown = importer.strip_prefix(&watch_root).unwrap_or(importer);
                oj_server::log_info!("start", "glob importer {} re-expanded", shown.display());
            }
            // Invalidate the plugin's worker DevEnvironments so a Cloudflare
            // app re-renders with the changed modules (not stale SSR). Spawned
            // promptly per settled batch, never behind an in-flight rebundle;
            // the rebundle worker awaits it before that run's browser reload.
            let invalidate = if globbed.is_empty() {
                spawn_mw_invalidate(&rt, &state, &paths, &created)
            } else {
                let with_importers: std::collections::HashSet<PathBuf> =
                    paths.union(&globbed).cloned().collect();
                spawn_mw_invalidate(&rt, &state, &with_importers, &created)
            };
            if state.lazy_runner() {
                state
                    .runner_dirty
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            {
                let mut slot = pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let run = slot.get_or_insert_with(PendingRebundle::default);
                run.paths.extend(paths.iter().cloned());
                run.globbed.extend(globbed);
                run.invalidates.extend(early_invalidate);
                run.invalidates.extend(invalidate);
                run.batch = batch;
                run.announced = true;
                run.done.extend(boot_done.take());
            }
            wake.notify_one();
        }
    });
}

/// The coalescing rebundle worker: route-tree/server-fn regeneration and the
/// client rebundle run here, off the watcher thread. Batches landing mid-run
/// merge into the one pending run that starts when the current one finishes
/// (never more than one queued); the browser reload still fires once per
/// completed rebundle, after that run's settled invalidates, as before.
async fn rebundle_worker(
    root: PathBuf,
    cache: PathBuf,
    state: Arc<StartState>,
    pending: Arc<std::sync::Mutex<Option<PendingRebundle>>>,
    wake: Arc<tokio::sync::Notify>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
) {
    let routes = state.routes.clone();
    // Each route file's server-only shape, for the edits that flip it, as
    // the boot's tree was generated from them: a route saved since (while
    // the server booted, which no event reports) is left out, so the boot
    // batch, which names it, reads its shape as a change and generates.
    let shapes = {
        let dir = routes.dir.clone();
        let then = state.route_tree.generated_from();
        let seeded = tokio::task::spawn_blocking(move || {
            let now = route_files_state(&dir);
            route_shapes(&match then {
                Some((then, _)) => routes_as_generated(&then, &now),
                None => list_route_files(&dir),
            })
        })
        .await
        .unwrap_or_default();
        Arc::new(std::sync::Mutex::new(seeded))
    };
    loop {
        let run = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(run) = run else {
            // A pending run left by the exiting watcher still completes; the
            // worker ends only once the queue is drained.
            if shutdown.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            wake.notified().await;
            continue;
        };
        let mut paths: Vec<PathBuf> = run.paths.into_iter().collect();
        // The generated tree's own event, decided here, behind the
        // generation that wrote it: oj's write is left out of the batch, a
        // hand edit stays in it and regenerates below.
        let tree_edited = if paths.contains(&routes.tree) {
            let dev_tree = Arc::clone(&state.route_tree);
            let tree = routes.tree.clone();
            let mut had = std::mem::take(&mut paths);
            let (edited, kept) = tokio::task::spawn_blocking(move || {
                let edited = without_own_tree_write(&mut had, &tree, &dev_tree);
                (edited, had)
            })
            .await
            .unwrap_or_default();
            paths = kept;
            edited
        } else {
            false
        };
        // Nothing of the batch is a change (oj's tree write alone): no run,
        // nothing for the pages, the server graphs or the editor. What the
        // batch carries is still answered, and a batch the watcher announced
        // to the editor is finished for it, or its progress pill never
        // clears.
        if paths.is_empty() && run.globbed.is_empty() && !run.force {
            for handle in run.invalidates {
                let _ = handle.await;
            }
            let more = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some();
            if state.flush_timing.run_ended(more) {
                release_gate_flush(&state);
            }
            if run.announced {
                let _ = state.ws_tx.send(state.update_progress.frame(
                    run.batch,
                    "watch",
                    0,
                    client_module_count(&cache),
                    Some(0),
                    true,
                ));
            }
            for done in run.done {
                let _ = done.send(());
            }
            continue;
        }
        // A hand edit of the tree queued alone: told of now, as the watcher
        // tells of a batch at its event.
        if tree_edited && !run.announced {
            state.flush_timing.watcher_change();
            if let Some(gate) = state.gate.as_ref() {
                gate.hold_reload(std::slice::from_ref(&routes.tree));
            }
            let _ = state.ws_tx.send(
                state
                    .update_progress
                    .frame(run.batch, "watch", 0, 0, None, false),
            );
        }
        // The server graphs' changed files: the batch's, and the glob
        // importers its created and deleted files re-expand.
        let served: Vec<PathBuf> = paths.iter().chain(run.globbed.iter()).cloned().collect();
        // What the editor hears if the pages take this in place, stamped as
        // the run takes the files up (Vite stamps an event as it takes it up).
        let editor_update = editor_update_frame(&root, &routes.tree, &served);
        let regen_files = regen_output_files(&routes.tree, &cache);
        // The gate: a batch whose paths miss the last bundle's input closure
        // cannot change the client bundle (rollup watch semantics; Vite only
        // acts on files its module graphs know). Regen checks still run below
        // either way: a server fn can live in a file the client never
        // imports, since the resolver scans all of src.
        // A `tsconfig.json` too: its `paths` may send the bundle's imports to
        // other files (Vite's reloadOnTsconfigChange drops every module graph).
        let needs_bundle = run.force
            || client_bundle_affected(&state, &paths)
            || paths.iter().any(|p| is_tsconfig_json(p));
        let inputs = client_inputs(&state, &paths);
        let pages_run_bundle = state.pages_run_bundle();
        let no_invalidates_sent = run.invalidates.is_empty();
        let client = {
            let (r, c, m) = (root.clone(), cache.clone(), state.mode.clone());
            let env = Arc::clone(&state.script_env);
            let bundler = Arc::clone(&state.bundler);
            let changed: Vec<PathBuf> = paths.clone();
            let generation = state.bundler.hot.generation();
            let deferral = Arc::clone(&state);
            let shapes = Arc::clone(&shapes);
            let routes = routes.clone();
            let dev_tree = Arc::clone(&state.route_tree);
            // Every batch, bundled or not: a style edit the gate passes over
            // must still recompile at the next bundle.
            bundler.note_changes(&changed);
            tokio::task::spawn_blocking(move || {
                // Listed again every batch, whatever paths it names, and
                // held against the tree's last generation, not the last
                // run: a route file the watcher never reported (a copy the
                // editor made under a name it was not watching yet, one
                // created while the server booted) is a change to the routes
                // until a generation takes it up.
                let state_now = route_files_state(&routes.dir);
                let RouteTreeCheck {
                    routes_changed,
                    stale,
                } = dev_tree.check(&state_now);
                // An edit that flips a route's only-`server` shape moves it in
                // or out of the client's tree: Start invalidates the tree and
                // reloads the client only then (its generator plugin's
                // afterTransform). Other edits leave the tree as it is.
                let shape_flipped = {
                    let mut known = shapes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut flipped = false;
                    let is_route = |p: &&PathBuf| is_route_file(p) && state_now.contains_key(*p);
                    for p in changed.iter().filter(is_route) {
                        if let Some(now) = route_shape(p) {
                            flipped |= known.insert(p.clone(), now) != Some(now);
                        }
                    }
                    flipped
                };
                let client_tree = c.join(crate::start_bundle::CLIENT_ROUTE_TREE);
                let client_tree_before = std::fs::read(&client_tree).ok();
                // Stale: the route files moved, or the last generation failed
                // and anything under the directory did (the fix need change
                // neither the set of routes nor a shape). Or the tree itself
                // was edited by hand (`tree_edited`, read at the head of the
                // run): the generator rewrites its own file, as the
                // router-generator plugin does for a change to it.
                if shape_flipped || stale || tree_edited {
                    // The generator's verdict on the routes, as the router
                    // plugin logs it under Vite: the tree of the last
                    // generation serves until the route files change.
                    if let Err(e) = generate_dev_route_tree(&dev_tree, &r, &routes, &c, &env, None)
                    {
                        if e.is::<RouteTreeError>() {
                            oj_server::log_warn!("start", "{e}");
                            oj_server::log_warn!(
                                "start",
                                "serving with the route tree of the last generation until the route files change"
                            );
                        } else {
                            oj_server::log_error!("start", "route tree generation failed: {e:#}");
                        }
                    }
                }
                let client_tree_changed = std::fs::read(&client_tree).ok() != client_tree_before;
                let mut inputs = inputs;
                if client_tree_changed {
                    inputs.push(routes.tree.clone());
                }
                // A batch that may have changed the resolver regenerates it;
                // one that only may have (a tsconfig, a module its scan
                // read, a removed file) counts as a change when the resolver
                // it gets is another. Counted on the trigger alone, a temp
                // file that came and went beside an edit reloaded the page
                // the edit would have patched in place.
                let trigger = server_fn_trigger(&r, &c, &changed);
                let resolver_changed = refresh_server_fn_resolver(&r, &c, trigger, routes_changed);
                // Vite's reloadOnTsconfigChange: a `tsconfig.json` clears
                // every environment's modules and reloads the page, whatever
                // it holds and whatever the resolver made of it.
                let server_fn_changed =
                    resolver_changed || changed.iter().any(|p| is_tsconfig_json(p));
                // A route-set change rewrites the generated tree, a bundled
                // input, even when the triggering paths missed the closure.
                // Nothing to bring current while no page runs the bundle; a
                // runner document that loaded it since (it marks the bundle
                // loaded before it looks for a deferral) still gets it.
                let wants = needs_bundle || routes_changed || client_tree_changed;
                let bundling = wants
                    && (pages_run_bundle || {
                        deferral
                            .bundle_deferred
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        deferral
                            .bundle_loaded
                            .load(std::sync::atomic::Ordering::SeqCst)
                    });
                // Name what trips an actual rebundle: a feedback loop (a build
                // output echoing into the watcher) is invisible without the
                // paths, and only the first few are needed to see it. A batch
                // the gate passes over stays silent, as Vite stays silent for
                // events its graphs never reach.
                if bundling {
                    let mut named: Vec<&std::path::Path> = changed
                        .iter()
                        .filter(|p| watch_relevant(p, &routes.tree))
                        .map(|p| p.as_path())
                        .collect();
                    named.sort();
                    let shown = named
                        .iter()
                        .take(3)
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let more = named.len().saturating_sub(3);
                    if more > 0 {
                        oj_server::log_info!("start", "rebuilding for {shown} (+{more} more)");
                    } else {
                        oj_server::log_info!("start", "rebuilding for {shown}");
                    }
                }
                let outcome = match bundling.then(|| bundler.bundle(&inputs, false)) {
                    None => ClientRun::Skipped,
                    Some(Ok(true)) => ClientRun::Hot,
                    Some(Ok(false)) => match pinned_output(&bundler, &r, &c, &m) {
                        Some(pinned) => ClientRun::Fresh(pinned),
                        None => ClientRun::Failed("the bundle left no output to serve".into()),
                    },
                    Some(Err(e)) => ClientRun::Failed(format!("{e:#}")),
                };
                let declares = trigger == ServerFnTrigger::Declares;
                (server_fn_changed, declares, bundling, outcome, generation)
            })
        };
        let side = async {
            // A reload onto stale worker modules would re-render old content:
            // this run's settled invalidates complete before the signal, and
            // their replies say whether any worker graph served a change (a
            // failed send reads as yes).
            let mut hit = false;
            for handle in run.invalidates {
                hit |= handle.await.unwrap_or(true);
            }
            hit
        };
        let (client, worker_hit) = tokio::join!(client, side);
        let (mut bundled, mut server_fn_changed, mut declares) = (false, false, false);
        let mut failure: Option<String> = None;
        let mut hot = false;
        let mut fresh = false;
        if let Ok((fn_changed, declaring, bundling, outcome, generation)) = client {
            server_fn_changed = fn_changed;
            declares = declaring;
            bundled = bundling;
            if bundling {
                if let ClientRun::Failed(reason) = &outcome {
                    failure = Some(reason.clone());
                }
                state
                    .bundle_ok
                    .store(failure.is_none(), std::sync::atomic::Ordering::SeqCst);
                let frame = failure.as_deref().map(|reason| {
                    build_error_frame(
                        client_error_frame(&cache).unwrap_or_else(|| bundler_failure_frame(reason)),
                    )
                });
                if let Some(frame) = &frame {
                    let _ = state.error_tx.send(frame.clone());
                }
                let recovered = frame.is_none()
                    && state
                        .build_error
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .is_some();
                *state
                    .build_error
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = frame;
                // The pages showing the error are told it is over: a fix to
                // a module a page has not loaded brings it no update to
                // clear the overlay with.
                if recovered {
                    let _ = state.error_tx.send(BUILD_OK_FRAME.to_string());
                }
                match outcome {
                    ClientRun::Fresh(pinned) => {
                        install_bundle(&state, &cache, pinned);
                        state
                            .bundle_deferred
                            .store(false, std::sync::atomic::Ordering::SeqCst);
                        state.bundler.hot.served_output_of(generation);
                        fresh = true;
                    }
                    ClientRun::Hot => {
                        hot = true;
                        // The patch may have grown the graph (an import the
                        // edit added): the gate's inputs follow it.
                        load_inputs(&state, &cache);
                        state.refresh_wake.notify_one();
                    }
                    ClientRun::Skipped | ClientRun::Failed(_) => {}
                }
            }
        }
        // Regenerated outputs are edits the watcher never forwards: push the
        // ones whose content moved past what the worker environments last saw
        // (whether this run's regen or the framework plugin's own generator
        // rewrote them), and re-arm the lazy runner — a fallback request that
        // consumed the dirty flag mid-regen reloaded onto the old generated
        // files. Both before this run's browser reload.
        let regen_changed = changed_regen_outputs(&regen_files, &state.content);
        if !regen_changed.is_empty() {
            if state.lazy_runner() {
                state
                    .runner_dirty
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if let Some(port) = state.plugin_serve.mw_port() {
                let names: Vec<&str> = regen_changed
                    .iter()
                    .filter_map(|(p, _)| Path::new(p).file_name()?.to_str())
                    .collect();
                oj_server::log_info!(
                    "start",
                    "regen outputs changed ({}), invalidating worker",
                    names.join(", ")
                );
                let _ = oj_server::notify_plugin_mw_invalidate(port, &regen_changed).await;
            }
        }
        // The non-lazy runner reloads strictly after the regen completed (its
        // re-import must see the new generated files, as the inline loop
        // guaranteed) and before the browser reload. A batch that bundled or
        // regenerated reloads it whole, as before; one that did neither only
        // revalidates, which drops exactly the stale records (and answers
        // whether the engine served any of the changed files at all).
        let engine_hit = if !state.lazy_runner() {
            if bundled || server_fn_changed || !regen_changed.is_empty() {
                state.engine.reload(&served).await;
                true
            } else {
                state.engine.revalidate_for(&served).await
            }
        } else if no_invalidates_sent {
            // Lazy with the middleware down: the fallback runner is serving,
            // so its graph is the only reload signal left.
            state.engine.revalidate_for(&served).await
        } else {
            false
        };
        // A page that asked for a reload gets it with any fresh output.
        let forced = fresh
            && state
                .reload_wanted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .is_some();
        // An engine that started under open pages: they reload onto its
        // output, when this run wrote it.
        let forced = state.bundler.rebundle_reloads_for_engine(fresh) || forced;
        let server_signals =
            worker_hit || engine_hit || served.iter().any(|p| state.ssr.graph_knows_file(p));
        let unbundled = !pages_run_bundle && !bundled;
        let reload = reloads_browser(RunSignals {
            unbundled,
            forced,
            bundle_failed: failure.is_some(),
            server_fn_changed,
            regen_changed: !regen_changed.is_empty(),
            hot,
            bundled,
            server_signals,
        });
        // Tailwind generates rules from the sources it scans: an update
        // applied in place re-links the sheets instead of reloading. A sheet
        // the update imported for the first time is linked in the pages.
        let added = if hot {
            hot_styles_added(&cache)
        } else {
            Vec::new()
        };
        // An edited sheet the pages link is re-linked too, as Vite's
        // `css-update` swaps it.
        let relink = state.css_host.is_some() || served.iter().any(|p| is_style_input(p));
        if hot && !reload && (relink || !added.is_empty()) {
            state.bundler.hot.refresh_styles(relink, &added);
        }
        // An edit to a module that declares a server function, taken in
        // place: the patch re-runs no route module for a handler's change
        // (the client's copy holds none), so the pages are told to load
        // their routes again. Sent here, after the server graphs took the
        // batch, the loaders run on the edited handler.
        if hot && !reload && declares {
            state.bundler.hot.refresh_routes();
        }
        // A sheet that is no input of the bundle but that a sheet the pages
        // link read (a partial it `@import`s): the run had nothing to
        // rebuild and nothing to reload for, and the pages still show the
        // sheet as it was. Vite holds the partial as a dep of the linked
        // sheet and swaps that sheet (`css-update`); the pages re-link
        // theirs. A sheet nothing reads changes no page, and says nothing,
        // as Vite finds no module for it.
        let mut restyled = false;
        if !hot && !reload && !unbundled && failure.is_none() {
            for file in &served {
                if linked_sheet_reads(&state, file).await {
                    restyled = true;
                    break;
                }
            }
        }
        if restyled {
            state.bundler.hot.refresh_styles(true, &[]);
        }
        // The pages took the change in place: the editor hears an update,
        // released with the pages' own frames.
        if (hot || restyled) && !reload {
            if let Some(update) = editor_update {
                state.bundler.hot.tell_editor(update);
            }
        }
        // The hold was taken at the watcher event. A flush that came while this
        // run built released it, and the reload reaches the pages now, with
        // the fresh bundle; otherwise it waits for the flush.
        let held = reload && !state.reloads.bump();
        // A flush that landed during this run publishes now, with the run's
        // output in place (its hot frames went out, or were dropped, at the
        // flush): a reload this run published already covers everything;
        // otherwise the flush publishes what it would have at the time.
        let more = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        if state.flush_timing.run_ended(more) {
            if reload && !held {
                state.bundler.hot.discard();
            } else {
                release_gate_flush(&state);
            }
        }
        let modules = client_module_count(&cache);
        let _ = state.ws_tx.send(state.update_progress.frame(
            run.batch,
            "watch",
            0,
            modules,
            Some(0),
            true,
        ));
        for done in run.done {
            let _ = done.send(());
        }
        if let Some(reason) = &failure {
            oj_server::log_error!(
                "start",
                "client bundle failed, the pages keep the last bundle: {reason}"
            );
        } else if hot && !reload {
            oj_server::log_info!("start", "hot updated");
        } else if restyled {
            oj_server::log_info!("start", "stylesheets re-linked, no rebundle");
        } else if unbundled && !reload {
            oj_server::log_info!(
                "start",
                "client updates left to the page's module graph, no rebundle"
            );
        } else if !reload {
            oj_server::log_info!(
                "start",
                "change outside every served graph, no rebundle, no reload"
            );
        } else if held {
            oj_server::log_info!(
                "start",
                "{}, reload held for the editor's flush",
                if bundled { "rebuilt" } else { "updated" }
            );
        } else {
            oj_server::log_info!(
                "start",
                "{}, reloading",
                if bundled { "rebuilt" } else { "updated" }
            );
        }
    }
}

/// What the editor's socket hears when the pages reload: Vite's
/// `FullReloadPayload` for every page. `ojStart` marks it, and the update
/// frames, as the word of Start's own socket: a page on oj's client reads
/// this channel too (a harness page, a worker-rendered document), runs the
/// client module graph, and is told what to do by that graph alone.
const EDITOR_RELOAD_FRAME: &str = r#"{"type":"full-reload","path":"*","ojStart":true}"#;

/// Vite's `update` frames for the files a run changed, for the editor's
/// socket when the pages take them in place: one frame per file, a
/// stylesheet's a `css-update`, each stamped now (`EditorUpdate`). The pages
/// never read them (their patches came on Start's socket); the editor
/// counts them, and reads the stamp as the time the server sent the update.
/// `None` with no file to name.
fn editor_update_frame(
    root: &Path,
    tree: &Path,
    changed: &[PathBuf],
) -> Option<crate::start_hot::EditorUpdate> {
    let mut files: Vec<&PathBuf> = changed.iter().filter(|p| watch_relevant(p, tree)).collect();
    files.sort();
    files.dedup();
    let updates: Vec<serde_json::Value> = files
        .iter()
        .map(|file| {
            let path = match file.strip_prefix(root) {
                Ok(rel) => format!("/{}", rel.display()),
                Err(_) => format!("/@fs{}", file.display()),
            };
            let style = file
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(oj_server::is_style_ext);
            serde_json::json!({
                "type": if style { "css-update" } else { "js-update" },
                "path": path,
                "acceptedPath": path,
            })
        })
        .collect();
    crate::start_hot::EditorUpdate::new(updates)
}

/// A gate flush taking effect: the parked reloads publish, and the parked
/// hot updates go out, or are dropped when a reload makes them moot. A
/// reload the flush publishes takes every page onto output that carries the
/// parked hot updates: patching a page that is about to unload would be a
/// patch fetch cut off by the reload. Otherwise they go out, in order.
fn release_gate_flush(state: &StartState) {
    if state.reloads.flushed() {
        state.bundler.hot.discard();
    } else {
        state.bundler.hot.release();
    }
}

/// What a rebundle run saw, for the browser reload decision.
#[derive(Clone, Copy, Default)]
struct RunSignals {
    /// No page runs the Start bundle: they run the client module graph.
    unbundled: bool,
    /// A page asked for a reload, and the run has fresh output for it.
    forced: bool,
    bundle_failed: bool,
    server_fn_changed: bool,
    regen_changed: bool,
    /// Every change went out to the pages as a hot update.
    hot: bool,
    bundled: bool,
    /// A worker environment, the engine or the generic pipeline served a
    /// changed module.
    server_signals: bool,
}

/// Reload the browser only when something it can observe changed: the
/// bundle, a regen output, a worker-served module, an engine-served one, or a
/// module the generic pipeline served (a dev worker script). A change outside
/// every graph (a README, a config of some other tool) reloads nothing, as in
/// Vite.
/// A failed bundle reloads nothing: the page keeps what it runs under the
/// overlay (Vite's bundled dev), and the fixed bundle reloads it. A bundle
/// whose changes all went out as hot updates reloads only for what the pages
/// cannot take in place (a server-fn or route-set change). The server render
/// of the same modules is fresh for the next document, as Vite leaves SSR to
/// the next request once client HMR applied the edit.
/// With no page on the bundle (worker-rendered documents), the pages run the
/// client module graph, whose own HMR takes each edit in place or reloads, as
/// in Vite; a worker environment's update never reaches the page there
/// either. Only the regen outputs, which the watcher never forwards to that
/// HMR, still reload.
fn reloads_browser(s: RunSignals) -> bool {
    if s.unbundled {
        return s.forced || s.regen_changed;
    }
    s.forced
        || !s.bundle_failed
            && (s.server_fn_changed || s.regen_changed || !s.hot && (s.bundled || s.server_signals))
}

/// What a rebundle did with the client.
enum ClientRun {
    /// The batch missed the client's inputs.
    Skipped,
    /// With the bundler's error.
    Failed(String),
    /// Every change went out as a hot update; the output is the refresher's.
    Hot,
    Fresh(oj_cache::start_bundle::PinnedBundle),
}

/// The output a successful bundle wrote, cached for the next boot.
fn pinned_output(
    bundler: &ClientBundler,
    root: &Path,
    cache: &Path,
    mode: &str,
) -> Option<oj_cache::start_bundle::PinnedBundle> {
    if !bundler.cacheable() {
        return oj_cache::start_bundle::PinnedBundle::from_build_dir(cache);
    }
    match persist_as_built(bundler, &keyed_bundle_store(bundler, root, mode), cache) {
        Some((key, pinned)) => {
            save_stylex_rules(bundler, cache, &key);
            save_generated_sheets(bundler, cache, &key);
            Some(pinned)
        }
        None => oj_cache::start_bundle::PinnedBundle::from_build_dir(cache),
    }
}

/// The StyleX rules of the bundle just cached under `key`, saved beside it
/// so a restore of it serves a complete sheet.
/// Marks the bundle cached under `key` as holding a stylesheet a plugin
/// serves (UnoCSS's): its CSS comes from what the plugin collects as modules
/// transform, which a restored bundle never does, so it is rebuilt instead.
const GENERATED_SHEETS: &str = "client-generated-sheets.json";

fn save_generated_sheets(bundler: &ClientBundler, cache: &Path, key: &str) {
    let file = cache.join(GENERATED_SHEETS);
    let generated = bundler
        .bundle_modules()
        .iter()
        .any(|id| crate::start_bundle::host::is_served_stylesheet(id));
    if generated {
        let _ = std::fs::write(file, serde_json::json!({ "key": key }).to_string());
    } else {
        let _ = std::fs::remove_file(file);
    }
}

fn has_generated_sheets(cache: &Path, key: &str) -> bool {
    std::fs::read(cache.join(GENERATED_SHEETS))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .is_some_and(|v| v["key"] == key)
}

fn save_stylex_rules(bundler: &ClientBundler, cache: &Path, key: &str) {
    if let Some(plugin) = bundler.stylex() {
        crate::stylex_plugin::save_rules(plugin, cache, key, &bundler.bundle_modules());
    }
}

/// Serve a fresh client output, with the inputs it was built from. The
/// bundle it replaces stays served for the pages open on it; the oldest
/// retained bundles past the window are forgotten, and their chunk files
/// that no served bundle names any more leave the chunks dir.
fn install_bundle(state: &StartState, cache: &Path, pinned: oj_cache::start_bundle::PinnedBundle) {
    let (current, forgotten) = {
        let mut served = state
            .bundle
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let forgotten = served.install(pinned);
        (served.current(), forgotten)
    };
    // With the bundles unlocked: chunk requests are not held up by it.
    state.gzip.retain_hashes_of(&current);
    crate::start_chunks::remove_chunk_files(&cache.join("client-chunks"), &forgotten);
    load_inputs(state, cache);
}

/// Takes the bundle's input set as the bundler last wrote it (closure.json,
/// and glob-scopes.json as the glob scopes and as their importers): after a
/// full output, and after a hot update, whose patch can bring new modules
/// and new globs into the graph.
fn load_inputs(state: &StartState, cache: &Path) {
    *state
        .client_closure
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = load_client_closure(cache);
    *state
        .client_glob_scopes
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = load_client_glob_scopes(cache);
    *state
        .client_glob_importers
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = load_client_glob_importers(cache);
}

/// How long edits must pause before the refresher writes the client output:
/// on a large app that takes about a second, and the engine queues the next
/// edit's patch behind it, so it waits out a typing cadence. A document or a
/// page's reload needs it at once and skips the wait.
const REFRESH_PAUSE: std::time::Duration = std::time::Duration::from_secs(2);

/// How often the refresher's wait asks whether the bundler is to start over.
const RESTART_CHECK: std::time::Duration = std::time::Duration::from_millis(100);

/// The refresher's wait for edits to pause: [`REFRESH_PAUSE`], unless the
/// run it waits to make starts the bundler over (the plugin host's engine
/// was replaced, or a style input moved under the sheets it compiled). The
/// pages reload onto that run's output whatever is edited meanwhile, so
/// the wait ends there (false): they reload once the bundler is back, as
/// Vite's client does once the server it lost answers again (client.ts
/// `waitForSuccessfulPing`, then `location.reload()`), not a typing
/// cadence later.
async fn refresh_pause<Due: std::future::Future<Output = bool>>(
    restart_due: impl Fn() -> Due,
) -> bool {
    let end = tokio::time::Instant::now() + REFRESH_PAUSE;
    loop {
        if restart_due().await {
            return false;
        }
        let now = tokio::time::Instant::now();
        if now >= end {
            return true;
        }
        tokio::time::sleep(RESTART_CHECK.min(end - now)).await;
    }
}

/// Brings the client output current after hot updates, once edits pause or
/// as soon as a document or a page's reload needs it.
async fn refresh_worker(root: PathBuf, cache: PathBuf, state: Arc<StartState>) {
    use std::sync::atomic::Ordering::SeqCst;
    loop {
        state.refresh_wake.notified().await;
        while !state.urgent.swap(false, SeqCst) {
            let patches = state.bundler.hot.generation();
            let paused = tokio::select! {
                paused = refresh_pause(|| state.bundler.restart_due()) => paused,
                _ = state.refresh_wake.notified() => continue,
            };
            if !paused || state.bundler.hot.generation() == patches {
                break;
            }
        }
        let generation = state.bundler.hot.generation();
        let started = state.refreshes.fetch_add(1, SeqCst) + 1;
        let (r, c, m) = (root.clone(), cache.clone(), state.mode.clone());
        let bundler = Arc::clone(&state.bundler);
        let pinned = tokio::task::spawn_blocking(move || {
            bundler.bundle(&[], true)?;
            pinned_output(&bundler, &r, &c, &m)
                .ok_or_else(|| anyhow::anyhow!("no client chunk index"))
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r);
        let pinned_ok = pinned.is_ok();
        match pinned {
            Ok(pinned) => install_bundle(&state, &cache, pinned),
            // The rebundle that fixes it reports the error to the pages;
            // documents stop waiting either way.
            Err(e) => oj_server::log_info!("start", "client output refresh failed: {e}"),
        }
        state.bundler.hot.served_output_of(generation);
        let wanted = state
            .reload_wanted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_if(|mark| *mark < started)
            .is_some();
        // The refresh started an engine (the plugin host's was replaced)
        // under open pages: they reload onto its output, now in place.
        let restarted = pinned_ok && state.bundler.refresh_reloads_for_engine();
        if wanted || restarted {
            state.reloads.bump();
        }
    }
}

/// The config and app env a Start command's scripts are built from, resolved
/// once per command.
struct ScriptInputs {
    config: oj_config::OjConfig,
    app_env: oj_env::AppEnv,
}

fn script_inputs(
    env: &oj_env::Env,
    root: &Path,
    config_file: Option<&Path>,
    command: &str,
    mode: &str,
) -> anyhow::Result<ScriptInputs> {
    let mut config = oj_config::load(root).unwrap_or_default();
    oj_server::plugins::adopt_vite_config_values(&mut config, root, config_file, command, mode)
        .map_err(|e| anyhow::anyhow!(e))?;
    // `.env` files come from `envDir` and only `envPrefix` variables are exposed
    // (Vite's loadEnv), not the root and `VITE_` unconditionally.
    let app_env = oj_env::AppEnv::resolve_in(
        env,
        oj_config::env_dir(&config, root).as_deref(),
        mode,
        oj_config::resolve_env_prefix(&config).map_err(|e| anyhow::anyhow!(e))?,
        "development",
    );
    Ok(ScriptInputs { config, app_env })
}

/// The `.env` vars of one command, resolved against the process snapshot:
/// [`script_vars`] without the app root, cache root and NODE_ENV.
#[cfg(test)]
fn start_script_env(
    root: &Path,
    config_file: Option<&Path>,
    command: &str,
    mode: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    let env = oj_env::get();
    let inputs = script_inputs(env, root, config_file, command, mode)?;
    Ok(crate::start_bundle::dotenv_process_vars(
        env,
        &inputs.app_env,
    ))
}

/// The app's own TanStack Start server entry (`tanstackStart({ server: { entry } })`),
/// when it configures one. Start's plugin publishes the resolved entry paths as
/// `resolve.alias` entries (`virtual:tanstack-start-server-entry` -> file), which
/// Vite's dev server imports as the SSR handler; oj reads the same alias. Only an
/// app file counts: unconfigured, the alias points at Start's own package entry,
/// which oj replaces with its runner entry as before.
pub(crate) fn configured_start_server_entry(
    config: &oj_config::OjConfig,
    root: &Path,
) -> Option<PathBuf> {
    let target = oj_config::resolve_alias(config, "ssr")
        .into_iter()
        .find(|(find, _)| find == "virtual:tanstack-start-server-entry")
        .map(|(_, replacement)| replacement)?;
    app_entry_file(root, &target)
}

/// The app's own Start client entry (`tanstackStart({ client: { entry } })`, or
/// its `src/client.tsx` by convention), as Start's config hook aliases
/// `virtual:tanstack-start-client-entry` to it: an app file, never the
/// framework's default entry under node_modules (oj's stub stands in for that).
pub(crate) fn configured_start_client_entry(
    config: &oj_config::OjConfig,
    root: &Path,
) -> Option<PathBuf> {
    let target = oj_config::resolve_alias(config, "client")
        .into_iter()
        .find(|(find, _)| find == "virtual:tanstack-start-client-entry")
        .map(|(_, replacement)| replacement)?;
    app_entry_file(root, &target)
}

/// `target`, an alias replacement, as an app file: absolute or root-relative,
/// under the root, outside node_modules, and a file.
fn app_entry_file(root: &Path, target: &str) -> Option<PathBuf> {
    let path = PathBuf::from(target.split('?').next().unwrap_or(target));
    let path = if path.is_absolute() {
        path
    } else {
        root.join(path)
    };
    let real = path.canonicalize().ok()?;
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if !real.starts_with(&root)
        || real.components().any(|c| c.as_os_str() == "node_modules")
        || !real.is_file()
    {
        return None;
    }
    Some(real)
}

/// The Start build's outDir (`--out`, else `build.outDir`, else `dist`).
/// The build empties it (or, under @cloudflare/vite-plugin, each
/// environment's directory under it) by Vite's emptyOutDir rule once it
/// knows the layout (see `start_bundle::prod::build`).
fn start_out_dir(root: &Path, out: Option<PathBuf>, build_cfg: &oj_config::BuildConfig) -> PathBuf {
    let out = out
        .or_else(|| build_cfg.out_dir.as_ref().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("dist"));
    if out.is_absolute() {
        out
    } else {
        root.join(out)
    }
}

pub async fn start_build(
    root: PathBuf,
    mode: &str,
    cli: crate::build::CliOptions,
    rolldown: tokio::runtime::Handle,
) -> anyhow::Result<()> {
    let root = root
        .canonicalize()
        .map_err(|e| anyhow::anyhow!("app root not found: {}: {e}", root.display()))?;
    let config_file = cli.config.clone();
    let cache = oj_cache::cache_root(&root).join("start");
    oj_server::prepare_cache_root(&root);
    oj_server::write_start_assets(&cache)?;
    // The build options Vite resolves for a Start app too: `--out`/`build.outDir`,
    // `base`, `build.sourcemap`, `build.minify`. The command line is the inline
    // config the file's hooks see (Vite's CLI hands it to resolveConfig):
    // Start's config hook derives the client's outDir from `build.outDir`.
    oj_server::plugins::set_cli_inline(&root, cli.inline_config());
    let mut config = oj_config::load_with(&root, "build", mode).unwrap_or_default();
    oj_server::plugins::adopt_vite_config_values(
        &mut config,
        &root,
        config_file.as_deref(),
        "build",
        mode,
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    // Vite's rule: the shell's NODE_ENV wins, else `.env[.mode]`
    // NODE_ENV=development makes a development build, else production. The
    // shell's NODE_ENV comes from the startup snapshot, so nothing an engine
    // writes process-wide can change the build's env rule.
    let app_env = oj_env::AppEnv::resolve_in(
        oj_env::get(),
        oj_config::env_dir(&config, &root).as_deref(),
        mode,
        oj_config::resolve_env_prefix(&config).map_err(|e| anyhow::anyhow!(e))?,
        "production",
    );
    // The route tree is generated under the build's own config and env, as
    // the router plugin does inside a Vite build: no second evaluation.
    {
        let gen_env = script_vars(oj_env::get(), &root, &app_env);
        let (r, c) = (root.clone(), cache.clone());
        let routes = RoutePaths::of(&config, &root);
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let declined = generate_route_tree(&r, &routes, &c, &gen_env, false, None)?.declined;
            if let Some(line) = package_generator_news(&mut None, declined.as_deref()) {
                println!("{line}");
            }
            generate_server_fn_resolver(&r, &c, false)
        })
        .await??;
    }
    let build_cfg = config.build.clone().unwrap_or_default();
    let out_dir = start_out_dir(&root, cli.out.clone(), &build_cfg);
    let output = crate::start_bundle::prod::BuildOutput {
        out_dir: out_dir.clone(),
        // The command line's `--emptyOutDir [false]` over the config's.
        empty_out_dir: cli.empty_out_dir.or(build_cfg.empty_out_dir),
        // The client environment's own `build.sourcemap` before the top
        // level's, as Vite resolves each environment's build options.
        client_sourcemap: crate::start_bundle::environment_sourcemap_setting(&config, "client")
            .unwrap_or(oj_config::Sourcemap::Off),
        prerender: build_cfg.prerender.clone().unwrap_or_default(),
    };
    let start = crate::start_bundle::StartConfig {
        base: crate::start_bundle::normalize_base(config.base.as_deref()),
        root: root.clone(),
        cache: cache.clone(),
        command: crate::start_bundle::Command::Build,
        mode: mode.to_string(),
        stylex: oj_server::stylex::plugin_for(&root, &config, "build")
            .map_err(|e| anyhow::anyhow!(e))?,
        source_tags: None,
        import_protection: None,
        config,
        app_env,
        rolldown,
    };
    crate::start_bundle::prod::build(start, config_file, output).await?;
    println!(
        "  {} build (tanstack start) -> {}",
        oj_server::oj_brand(),
        out_dir.display()
    );
    // A Cloudflare build (the app uses @cloudflare/vite-plugin) has no Node server.
    if out_dir.join("server.mjs").exists() {
        println!("  run: node {}", out_dir.join("server.mjs").display());
    }
    Ok(())
}

/// `script`: the codegen script whose bytes key its outputs (the route tree's
/// generate.mjs); a generator built into oj is keyed by oj's version alone.
/// `env`: what the codegen script's `process.env` holds; the route tree's
/// generator runs app code (virtual route configs) that can read it.
/// What the server-fn resolver oj writes looks like; bumped with it.
const SERVER_FN_RESOLVER_SHAPE: &str = "providers:tss-serverfn-split;ids:sha256(file--name)";

/// What oj's own route tree generator writes (`oj_route_tree`), which the
/// generate script's output is one with; bumped when either changes shape.
const ROUTE_TREE_GENERATOR_SHAPE: &str = "oj_route_tree:router-generator-1.167.41-1.168.0";

/// A file as it stands, by modification time and size: what tells one
/// version of it from another without reading it (`None`: no such file).
type FileStamp = Option<(Option<std::time::SystemTime>, u64)>;

fn file_stamp(path: &Path) -> FileStamp {
    std::fs::metadata(path)
        .ok()
        .filter(|meta| meta.is_file())
        .map(|meta| (meta.modified().ok(), meta.len()))
}

/// What a store's salt is read from, each as it stood when the store was
/// built: the start entry the route tree's footer names (the route tree's
/// kind alone) and the files whose content keys the outputs, the codegen
/// script first, then the root's by name. A later call with the same
/// arguments reuses the store while none of them moved: a lockfile runs to
/// megabytes, and the dev server builds the route tree's store once per
/// change under the routes directory.
#[derive(PartialEq)]
struct SaltInputs {
    start_entry: Option<PathBuf>,
    script: Option<(PathBuf, FileStamp)>,
    /// (the name the salt labels it with, the file, as it stood)
    files: Vec<(String, PathBuf, FileStamp)>,
}

impl SaltInputs {
    fn of(root: &Path, cache: &Path, kind: &str, script: Option<&str>) -> SaltInputs {
        let mut names: Vec<String> = [
            "tsr.config.json",
            "package.json",
            "package-lock.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "bun.lockb",
        ]
        .map(String::from)
        .to_vec();
        // The server-fn finder resolves an import through the tsconfig `paths`.
        if kind.starts_with("server-fn") {
            names.extend(
                resolution_configs(root)
                    .iter()
                    .map(|p| {
                        p.strip_prefix(root)
                            .unwrap_or(p)
                            .to_string_lossy()
                            .into_owned()
                    })
                    .filter(|name| name != "package.json"),
            );
        }
        SaltInputs {
            start_entry: (kind == "route-tree")
                .then(|| crate::start_host::app_start_entry(root))
                .flatten(),
            script: script.map(|s| {
                let path = cache.join(s);
                let stamp = file_stamp(&path);
                (path, stamp)
            }),
            files: names
                .into_iter()
                .map(|name| {
                    let path = root.join(&name);
                    let stamp = file_stamp(&path);
                    (name, path, stamp)
                })
                .collect(),
        }
    }
}

/// The arguments a store is built from.
#[derive(PartialEq, Eq, Hash)]
struct CodegenStoreKey {
    root: PathBuf,
    cache: PathBuf,
    kind: String,
    script: Option<String>,
    marker: Option<String>,
    env: Vec<(String, String)>,
}

struct CodegenStoreMemo {
    inputs: SaltInputs,
    store: Arc<oj_cache::start_codegen::StartCodegenStore>,
}

/// The stores this process built, by their arguments, each with the salt
/// inputs it read; one is built again when any of them moved.
static CODEGEN_STORES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<CodegenStoreKey, CodegenStoreMemo>>,
> = std::sync::LazyLock::new(Default::default);

fn codegen_store(
    root: &Path,
    cache: &Path,
    kind: &str,
    script: Option<&str>,
    marker: Option<&str>,
    env: &[(String, String)],
) -> Arc<oj_cache::start_codegen::StartCodegenStore> {
    let mut env: Vec<&(String, String)> = env.iter().collect();
    env.sort();
    let key = CodegenStoreKey {
        root: root.to_path_buf(),
        cache: cache.to_path_buf(),
        kind: kind.to_string(),
        script: script.map(str::to_string),
        marker: marker.map(str::to_string),
        env: env.iter().map(|pair| (*pair).clone()).collect(),
    };
    // The stamps are taken before the reads below: a file that moves between
    // the two misses the memo on the next call, never the other way round.
    let inputs = SaltInputs::of(root, cache, kind, script);
    let mut memos = CODEGEN_STORES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(memo) = memos.get(&key) {
        if memo.inputs == inputs {
            return Arc::clone(&memo.store);
        }
    }
    let mut extra = inputs
        .script
        .as_ref()
        .and_then(|(path, _)| std::fs::read(path).ok())
        .unwrap_or_default();
    // The route tree's footer names the start entry, so which file (if any)
    // resolves keys the output; its content does not.
    if kind == "route-tree" {
        if let Some(entry) = &inputs.start_entry {
            extra.extend_from_slice(entry.to_string_lossy().as_bytes());
        }
        extra.push(0);
        extra.extend_from_slice(ROUTE_TREE_GENERATOR_SHAPE.as_bytes());
        extra.push(0);
    }
    for (k, v) in env {
        for part in [k, v] {
            extra.extend_from_slice(part.as_bytes());
            extra.push(0);
        }
    }
    if kind.starts_with("server-fn") {
        // The resolver's shape is oj's own: a change to what it writes (the
        // provider ids it imports, the function ids it keys) must miss a
        // cache a build of the same oj version left, or the bundle's callers
        // and resolver disagree (a stale resolver imported the modules whole,
        // and the split callers had no handler to reach).
        extra.extend_from_slice(SERVER_FN_RESOLVER_SHAPE.as_bytes());
        extra.push(0);
    }
    for (name, path, _) in &inputs.files {
        if let Ok(bytes) = std::fs::read(path) {
            extra.extend_from_slice(name.as_bytes());
            extra.push(0);
            extra.extend_from_slice(&bytes);
            extra.push(0);
        }
    }
    let store = Arc::new(oj_cache::start_codegen::StartCodegenStore::new(
        root,
        kind,
        env!("CARGO_PKG_VERSION"),
        &extra,
        marker,
    ));
    memos.insert(
        key,
        CodegenStoreMemo {
            inputs,
            store: Arc::clone(&store),
        },
    );
    store
}

/// Whether `path` is a server-only route as the generator sees it; None when
/// it cannot be read or parsed (mid-edit).
fn route_shape(path: &Path) -> Option<bool> {
    let code = std::fs::read_to_string(path).ok()?;
    oj_compiler::route_options::is_server_only_route(&code, &path.to_string_lossy())
}

fn route_shapes(
    routes: &std::collections::BTreeSet<PathBuf>,
) -> std::collections::HashMap<PathBuf, bool> {
    routes
        .iter()
        .filter_map(|p| Some((p.clone(), route_shape(p)?)))
        .collect()
}

/// The modification time and size of every file under the routes directory:
/// what tells one state of it from another without reading it. Every file,
/// not the route files alone: the generator runs again for a change to any
/// path under the directory (its `isFileRelevantForRouteTreeGeneration`).
type RouteFilesState = std::collections::BTreeMap<PathBuf, (Option<std::time::SystemTime>, u64)>;

/// One stat per entry, the walk's own (`list_route_files` costs as much):
/// the rebundle worker takes the state every batch.
fn route_files_state(dir: &Path) -> RouteFilesState {
    let mut out = RouteFilesState::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            // A symlink's entry describes the link: its target is what the
            // generator reads, and what an edit moves.
            let meta = match e.file_type() {
                Ok(kind) if kind.is_symlink() => std::fs::metadata(&path),
                _ => e.metadata(),
            };
            let Ok(meta) = meta else {
                continue;
            };
            if meta.is_dir() {
                dirs.push(path);
            } else {
                out.insert(path, (meta.modified().ok(), meta.len()));
            }
        }
    }
    out
}

/// The generator ran and the app's routes could not make a tree: what it
/// said (it has printed it too).
#[derive(Debug)]
struct RouteTreeError(String);

impl std::fmt::Display for RouteTreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "route tree generation failed: {}", self.0)
    }
}

impl std::error::Error for RouteTreeError {}

/// How the dev server's route tree generations have gone. The dev server
/// outlives a tree the app's routes cannot make.
#[derive(Default)]
struct DevRouteTree {
    status: std::sync::Mutex<DevRouteTreeStatus>,
    /// What the generator said, until a generation of this server makes a
    /// tree: the client bundle fails with it.
    refusal: crate::start_bundle::RouteTreeRefusal,
}

#[derive(Default)]
struct DevRouteTreeStatus {
    /// The routes directory as it was when the last generation started
    /// (`None`: none has run), and whether that generation failed on the
    /// app's routes. The one baseline every decision about the tree is
    /// made against, as Start's generator decides against its last crawl.
    generated_from: Option<(RouteFilesState, bool)>,
    /// The last generation's tree was cached: no route file moved while it
    /// was made. One made while a file was away (a rebase's) is served as it
    /// is and made again once a route file moves, as the returning file does.
    settled: bool,
    /// A generation of this server has made a tree, and with it the client
    /// tree a later failed one leaves in place.
    generated: bool,
    /// Why the last generation ran the package's generator, as said on the
    /// console (`None`: oj's ran); the next says it only when it changed.
    package_generator: Option<String>,
    /// The generated tree's text as the last generation left it (hashed;
    /// `None` before any): a tree that reads otherwise was edited by hand.
    tree_hash: Option<u64>,
}

/// The hash of a file's bytes, `None` when it cannot be read: the same
/// hash [`bytes_hash`] gives the text written to it.
fn file_hash(path: &Path) -> Option<u64> {
    Some(bytes_hash(&std::fs::read(path).ok()?))
}

/// The hash a tree's bytes are recorded under, from the text as written or
/// as read back.
fn bytes_hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// How the routes directory, as the rebundle worker lists it, stands to the
/// tree's last generation.
#[derive(Clone, Copy)]
struct RouteTreeCheck {
    /// The route files are not the ones the last generation started from.
    routes_changed: bool,
    /// The directory moved since the last generation in what calls for
    /// another (see [`routes_moved_since`]): `routes_changed`, or anything
    /// at all after a generation that failed on the app's routes.
    stale: bool,
}

impl DevRouteTree {
    fn generated_from(&self) -> Option<(RouteFilesState, bool)> {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generated_from
            .clone()
    }

    /// Holds `now` against the last generation. Before any, everything
    /// changed. Compared in place, under the lock: this runs every batch.
    fn check(&self, now: &RouteFilesState) -> RouteTreeCheck {
        let status = self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((then, failed)) = &status.generated_from else {
            return RouteTreeCheck {
                routes_changed: true,
                stale: true,
            };
        };
        // Both maps are ordered: the route files compare as two sequences.
        let routes_changed = !then
            .keys()
            .filter(|p| is_route_file(p))
            .eq(now.keys().filter(|p| is_route_file(p)));
        let moved = || !routes_moved_since(then, *failed, now).is_empty();
        RouteTreeCheck {
            routes_changed,
            stale: routes_changed || ((*failed || !status.settled) && moved()),
        }
    }

    /// Whether the generated tree at `tree` reads other than the last
    /// generation left it: a hand edit (or a restore of an older copy),
    /// which the router-generator plugin answers by running its generator
    /// on its own tree file (`isFileRelevantForRouteTreeGeneration`) and
    /// rewriting it. Never before a generation, and never for oj's own
    /// writes, whose text is what is recorded. Reads the tree: for the
    /// rebundle worker, which runs the generations and so holds the tree
    /// against the one that just finished.
    fn tree_edited(&self, tree: &Path) -> bool {
        let recorded = self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tree_hash;
        recorded.is_some_and(|recorded| file_hash(tree) != Some(recorded))
    }

    /// Whether a generation has recorded the tree, so that an event for it
    /// is worth the worker's look. No file is read: the watcher thread asks
    /// per event.
    fn tree_recorded(&self) -> bool {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tree_hash
            .is_some()
    }
}

/// A batch's paths with the generated tree's own event told apart: oj's
/// write of the tree, whose bytes are the ones the last generation recorded,
/// is no change and is taken out; a tree reading otherwise (a hand edit)
/// stays, and is reported. The watcher cannot tell the two apart: its
/// settle window can end before the generation that wrote the tree has
/// recorded it, and the previous generation's hash would read every write
/// of oj's own as an edit.
fn without_own_tree_write(paths: &mut Vec<PathBuf>, tree: &Path, dev: &DevRouteTree) -> bool {
    let Some(at) = paths.iter().position(|p| p == tree) else {
        return false;
    };
    if dev.tree_edited(tree) {
        return true;
    }
    paths.swap_remove(at);
    false
}

/// What moved under the routes directory between `then`, the state a
/// generation started from, and `now`, that the rebundle worker is to see:
/// the files created, removed or saved since. The route files alone after a
/// generation that made a tree (one created or removed changes the tree, one
/// saved changes it through its server-only shape, which the worker reads);
/// every file after one that failed on the app's routes (`failed`), as the
/// generator runs again for a change to any path under the directory (its
/// `isFileRelevantForRouteTreeGeneration`) and the fix need change no route
/// file's name.
fn routes_moved_since(then: &RouteFilesState, failed: bool, now: &RouteFilesState) -> Vec<PathBuf> {
    now.iter()
        .filter(|(path, meta)| then.get(*path) != Some(*meta))
        .map(|(path, _)| path.clone())
        .chain(then.keys().filter(|p| !now.contains_key(*p)).cloned())
        .filter(|p| failed || is_route_file(p))
        .collect()
}

/// The route files `now` lists as the generation that started from `then`
/// read them: the ones created or saved since are not among them.
fn routes_as_generated(
    then: &RouteFilesState,
    now: &RouteFilesState,
) -> std::collections::BTreeSet<PathBuf> {
    now.iter()
        .filter(|(path, meta)| is_route_file(path) && then.get(*path) == Some(*meta))
        .map(|(path, _)| path.clone())
        .collect()
}

/// [`generate_route_tree`] for the dev server. Until one generation has
/// made a tree, a failure on the app's routes refuses the client: there is
/// no client tree but one an earlier run left. After one has, such a failure
/// leaves that generation's client tree in place and the client as it is,
/// as Start's client tree plugin keeps building the client's tree from its
/// generator's last crawl under Vite.
fn generate_dev_route_tree(
    dev: &DevRouteTree,
    root: &Path,
    routes: &RoutePaths,
    cache: &Path,
    script_env: &[(String, String)],
    engine: Option<&oj_js::JsEngine>,
) -> anyhow::Result<()> {
    // Taken first: an edit landing while the generator runs differs from it.
    let before = route_files_state(&routes.dir);
    let generated = dev
        .status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .generated;
    let result = generate_route_tree(root, routes, cache, script_env, generated, engine);
    let mut status = dev
        .status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut refusal = dev
        .refusal
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The generator's own verdict on the routes; a script that could not
    // run is retried, like a tree that was made, once the routes change.
    let refused = result
        .as_ref()
        .err()
        .and_then(|e| e.downcast_ref::<RouteTreeError>());
    status.generated_from = Some((before, refused.is_some()));
    status.settled = result.as_ref().is_ok_and(|generation| generation.settled);
    if let Ok(generation) = &result {
        status.generated = true;
        // The tree as this generation (or the cache's restore) left it: a
        // tree that later reads otherwise was edited by hand.
        status.tree_hash = generation.tree_hash;
        *refusal = None;
        if let Some(line) = package_generator_news(
            &mut status.package_generator,
            generation.declined.as_deref(),
        ) {
            println!("{line}");
        }
    } else if let Some(RouteTreeError(said)) = refused {
        if !status.generated {
            *refusal = Some(said.clone());
        }
    }
    result.map(|_| ())
}

/// The installed `@tanstack/router-generator`'s version: the copy the
/// generate script imports when oj's generator declines, which is what the
/// gate must describe. The script's resolver (resolve-pkg.mjs) resolves the
/// package from the app root's package.json first, as Node does: the
/// `node_modules` of the root, then of each directory above it (a
/// workspace app with no copy of its own gets the hoisted one), and walks
/// the dependency graph only when none has it. So the first copy up from
/// the root counts when there is one, and Start's import chain (react-start
/// to start-plugin-core to router-plugin) otherwise. The generations read
/// it through [`cached_native_route_tree_config`]; the tests pin the
/// resolution here.
#[cfg(test)]
fn installed_router_generator_version(root: &Path) -> Option<String> {
    installed_router_generator(root, hoisted_router_generator(root)).map(|found| found.version)
}

/// The installed `@tanstack/router-generator` as found: its version, and
/// the package.json it was read from as it stood, which is what a later
/// generation checks before reading it again.
struct InstalledRouterGenerator {
    version: String,
    package_json: PathBuf,
    stamp: FileStamp,
}

/// The copy Node resolves from the app root: the first `node_modules` with
/// one, from the root's up.
fn hoisted_router_generator(root: &Path) -> Option<PathBuf> {
    root.ancestors()
        .map(|dir| dir.join("node_modules/@tanstack/router-generator"))
        .find(|dir| dir.join("package.json").is_file())
}

/// [`installed_router_generator_version`] with `hoisted` already looked up.
fn installed_router_generator(
    root: &Path,
    hoisted: Option<PathBuf>,
) -> Option<InstalledRouterGenerator> {
    let read = |dir: PathBuf| {
        let package_json = dir.join("package.json");
        // Stamped before the read: a write between the two misses the memo
        // on the next generation, never the other way round.
        let stamp = file_stamp(&package_json);
        let text = std::fs::read_to_string(&package_json).ok()?;
        let pkg: serde_json::Value = serde_json::from_str(&text).ok()?;
        let version = pkg.get("version")?.as_str().map(String::from)?;
        Some(InstalledRouterGenerator {
            version,
            package_json,
            stamp,
        })
    };
    hoisted
        .and_then(read)
        .or_else(|| oj_server::plugins::start_router_generator(root).and_then(read))
}

/// The router-generator 1.x minors whose output oj's generator writes: the
/// port follows 1.167.41 (the copy at the router monorepo's v1.168.43 tag,
/// whose fixtures the parity tests run) and 1.168.0, the one 1.168 release,
/// which renames a helper of the full-path check and writes the same. A
/// minor before or after gets the package's generator until the port is
/// checked against it: run the crate's parity fixtures
/// (`crates/oj_route_tree/tests/parity.rs`) over that version's checkout,
/// port what changed, then raise the upper bound here and bump
/// `ROUTE_TREE_GENERATOR_SHAPE`.
const NATIVE_ROUTE_TREE_MINORS: std::ops::RangeInclusive<u64> = 167..=168;

/// Whether oj's generator writes what this router-generator version's
/// would.
fn native_route_tree_version(version: &str) -> bool {
    let mut parts = version.split(['.', '-']).map(|p| p.parse::<u64>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(1), Some(minor)) => NATIVE_ROUTE_TREE_MINORS.contains(&minor),
        _ => false,
    }
}

/// The footer Start's plugin appends to the tree (start-plugin-core's
/// route-tree-footer): a `declare module` block naming the router entry and,
/// when the app has one, the start entry, with imports relative to the tree.
fn route_tree_module_declaration(root: &Path, routes: &RoutePaths) -> String {
    let tree_dir = routes
        .tree
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.to_path_buf());
    let import_path = |entry: &Path| {
        let rel = crate::start_bundle::code::relative_to(&tree_dir, &root.join(entry));
        if rel.starts_with('.') {
            rel
        } else {
            format!("./{rel}")
        }
    };
    let start = routes.entries.start.as_deref();
    let mut lines = vec![format!(
        "import type {{ getRouter }} from '{}'",
        import_path(&routes.entries.router)
    )];
    lines.push(match start {
        Some(start) => format!(
            "import type {{ startInstance }} from '{}'",
            import_path(start)
        ),
        None => "import type { createStart } from '@tanstack/react-start'".to_string(),
    });
    lines.extend(
        [
            "declare module '@tanstack/react-start' {",
            "  interface Register {",
            "    ssr: true",
            "    router: Awaited<ReturnType<typeof getRouter>>",
        ]
        .map(String::from),
    );
    if start.is_some() {
        lines.push("    config: Awaited<ReturnType<typeof startInstance.getOptions>>".to_string());
    }
    lines.push("  }".to_string());
    lines.push("}".to_string());
    lines.join("\n")
}

/// The generator config for oj's own generator, as the generate script
/// builds the package's: Start's paths inline (over tsr.config.json, as
/// Start passes them), the options Start's generator ran with, and oj's
/// footer (the declare-module block, then the app's own). The error says
/// why the package's generator is to run instead: an installed version
/// oj's does not follow, or a config it does not cover. The generations
/// read it through [`cached_native_route_tree_config`]; the tests pin what
/// one generation builds here, with nothing kept between calls.
#[cfg(test)]
fn native_route_tree_config(
    root: &Path,
    routes: &RoutePaths,
) -> Result<oj_route_tree::Config, String> {
    let found = installed_router_generator(root, hoisted_router_generator(root));
    native_route_tree_config_for(root, routes, found.as_ref())
}

/// What a root's last native config was made from, and the config: the
/// generations of a dev server (one per change under the routes directory)
/// build it again only when one of them moved. `hoisted` is where Node's
/// resolution from the root found the generator (`None`: Start's chain was
/// asked), so a copy installed or removed above the root is seen too.
struct NativeRouteTreeMemo {
    routes: RoutePaths,
    hoisted: Option<PathBuf>,
    package_json: PathBuf,
    package_json_stamp: FileStamp,
    tsr_config_stamp: FileStamp,
    config: Result<oj_route_tree::Config, String>,
}

static NATIVE_ROUTE_TREE_CONFIGS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, NativeRouteTreeMemo>>,
> = std::sync::LazyLock::new(Default::default);

/// [`native_route_tree_config`], kept per root between generations: the
/// package.json the version came from, tsr.config.json (which the config
/// reads) and Start's paths and options are checked, not read, while they
/// stand as they did. A root with no generator to read is asked again each
/// time: there is no file to check, and the package's generator runs then.
fn cached_native_route_tree_config(
    root: &Path,
    routes: &RoutePaths,
) -> Result<oj_route_tree::Config, String> {
    let hoisted = hoisted_router_generator(root);
    let tsr_config_stamp = file_stamp(&root.join("tsr.config.json"));
    let mut memos = NATIVE_ROUTE_TREE_CONFIGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(memo) = memos.get(root) {
        if memo.hoisted == hoisted
            && memo.tsr_config_stamp == tsr_config_stamp
            && memo.routes == *routes
            && file_stamp(&memo.package_json) == memo.package_json_stamp
        {
            return memo.config.clone();
        }
    }
    let found = installed_router_generator(root, hoisted.clone());
    let config = native_route_tree_config_for(root, routes, found.as_ref());
    match found {
        Some(found) => {
            memos.insert(
                root.to_path_buf(),
                NativeRouteTreeMemo {
                    routes: routes.clone(),
                    hoisted,
                    package_json: found.package_json,
                    package_json_stamp: found.stamp,
                    tsr_config_stamp,
                    config: config.clone(),
                },
            );
        }
        None => {
            memos.remove(root);
        }
    }
    config
}

fn native_route_tree_config_for(
    root: &Path,
    routes: &RoutePaths,
    found: Option<&InstalledRouterGenerator>,
) -> Result<oj_route_tree::Config, String> {
    use serde_json::{Map, Value};
    let Some(version) = found.map(|found| found.version.as_str()) else {
        return Err("version unknown".to_string());
    };
    if !native_route_tree_version(version) {
        return Err(format!(
            "{version} installed; oj's generator follows 1.{} through 1.{}",
            NATIVE_ROUTE_TREE_MINORS.start(),
            NATIVE_ROUTE_TREE_MINORS.end()
        ));
    }
    let mut inline = Map::new();
    let mut app_footer: Vec<Value> = Vec::new();
    let options = routes
        .options
        .as_deref()
        .and_then(|o| serde_json::from_str::<Value>(o).ok());
    if let Some(Value::Object(options)) = options {
        for (key, value) in options {
            match key.as_str() {
                "routeTreeFileFooter" => app_footer = value.as_array().cloned().unwrap_or_default(),
                // The code splitter's, read by oj's.
                "codeSplittingOptions" => {}
                _ => {
                    inline.insert(key, value);
                }
            }
        }
    }
    let path = |p: &Path| Value::String(p.to_string_lossy().into_owned());
    inline.insert("routesDirectory".to_string(), path(&routes.dir));
    inline.insert("generatedRouteTree".to_string(), path(&routes.tree));
    inline.insert("target".to_string(), Value::String("react".to_string()));
    let mut footer = vec![Value::String(route_tree_module_declaration(root, routes))];
    footer.extend(app_footer);
    inline.insert("routeTreeFileFooter".to_string(), Value::Array(footer));
    oj_route_tree::Config::load(&inline, &root.to_string_lossy()).map_err(|e| e.to_string())
}

/// The console line for the generator that ran, when it is news: the
/// package's generator, and why oj's declined (`declined`), said once per
/// reason rather than on every generation of the dev server, which runs one
/// for each change under the routes directory. Said again after oj's
/// generator took the tree back, and for a different reason. `said` is the
/// dev server's record of what was last said.
fn package_generator_news(said: &mut Option<String>, declined: Option<&str>) -> Option<String> {
    let news = declined.filter(|why| said.as_deref() != Some(*why));
    *said = declined.map(String::from);
    news.map(|why| format!("  oj start: route tree by @tanstack/router-generator ({why})"))
}

/// The generator's warnings (a run's or a failed run's) as the console gets
/// them: none under `disableLogging`, which silences the package's logger.
fn native_route_tree_warnings<'a>(
    warnings: &'a [String],
    config: &oj_route_tree::Config,
) -> &'a [String] {
    if config.disable_logging {
        &[]
    } else {
        warnings
    }
}

/// Writes `text` to `path` whole, as the package's `safeFileWrite` writes a
/// route file or the tree: into a temp file under the root's `.tanstack/tmp`
/// (the generator's own temp directory, which the watcher leaves alone),
/// renamed into place, so no reader (the server render reading the tree for
/// its route list, the bundler loading the client tree) sees a file half
/// written. The file takes the target's mode and owner, as the package's
/// does. A rename the filesystem refuses (the target on another mount) is
/// tried again from a temp directory beside the target
/// ([`write_whole_fallback_dir`]), on the target's mount and as unwatched;
/// no temp file outlives a step that failed.
fn write_whole(root: &Path, path: &Path, text: &str) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_name = format!(
        "oj-{}-{}-{name}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    );
    let staged = |dir: &Path| -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join(&tmp_name);
        std::fs::write(&tmp, text)
            .and_then(|()| keep_mode_and_owner(path, &tmp))
            .and_then(|()| std::fs::rename(&tmp, path))
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })
    };
    let Err(first) = staged(&root.join(".tanstack").join("tmp")) else {
        return Ok(());
    };
    let Some(fallback) = write_whole_fallback_dir(path) else {
        return Err(first);
    };
    let written = staged(&fallback);
    // Left as found: no directory of oj's stays beside the target.
    let _ = std::fs::remove_dir(&fallback);
    if let Some(parent) = fallback.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    written
}

/// Where [`write_whole`] stages its file when the root's temp directory is
/// on another mount than `target`: `.tanstack/tmp` beside the target, a
/// path the watcher ignores for its `.tanstack` component (`watch_relevant`)
/// and the generator's crawl for its leading dot. `None` for a target with
/// no parent.
fn write_whole_fallback_dir(target: &Path) -> Option<PathBuf> {
    Some(target.parent()?.join(".tanstack").join("tmp"))
}

/// The target's mode and owner carried to the file about to take its place,
/// as the package's `safeFileWrite` carries them (`chmod` and `chown` on its
/// temp file before the rename); no target, nothing to carry. An owner this
/// process may not set stays unset, as the package goes on past that
/// failure.
fn keep_mode_and_owner(target: &Path, tmp: &Path) -> std::io::Result<()> {
    let Ok(meta) = std::fs::metadata(target) else {
        return Ok(());
    };
    std::fs::set_permissions(tmp, meta.permissions())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = std::os::unix::fs::chown(tmp, Some(meta.uid()), Some(meta.gid()));
    }
    Ok(())
}

/// Runs oj's generator and writes what the generate script would: the route
/// files whose `createFileRoute` call it brought in line (a failed run's
/// too, as the package writes each before it fails), the tree (when it
/// changed), the client's pruned tree and the routes manifest. Answers the
/// hash of the tree's text, taken from the text itself: what the file reads
/// as once the other outputs are written is not what oj wrote when an edit
/// lands meanwhile. The generator's own errors come back as
/// `oj_route_tree::Error`.
fn write_native_route_tree(
    root: &Path,
    config: &oj_route_tree::Config,
    client: &Path,
    manifest: &Path,
) -> anyhow::Result<u64> {
    let write = |path: &Path, text: &str| -> anyhow::Result<()> {
        write_whole(root, path, text)
            .map_err(|e| anyhow::anyhow!("cannot write {}: {e}", path.display()))
    };
    let output = match oj_route_tree::generate(&root.to_string_lossy(), config) {
        Ok(output) => output,
        Err(failure) => {
            for (path, text) in &failure.route_files {
                write(Path::new(path), text)?;
            }
            // The package logs each warning as it finds it, before the
            // error that fails the run.
            for warning in native_route_tree_warnings(&failure.warnings, config) {
                eprintln!("{warning}");
            }
            return Err(failure.error.into());
        }
    };
    let client_tree = output.client_tree()?;
    for (path, text) in &output.route_files {
        write(Path::new(path), text)?;
    }
    let tree = Path::new(&config.generated_route_tree);
    let tree_hash = bytes_hash(output.route_tree.as_bytes());
    if std::fs::read_to_string(tree).ok().as_deref() != Some(output.route_tree.as_str()) {
        write(tree, &output.route_tree)?;
    }
    // The client tree and the manifest the same way: an output that did not
    // change keeps its modification time, and no watcher hears a rewrite.
    let write_if_changed = |path: &Path, text: &str| -> anyhow::Result<()> {
        if std::fs::read_to_string(path).ok().as_deref() == Some(text) {
            return Ok(());
        }
        write(path, text)
    };
    write_if_changed(manifest, &output.manifest().to_string())?;
    write_if_changed(client, &client_tree)?;
    // The package's warnings (a route file that exports no Route among
    // them, each with the file and the remedies), then the line that says
    // the tree is generated, with the count of files left out; none of it
    // under `disableLogging`, which silences the package's logger.
    for warning in native_route_tree_warnings(&output.warnings, config) {
        eprintln!("{warning}");
    }
    if config.disable_logging {
        return Ok(tree_hash);
    }
    let skipped = output.skipped_no_route.len();
    if skipped > 0 {
        let routes_dir = Path::new(&config.routes_directory);
        let routes_dir = routes_dir.strip_prefix(root).unwrap_or(routes_dir);
        oj_server::log_info!(
            "start",
            "route tree generated ({skipped} file(s) under {} export no Route, skipped)",
            routes_dir.display()
        );
    } else {
        oj_server::log_info!("start", "route tree generated");
    }
    Ok(tree_hash)
}

/// What a generation left behind.
struct GeneratedTree {
    /// Why the package's generator ran (`None`: oj's did, or the cache's
    /// restore), for the console.
    declined: Option<String>,
    /// The tree's text as the generation left it, hashed ([`bytes_hash`]):
    /// from the text oj's generator wrote, or read back right after the
    /// package's generator or the cache's restore wrote the file, before the
    /// other outputs are persisted (`None`: it cannot be read).
    tree_hash: Option<u64>,
    /// The tree is cached, or there is nothing to cache (a virtual route
    /// config decides it): no route file moved while it was made.
    settled: bool,
}

/// Generates the route tree and the client's. `keep_client_tree`: a failed
/// generation leaves the client tree as it is (the dev server's, once a
/// generation of its own has written one).
/// With `engine`, the generator runs there (the dev server's plugin host
/// engine while it boots, see [`run_script_on_engine`]) instead of in a
/// child process of its own.
fn generate_route_tree(
    root: &Path,
    routes: &RoutePaths,
    cache: &Path,
    script_env: &[(String, String)],
    keep_client_tree: bool,
    engine: Option<&oj_js::JsEngine>,
) -> anyhow::Result<GeneratedTree> {
    // The client's pruned tree (generate.mjs), beside the generated one.
    let client = cache.join(crate::start_bundle::CLIENT_ROUTE_TREE);
    let manifest = cache.join(crate::start_bundle::ROUTES_MANIFEST);
    let mut script_env = script_env.to_vec();
    script_env.push((
        "OJ_CLIENT_ROUTE_TREE".to_string(),
        client.to_string_lossy().into_owned(),
    ));
    script_env.push((
        "OJ_ROUTES_MANIFEST".to_string(),
        manifest.to_string_lossy().into_owned(),
    ));
    // Start's paths, passed inline over tsr.config.json as Start passes them.
    for (name, path) in [
        ("OJ_ROUTES_DIRECTORY", &routes.dir),
        ("OJ_GENERATED_ROUTE_TREE", &routes.tree),
        ("OJ_ROUTER_ENTRY", &routes.entries.router),
    ] {
        script_env.push((name.to_string(), path.to_string_lossy().into_owned()));
    }
    // The start entry the footer names, empty for the framework's default:
    // the variable is always set, so generate.mjs never falls back to its
    // own `src/start.*` probe under oj.
    script_env.push((
        "OJ_START_ENTRY".to_string(),
        routes
            .entries
            .start
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    ));
    script_env.extend(
        routes
            .options
            .iter()
            .map(|o| ("OJ_ROUTER_OPTIONS".to_string(), o.clone())),
    );
    let store = codegen_store(
        root,
        cache,
        "route-tree",
        Some("generate.mjs"),
        None,
        &script_env,
    );
    // Where generate.mjs says the app's routes could not make a tree: this
    // process's own file, read and removed below (a dev server and a build
    // of one app share the cache directory), and no part of the cache key.
    let error = cache.join(format!("route-tree-error.{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&error);
    script_env.push((
        "OJ_ROUTE_TREE_ERROR".to_string(),
        error.to_string_lossy().into_owned(),
    ));
    let script_env = script_env.as_slice();
    let dest = routes.tree.as_path();
    let outputs = [
        ("routeTree.gen.ts", dest),
        (crate::start_bundle::CLIENT_ROUTE_TREE, client.as_path()),
        (crate::start_bundle::ROUTES_MANIFEST, manifest.as_path()),
    ];
    // Listed once: the files the generator is given. Its own crawl is what
    // decides the tree, and a file created or removed while it runs changes
    // the routes directory the next generation is held against; the entry
    // persisted below is keyed by this list, so such a file misses it.
    let inputs: Vec<PathBuf> = list_route_files(&routes.dir).into_iter().collect();
    if routes.virtual_tree() {
        oj_server::log_info!(
            "start",
            "route tree not cached (a virtual route config decides it)"
        );
    } else {
        match store.restore(&inputs, &outputs) {
            Ok(stats) => {
                oj_server::log_info!(
                    "start",
                    "route tree restored from cache (key {}…, {} route file(s) verified in {}ms)",
                    stats.key.get(..8).unwrap_or(&stats.key),
                    stats.keyed_files,
                    stats.elapsed_ms
                );
                // A restored tree says nothing of a generator: none ran.
                return Ok(GeneratedTree {
                    declined: None,
                    tree_hash: file_hash(dest),
                    settled: true,
                });
            }
            Err(miss) => oj_server::log_info!("start", "route tree cache miss ({miss})"),
        }
    }
    // The route files as they stand before the generator runs, for
    // `persist_route_tree` to hold the tree against.
    let before = if routes.virtual_tree() {
        None
    } else {
        store.snapshot(&inputs)
    };
    // A crawl that fails writes no client tree: none is left from an
    // earlier run for the client to load.
    if !keep_client_tree {
        let _ = std::fs::remove_file(&client);
    }
    let script = cache.join("generate.mjs");
    let what = "route tree generation";
    let run_script = || match engine {
        Some(engine) => run_script_on_engine(engine, &script, script_env, what).or_else(|e| {
            // The generator's verdict on the routes stands wherever it ran;
            // anything else about the shared engine (closed under it, out
            // of memory) gets the child the generation always had.
            if error.exists() {
                return Err(e);
            }
            oj_server::log_error!(
                "start",
                "{what} on the host engine failed ({e:#}); running it in a child"
            );
            run_script_process(root, &script, script_env, what)
        }),
        None => run_script_process(root, &script, script_env, what),
    };
    // oj's own generator first; the package's for what it does not cover,
    // with the reason (`declined`) for the caller to say.
    let declined = match cached_native_route_tree_config(root, routes) {
        Ok(config) => match write_native_route_tree(root, &config, &client, &manifest) {
            Ok(tree_hash) => {
                let settled = routes.virtual_tree()
                    || persist_route_tree(&store, before.as_ref(), &routes.dir, &outputs);
                return Ok(GeneratedTree {
                    declined: None,
                    tree_hash: Some(tree_hash),
                    settled,
                });
            }
            Err(e) => match e.downcast_ref::<oj_route_tree::Error>() {
                Some(oj_route_tree::Error::Route(said)) => {
                    return Err(RouteTreeError(said.clone()).into());
                }
                Some(oj_route_tree::Error::Unsupported(why)) => why.clone(),
                None => return Err(e),
            },
        },
        Err(why) => why,
    };
    if let Err(e) = run_script() {
        // The generator's own verdict on the routes, as opposed to a script
        // that could not start, was killed or failed anywhere else.
        let said = std::fs::read_to_string(&error);
        let _ = std::fs::remove_file(&error);
        return Err(match said {
            Ok(said) => RouteTreeError(said.trim_end().to_string()).into(),
            Err(_) => e,
        });
    }
    // Read as the script left it, ahead of the persist (which hashes every
    // route file): the window for an edit to be taken as the generated text
    // is the script's exit alone.
    let tree_hash = file_hash(dest);
    let settled =
        routes.virtual_tree() || persist_route_tree(&store, before.as_ref(), &routes.dir, &outputs);
    Ok(GeneratedTree {
        declined: Some(declined),
        tree_hash,
        settled,
    })
}

/// Caches the tree just generated under the route files as they stand now,
/// unless one moved since `before` was taken (None when one could not be
/// read then). A route file away while the generator crawled, as a `git
/// rebase` leaves one for a moment, would otherwise leave a tree without its
/// route under the key of the files with it, restored on every later start;
/// a file that appeared for good during the crawl would miss the key. A file
/// the generator rewrote itself (a `createFileRoute` path it corrected) has
/// moved too. Such a tree serves uncached, and the worker, told it is not
/// settled, generates again once a route file moves (the returning file
/// counts); that one is cached. Answers whether the tree was cached.
fn persist_route_tree(
    store: &oj_cache::start_codegen::StartCodegenStore,
    before: Option<&InputSnapshot>,
    routes_dir: &Path,
    outputs: &[(&str, &Path)],
) -> bool {
    let inputs: Vec<PathBuf> = list_route_files(routes_dir).into_iter().collect();
    match store.persist_unchanged(before, &inputs, outputs) {
        Held::Still => true,
        Held::Moved => {
            oj_server::log_info!(
                "start",
                "route tree not cached (a route file moved while it was made)"
            );
            false
        }
        Held::Unreadable => {
            oj_server::log_info!(
                "start",
                "route tree not cached (a route file cannot be read)"
            );
            false
        }
    }
}

/// Dev and build resolvers differ (`dev` adds Start's dev ids), so each is
/// cached under its own kind and written to its own file.
///
/// Every source file keys the resolver, not only the ones naming
/// `createServerFn`: a server function finished on an imported builder
/// (`authedFn.handler(..)`) sits in a file that does not name the factory,
/// and what the import resolves to depends on the modules between the two.
/// So do the tsconfig files, whose `paths` an import may be spelled through,
/// and the modules the last scan read that are not source files under
/// `src/` (a `.js` builder, a `shared/` directory an alias names).
fn generate_server_fn_resolver(root: &Path, cache: &Path, dev: bool) -> anyhow::Result<()> {
    server_fn_resolver(root, cache, dev).map(|_| ())
}

/// [`generate_server_fn_resolver`], answering whether the resolver came from
/// the cache.
fn server_fn_resolver(root: &Path, cache: &Path, dev: bool) -> anyhow::Result<bool> {
    server_fn_resolver_with(root, cache, dev, || {
        crate::start_bundle::write_server_fn_resolver(root, cache, dev)
    })
}

/// [`server_fn_resolver`] with the scan that writes the resolver given.
fn server_fn_resolver_with(
    root: &Path,
    cache: &Path,
    dev: bool,
    mut write: impl FnMut() -> std::io::Result<usize>,
) -> anyhow::Result<bool> {
    let kind = if dev { "server-fn" } else { "server-fn-build" };
    let store = codegen_store(root, cache, kind, None, None, &[]);
    let file = crate::start_bundle::server_fn_resolver_file(dev);
    let dest = cache.join(file);
    let reads_file = crate::start_bundle::server_fn_reads_file(dev);
    let reads_dest = cache.join(reads_file);
    let outputs = [(file, dest.as_path()), (reads_file, reads_dest.as_path())];
    let inputs = server_fn_inputs(root, &reads_dest);
    match store.restore(&inputs, &outputs) {
        Ok(stats) => {
            oj_server::log_info!(
                "start", "server-fn resolver restored from cache (key {}…, {} source file(s), {} of {} rehashed, {}ms)",
                stats.key.get(..8).unwrap_or(&stats.key),
                stats.keyed_files,
                stats.rehashed,
                inputs.len(),
                stats.elapsed_ms
            );
            // The reads file the key was made with may be another
            // resolver's (the app went from one state to another and back):
            // the restored one names what this resolver depends on, and it
            // is this resolver's only when it gives the same inputs.
            if same_files(&inputs, &server_fn_inputs(root, &reads_dest)) {
                return Ok(true);
            }
            oj_server::log_info!(
                "start",
                "server-fn resolver cache miss (a module it read changed)"
            );
        }
        Err(miss) => oj_server::log_info!("start", "server-fn resolver cache miss ({miss})"),
    }
    let before = store.snapshot(&server_fn_inputs(root, &reads_dest));
    let count = write().map_err(|e| anyhow::anyhow!("server-fn resolver: {e}"))?;
    oj_server::log_info!("start", "server-fn resolver ({count} function(s))");
    // The scan just written names the modules this resolver depends on, so
    // the inputs are listed again. A resolver made while a source moved, or
    // that read a module outside `src/` for the first time, serves uncached:
    // the generation the watcher runs for the returning file (or the next
    // start) caches. One scan, as Start's own dev server makes none.
    let inputs = server_fn_inputs(root, &reads_dest);
    match store.persist_unchanged(before.as_ref(), &inputs, &outputs) {
        Held::Still => {}
        Held::Moved => {
            oj_server::log_info!(
                "start",
                "server-fn resolver not cached (a source moved while it was made)"
            )
        }
        Held::Unreadable => {
            oj_server::log_info!(
                "start",
                "server-fn resolver not cached (a source cannot be read)"
            )
        }
    }
    Ok(false)
}

fn same_files(a: &[PathBuf], b: &[PathBuf]) -> bool {
    let set = |files: &[PathBuf]| {
        files
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
    };
    set(a) == set(b)
}

/// A line of the reads file.
enum ScanLine<'a> {
    /// A module read, app-relative.
    Read(&'a str),
    /// A relative import asked for, app-relative as written.
    Asked(&'a str),
    /// An import that is not relative and that nothing answered.
    Unresolved { from: &'a str, specifier: &'a str },
}

fn scan_lines(reads: &str) -> impl Iterator<Item = ScanLine<'_>> {
    reads.lines().filter_map(|line| {
        if let Some(base) = line.strip_prefix(crate::start_bundle::SERVER_FN_ASKED) {
            Some(ScanLine::Asked(base))
        } else if let Some(import) = line.strip_prefix(crate::start_bundle::SERVER_FN_UNRESOLVED) {
            let (from, specifier) = import.split_once('\t')?;
            Some(ScanLine::Unresolved { from, specifier })
        } else {
            Some(ScanLine::Read(line))
        }
    })
}

/// The files keying the server-fn resolver: the source files under `src/`,
/// the modules the scan recorded in `reads_file` read wherever they are (a
/// `.js` or `.mts` module, one outside `src/`), and the file that answers
/// each import the scan asked for as of now: one created where the scan
/// found none, or one that takes another's place (a `barrel.js` beside the
/// `barrel.ts` read). With no reads file yet the key is one no resolver was
/// kept under, or one whose own reads file gives other inputs.
fn server_fn_inputs(root: &Path, reads_file: &Path) -> Vec<PathBuf> {
    let mut inputs = list_src_ts_files(root);
    // Start's resolver template decides the resolver's form: a Start
    // upgrade that changes it (or a first run that reads it) regenerates.
    let template = crate::start_bundle::start_resolver_template(root);
    inputs.extend(template.clone());
    let reads = std::fs::read_to_string(reads_file).unwrap_or_default();
    // Built for an unresolved import alone.
    let modules = oj_compiler::server_fns::FsModules::new(root);
    for line in scan_lines(&reads) {
        let rel = match line {
            ScanLine::Read(rel) => Some(rel.to_string()),
            ScanLine::Asked(base) => oj_compiler::server_fns::resolve_relative(root, base),
            ScanLine::Unresolved { from, specifier } => modules.resolve(from, specifier),
        };
        let Some(file) = rel.map(|rel| root.join(rel)).filter(|f| f.is_file()) else {
            continue;
        };
        // The template the generation read, named root-relative (`../` up to
        // one above the root): the same file as the one keyed above, under
        // one spelling, or the key before a generation and after it differ.
        if template
            .as_deref()
            .is_some_and(|t| t == crate::ssr_dev::normalize_path(&file))
        {
            continue;
        }
        inputs.push(file);
    }
    let nearer = nearer_configs(root, &inputs);
    inputs.extend(nearer);
    inputs
}

/// The package.json, tsconfig.json and jsconfig.json in the directories
/// between `root` and each of `files`, the root's own left to the store's
/// key: an import of a module is resolved through the nearest of each (a
/// package's `imports` and `exports`, a nested project's `paths`), so a
/// resolver kept under a key without them came back as it was when one of
/// them had changed what an import names.
fn nearer_configs(root: &Path, files: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = std::collections::BTreeSet::new();
    for file in files {
        let mut dir = file.parent();
        while let Some(d) = dir {
            if d == root || !d.starts_with(root) || !dirs.insert(d.to_path_buf()) {
                break;
            }
            dir = d.parent();
        }
    }
    dirs.iter()
        .flat_map(|dir| {
            ["package.json", "tsconfig.json", "jsconfig.json"].map(|name| dir.join(name))
        })
        .filter(|file| file.is_file())
        .collect()
}

/// What a batch of changed paths is to the server-fn resolver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerFnTrigger {
    /// Nothing of the resolver's.
    None,
    /// The resolver may have changed, and only what it then holds says
    /// whether it did: a removed source file, a module the last scan read
    /// for an imported builder or one that could answer an import it asked
    /// for, a file that makes an import nothing answered resolve, a file an
    /// import's resolution reads (a tsconfig, package.json). The same
    /// resolver again changes nothing for the page: a temp file that came
    /// and went, a tsconfig saved as it was.
    Scan,
    /// A source file that may declare a server function was edited: the
    /// resolver is regenerated without reading what the scan recorded. For
    /// the page it counts as a scan does: a change when the resolver it
    /// leaves is another, or could not be made.
    Declares,
}

/// Whether a batch of changed paths may change the server-fn resolver.
#[cfg(test)]
fn server_fn_inputs_changed(root: &Path, cache: &Path, changed: &[PathBuf]) -> bool {
    server_fn_trigger(root, cache, changed) != ServerFnTrigger::None
}

/// A file Vite's `reloadOnTsconfigChange` reloads the page for: one named
/// `tsconfig.json`, in whatever directory, and no other (a
/// `tsconfig.app.json`, a `jsconfig.json`, a file a tsconfig extends).
pub(crate) fn is_tsconfig_json(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "tsconfig.json")
}

/// Regenerates the dev resolver for a batch that may have changed it (or
/// the routes), answering whether the server functions changed for the
/// page: for a declaring edit or a scan, when the resolver it leaves is
/// another, or could not be made (what it holds is then unknown).
fn refresh_server_fn_resolver(
    root: &Path,
    cache: &Path,
    trigger: ServerFnTrigger,
    routes_changed: bool,
) -> bool {
    if trigger == ServerFnTrigger::None && !routes_changed {
        return false;
    }
    let resolver = cache.join(crate::start_bundle::server_fn_resolver_file(true));
    let before = std::fs::read(&resolver).ok();
    let made = generate_server_fn_resolver(root, cache, true);
    match trigger {
        // A declaring edit changes the server functions for the page only
        // when the resolver it leaves is another (a function added, removed
        // or renamed): an edit inside a handler keeps every id, the client
        // takes it as a hot update, and the server graphs drop the module
        // as they do any edited one. Counted as a change on the edit alone,
        // every save of a route with a loader reloaded the page and the
        // server's module graph.
        ServerFnTrigger::Declares | ServerFnTrigger::Scan => {
            made.is_err() || std::fs::read(&resolver).ok() != before
        }
        ServerFnTrigger::None => false,
    }
}

/// What `changed` is to the server-fn resolver ([`ServerFnTrigger`]): the
/// strongest of what each path is.
fn server_fn_trigger(root: &Path, cache: &Path, changed: &[PathBuf]) -> ServerFnTrigger {
    let reads =
        std::fs::read_to_string(cache.join(crate::start_bundle::server_fn_reads_file(true)))
            .unwrap_or_default();
    // Walked only for a JSON file not named as a tsconfig is.
    let configs = std::cell::OnceCell::new();
    // The imports nothing answered, asked again: once for the batch, and
    // only when it holds a module.
    let now_resolved = std::cell::OnceCell::new();
    // The resolver as it stands, for the files it imports.
    let resolver = std::cell::OnceCell::new();
    let resolver = || {
        resolver.get_or_init(|| {
            std::fs::read_to_string(cache.join(crate::start_bundle::server_fn_resolver_file(true)))
                .unwrap_or_default()
        })
    };
    let spelled = Spelling::new(root);
    // The modules read by their real paths, for a changed path the watcher
    // names another way than the import did (through a symlinked directory
    // of the app, in the letter case the disk has).
    let real_reads = std::cell::OnceCell::new();
    let any_read = scan_lines(&reads).any(|line| matches!(line, ScanLine::Read(_)));
    let mut trigger = ServerFnTrigger::None;
    for p in changed {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or_default();
        let source = matches!(ext, "ts" | "tsx");
        let rel = spelled.relative(p);
        let is_read = || {
            scan_lines(&reads).any(|line| matches!(line, ScanLine::Read(read) if read == rel))
                || any_read
                    && is_module(ext)
                    && spelled.real(p).is_some_and(|real| {
                        real_reads
                            .get_or_init(|| {
                                scan_lines(&reads)
                                    .filter_map(|line| match line {
                                        ScanLine::Read(read) => {
                                            std::fs::canonicalize(root.join(read)).ok()
                                        }
                                        _ => None,
                                    })
                                    .collect::<std::collections::HashSet<_>>()
                            })
                            .contains(&real)
                    })
        };
        // A source file, or a module of another kind the scan read for a
        // builder (`authed.mts`, a `.js` one), that may declare one.
        if (source || is_module(ext) && is_read())
            && std::fs::read_to_string(p).is_ok_and(|s| oj_compiler::server_fns::may_declare(&s))
        {
            return ServerFnTrigger::Declares;
        }
        if trigger == ServerFnTrigger::Scan {
            continue;
        }
        // A JSON file a config names, present or deleted (one it extended):
        // a temp an editor's safe-write or GNU sed put beside the sources
        // and removed before the batch settled is named by nothing, and is
        // none of the resolver's.
        let config = is_resolution_config(name)
            || (ext == "json"
                && configs
                    .get_or_init(|| {
                        named_resolution_configs(root)
                            .iter()
                            .map(|config| spelled.relative(config))
                            .collect::<Vec<_>>()
                    })
                    .contains(&rel));
        let read = || {
            is_read()
                || scan_lines(&reads)
                    .any(|line| matches!(line, ScanLine::Asked(base) if answers_import(base, &rel)))
        };
        let resolves = || {
            is_module(ext)
                && *now_resolved.get_or_init(|| {
                    let modules = oj_compiler::server_fns::FsModules::new(root);
                    scan_lines(&reads).any(|line| match line {
                        ScanLine::Unresolved { from, specifier } => {
                            modules.resolve(from, specifier).is_some()
                        }
                        _ => false,
                    })
                })
        };
        // A removed source file may have declared one.
        let removed = || source && !p.exists();
        // A source file the resolver imports that declares none any more
        // (its last server function was taken out): the resolver still
        // names what it had.
        let imported = || {
            source
                && resolver().contains(&format!(
                    "import({})",
                    crate::start_bundle::server_fn_module(cache, &root.join(&rel))
                ))
        };
        // A directory: the watcher may name it alone for the files that
        // came or went with it (a rename, `rm -r`). One under `src/` may
        // hold source files; one that is gone held what the scan read or
        // the resolver imports under it.
        let directory = || {
            if p.is_dir() {
                rel == "src" || rel.starts_with("src/")
            } else if p.exists() {
                false
            } else {
                let under = format!("{rel}/");
                let module = crate::start_bundle::server_fn_module(cache, &root.join(&rel));
                let imports = format!("import({}/", module.trim_end_matches('"'));
                scan_lines(&reads)
                    .any(|line| matches!(line, ScanLine::Read(read) if read.starts_with(&under)))
                    || resolver().contains(&imports)
            }
        };
        if config || read() || resolves() || removed() || imported() || directory() {
            trigger = ServerFnTrigger::Scan;
        }
    }
    trigger
}

/// How the watcher's paths are matched with the reads file's: see
/// [`Spelling::relative`]. Real paths are asked for once per directory, so
/// a large batch (a checkout) costs one lookup for each directory it
/// touches.
struct Spelling<'a> {
    root: &'a Path,
    real_root: std::cell::OnceCell<Option<PathBuf>>,
    dirs: std::cell::RefCell<std::collections::HashMap<PathBuf, Option<PathBuf>>>,
}

impl<'a> Spelling<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            real_root: std::cell::OnceCell::new(),
            dirs: Default::default(),
        }
    }

    /// `path` by its real path: its directory's, since the file may be gone.
    fn real(&self, path: &Path) -> Option<PathBuf> {
        let (dir, name) = (path.parent()?, path.file_name()?);
        let mut dirs = self.dirs.borrow_mut();
        let real = match dirs.get(dir) {
            Some(real) => real.clone(),
            None => {
                let real = std::fs::canonicalize(dir).ok();
                dirs.insert(dir.to_path_buf(), real.clone());
                real
            }
        };
        Some(real?.join(name))
    }

    /// `path` as the reads file names a file: relative to the root with `/`
    /// between its parts, or whole when it is not under it. The watcher may
    /// name a file another way than the root is written (the root reached
    /// through a symlink, `/var` for `/private/var`, a Windows path with or
    /// without its `\\?\` prefix), so a path that is not under the root as
    /// written is tried again by its real path.
    fn relative(&self, path: &Path) -> String {
        let shown = |rel: &Path| rel.to_string_lossy().replace('\\', "/");
        if let Ok(rel) = path.strip_prefix(self.root) {
            return shown(rel);
        }
        let real_root = self
            .real_root
            .get_or_init(|| std::fs::canonicalize(self.root).ok());
        let under = |path: &Path| {
            path.strip_prefix(self.root)
                .ok()
                .or_else(|| path.strip_prefix(real_root.as_deref()?).ok())
                .map(shown)
        };
        self.real(path)
            .as_deref()
            .and_then(under)
            .or_else(|| under(path))
            .unwrap_or_else(|| shown(path))
    }
}

/// [`Spelling::relative`], for one path.
#[cfg(test)]
fn app_relative(root: &Path, path: &Path) -> String {
    Spelling::new(root).relative(path)
}

/// An extension an import of the app's may be answered by: Vite's
/// `DEFAULT_EXTENSIONS` less `.json`, which declares nothing, and the
/// CommonJS pair, which an import names in full (`./x.cjs`, answered by
/// `x.cts` too).
fn is_module(ext: &str) -> bool {
    matches!(
        ext,
        "mjs" | "js" | "mts" | "ts" | "jsx" | "tsx" | "cjs" | "cts"
    )
}

/// Whether the file at `rel` could answer a relative import written as
/// `base` (both app-relative): the file itself, or a module that is `base`
/// with an extension, a `.js` import's TypeScript source, or the
/// directory's index. A file of another kind beside it (`authed.json`,
/// `authed.css`) answers no import of `./authed`.
fn answers_import(base: &str, rel: &str) -> bool {
    if rel == base {
        return true;
    }
    let stem = |path: &str| -> String {
        let cut = path.rfind('.').filter(|dot| !path[*dot..].contains('/'));
        path[..cut.unwrap_or(path.len())].to_string()
    };
    let ext = rel
        .rsplit_once('.')
        .map_or("", |(_, ext)| ext)
        .trim_end_matches('/');
    let file = stem(rel);
    is_module(ext) && (file == base || file == format!("{base}/index") || file == stem(base))
}

/// A file name that decides how an import resolves: the tsconfig files
/// (`paths`) and package.json (`imports`).
fn is_resolution_config(name: &str) -> bool {
    name == "package.json"
        || name == "jsconfig.json"
        || (name.starts_with("tsconfig") && name.ends_with(".json"))
}

/// The tsconfig files an import of the app may resolve through, sorted: the
/// ones at the root and under `src/` (the config nearest the importer owns
/// it), and the files those name by a relative `extends` or a `references`
/// path, whatever they are called and wherever they are. A config extended
/// from a package is keyed by the lockfile.
fn resolution_configs(root: &Path) -> Vec<PathBuf> {
    resolution_configs_with(root, false)
}

/// [`resolution_configs`] and, besides, every file a config names by a
/// relative `extends` or `references` path whether or not it exists (as the
/// file itself, as `<name>.json`, as `<dir>/tsconfig.json`): the set a
/// deleted JSON file is checked against, since the file a config extended is
/// gone by then.
fn named_resolution_configs(root: &Path) -> Vec<PathBuf> {
    resolution_configs_with(root, true)
}

fn resolution_configs_with(root: &Path, with_missing: bool) -> Vec<PathBuf> {
    fn named(dir: &Path, deep: bool, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            let name = e.file_name();
            let name = name.to_string_lossy();
            if p.is_dir() {
                if deep && name != "node_modules" {
                    named(&p, deep, out);
                }
            } else if name != "package.json" && is_resolution_config(&name) {
                out.push(p);
            }
        }
    }
    let mut pending = Vec::new();
    let mut missing = Vec::new();
    named(root, false, &mut pending);
    named(&root.join("src"), true, &mut pending);
    static NAMED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#""(?:extends|path)"\s*:\s*(?:\[\s*)?((?:"[^"]*"\s*,?\s*)+)"#).unwrap()
    });
    static QUOTED: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#""([^"]*)""#).unwrap());
    let mut out: Vec<PathBuf> = Vec::new();
    while let Some(config) = pending.pop() {
        if out.contains(&config) {
            continue;
        }
        let text = std::fs::read_to_string(&config).unwrap_or_default();
        let dir = config.parent().unwrap_or(root).to_path_buf();
        out.push(config);
        for list in NAMED.captures_iter(&text) {
            for target in QUOTED.captures_iter(&list[1]) {
                let target = &target[1];
                if !target.starts_with('.') {
                    continue;
                }
                let path = crate::ssr_dev::normalize_path(&dir.join(target));
                let candidates = [
                    path.clone(),
                    PathBuf::from(format!("{}.json", path.display())),
                    path.join("tsconfig.json"),
                ];
                let found = candidates.iter().find(|candidate| candidate.is_file());
                if with_missing {
                    missing.extend(candidates.iter().filter(|c| !c.is_file()).cloned());
                }
                pending.extend(found.cloned());
            }
        }
    }
    if with_missing {
        for path in missing {
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn list_src_ts_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "ts" || x == "tsx") {
                out.push(p);
            }
        }
    }
    walk(&root.join("src"), &mut out);
    out
}

/// Runs a Start codegen script in a fresh `oj start-script` child process
/// (the embedded engine, one process per run), replacing the long-lived
/// ScriptEngine the dev server briefly used. In-process, rolldown's binding
/// keeps native memory resident after every `build()` (its mimalloc holds
/// finished builds' pages, rolldown/rolldown#10985) on top of the dev server
/// itself; only process exit releases all of it, as the retired one-shot
/// `node` spawns did. The client bundle is the exception: it runs on one
/// long-lived [`ClientBundler`] for plugin state, which frees each build's
/// outputs and purges on free to stay near one build's footprint. The env
/// pairs travel on stdin (they used to be spawn env; argv would print values
/// in `ps`).
fn run_script_process(
    root: &Path,
    script: &Path,
    env: &[(String, String)],
    what: &str,
) -> anyhow::Result<()> {
    let exe = std::env::current_exe().map_err(|e| anyhow::anyhow!("oj executable path: {e}"))?;
    let mut child = std::process::Command::new(exe)
        .arg("start-script")
        .env("OJ_PARENT_PID", std::process::id().to_string())
        .arg(script)
        .arg("--root")
        .arg(root)
        .current_dir(root)
        .env(
            oj_server::plugins::PARENT_PID_ENV,
            std::process::id().to_string(),
        )
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("could not run {what}: {e}"))?;
    oj_server::boot_phase(&format!("{what}: child {} spawned", child.id()));
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin
            .write_all(serde_json::to_string(env)?.as_bytes())
            .map_err(|e| anyhow::anyhow!("could not send {what} env: {e}"))?;
        // Dropping closes the pipe; the child's read_to_string completes.
    }
    let status = child
        .wait()
        .map_err(|e| anyhow::anyhow!("could not wait for {what}: {e}"))?;
    oj_server::boot_phase(&format!("{what}: child exited ({status})"));
    if !status.success() {
        anyhow::bail!("{what} failed");
    }
    Ok(())
}

/// `run(env, { shared: true })` of `script` on `engine`: the dev server's
/// plugin host engine, before its host exists (a Start boot's route tree
/// generation, which ran in a child node process for the memory of the
/// client bundle's rolldown, which the generator never used). Calls
/// multiplex on the isolate, so the run shares it with the vite import under
/// way, and the plugins run there next: the script takes its values as an
/// argument and leaves the isolate's process state as it found it. Blocking,
/// on a runtime of this thread's own, as the extraction runs its engine jobs.
fn run_script_on_engine(
    engine: &oj_js::JsEngine,
    script: &Path,
    env: &[(String, String)],
    what: &str,
) -> anyhow::Result<()> {
    oj_server::boot_phase(&format!("{what}: on the host engine"));
    let env_obj: serde_json::Map<String, serde_json::Value> = env
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("{what}: runtime: {e}"))?;
    let result = rt.block_on(engine.call(
        script.to_string_lossy().into_owned(),
        "run",
        vec![
            serde_json::Value::Object(env_obj),
            serde_json::json!({ "shared": true }),
        ],
        None,
    ));
    oj_server::boot_phase(&format!(
        "{what}: host engine {}",
        if result.is_ok() { "done" } else { "failed" }
    ));
    result
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("{what} failed: {e}"))
}

/// An error frame marked as the client bundle's own failure (`build`), so
/// the pages can tell its overlay from one a plugin's error raised when
/// the bundle builds again.
fn build_error_frame(frame: String) -> String {
    match serde_json::from_str::<serde_json::Value>(&frame) {
        Ok(serde_json::Value::Object(mut fields)) => {
            fields.insert("build".into(), true.into());
            serde_json::Value::Object(fields).to_string()
        }
        _ => frame,
    }
}

/// Tells the pages the client bundle builds again after a failure.
const BUILD_OK_FRAME: &str = r#"{"type":"oj:build-ok"}"#;

/// Where the client bundle records its failure (Vite's
/// prepareError shape); absent after a success.
const CLIENT_ERROR_FILE: &str = "client-error.json";
/// Where the client bundle records whether a rebundle's changes all reached
/// the pages as hot updates.
const CLIENT_HMR_FILE: &str = "client-hmr.json";

/// The client bundle's recorded failure as the `{type:"error", err}` frame
/// Vite's bundled dev sends its clients; None when no bundle failed.
fn client_error_frame(cache: &Path) -> Option<String> {
    let bytes = std::fs::read(cache.join(CLIENT_ERROR_FILE)).ok()?;
    let err: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some(serde_json::json!({ "type": "error", "err": err }).to_string())
}

/// The error frame for a client bundle that failed before the app's build
/// ran (rolldown failing to resolve or load, the bundler exiting), which
/// leaves no client-error.json: the overlay names the bundler's error.
fn bundler_failure_frame(reason: &str) -> String {
    // The bundler's reply is one line, its stack frames joined by spaces.
    let message = reason
        .find("    at ")
        .map_or(reason, |at| &reason[..at])
        .trim_end();
    serde_json::json!({ "type": "error", "err": { "message": message, "stack": reason } })
        .to_string()
}

/// A file a compiled stylesheet can read: a sheet in any language oj
/// compiles (a partial or a `composes` source included) or the PostCSS or
/// Tailwind config.
pub(crate) fn is_style_input(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if matches!(
        ext,
        "css" | "scss" | "sass" | "less" | "styl" | "stylus" | "pcss" | "postcss" | "sss"
    ) {
        return true;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.starts_with("postcss.config.")
        || name.starts_with(".postcssrc")
        || name.starts_with("tailwind.config.")
}

/// The dev session's client bundler (start_bundle::dev), in process on oj's
/// rolldown.
pub(crate) type ClientBundler = crate::start_bundle::dev::DevBundler;

/// The stylesheets the last bundle's hot updates imported for the first time
/// (client-hmr.json `css`).
fn hot_styles_added(cache: &Path) -> Vec<String> {
    std::fs::read_to_string(cache.join(CLIENT_HMR_FILE))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| serde_json::from_value(v.get("css")?.clone()).ok())
        .unwrap_or_default()
}

fn start_bundle_store(root: &Path, mode: &str) -> oj_cache::start_bundle::StartBundleStore {
    oj_cache::start_bundle::StartBundleStore::for_mode(
        root,
        env!("CARGO_PKG_VERSION"),
        oj_cache::integrity::VerifyMode::Standard,
        mode,
    )
}

/// The client bundle's store, keyed by what the bundle depends on beyond its
/// closure: the route trees, the config and its imports, the defines its
/// code inlines, and whether it is built for hot updates (the Fast Refresh
/// plugins and the engine's runtime are in a hot bundle alone).
fn keyed_bundle_store(
    bundler: &ClientBundler,
    root: &Path,
    mode: &str,
) -> oj_cache::start_bundle::StartBundleStore {
    start_bundle_store(root, mode)
        .keyed_by_files(&bundler.cache_key_files())
        .keyed_by("defines", &bundler.cache_key_defines())
        .keyed_by("hot", if bundler.hot_bundle() { "1" } else { "0" })
        .keyed_by("source-tags", &bundler.cache_key_source_tags())
}

/// Caches the bundle just written, unless a file it was built from was saved
/// since the bundler read it: the store keys a bundle by its files' contents
/// as they are now, and that key would name sources this bundle does not
/// hold (every later boot would restore it for them). The save's own
/// rebundle, or the next boot, caches the bundle that does. Vite keeps a
/// transform result only when its module was not invalidated while it ran
/// (`loadAndTransform`).
fn persist_as_built(
    bundler: &ClientBundler,
    store: &oj_cache::start_bundle::StartBundleStore,
    cache: &Path,
) -> Option<(String, oj_cache::start_bundle::PinnedBundle)> {
    let mut as_built = true;
    let stored = store.persist_if(cache, || {
        as_built = bundler.inputs_as_built();
        as_built
    });
    if !as_built {
        oj_server::log_info!(
            "start",
            "client bundle not cached (a source file changed since the bundler read it)"
        );
    }
    stored
}

fn bundle_client_entry_cached(
    bundler: &ClientBundler,
    cache: &Path,
    mode: &str,
) -> anyhow::Result<oj_cache::start_bundle::PinnedBundle> {
    let root = bundler.root();
    let _ = std::fs::remove_file(cache.join(CLIENT_ERROR_FILE));
    let store = keyed_bundle_store(bundler, root, mode);
    let stylex = bundler.stylex();
    match store.restore(cache, |scopes| restorable_glob_members(scopes, cache)) {
        // A restored bundle never ran the StyleX transform: its modules'
        // rules come from the sidecar saved with it, or it is rebuilt.
        Ok((stats, _))
            if stylex
                .is_some_and(|p| !crate::stylex_plugin::restore_rules(p, cache, &stats.key)) =>
        {
            oj_server::log_info!(
                "start",
                "client bundle cache miss (no StyleX rules saved for it)"
            )
        }
        Ok((stats, _)) if has_generated_sheets(cache, &stats.key) => oj_server::log_info!(
            "start",
            "client bundle cache miss (a plugin generates a stylesheet from its modules)"
        ),
        Ok((stats, pinned)) => {
            bundler.note_restored(&stats.inputs);
            let rehashed = match stats.rehashed {
                0 => String::new(),
                n => format!(", {n} re-hashed"),
            };
            oj_server::log_info!(
                "start", "client bundle restored from cache (key {}…, {} chunks, {} files verified in {}ms{rehashed})",
                stats.key.get(..8).unwrap_or(&stats.key),
                stats.chunks,
                stats.files,
                stats.elapsed_ms
            );
            return Ok(pinned);
        }
        Err(miss) => oj_server::log_info!("start", "client bundle cache miss ({miss})"),
    }
    bundler.bundle(&[], false)?;
    if !bundler.cacheable() {
        oj_server::log_info!(
            "start",
            "client bundle not cached (built without the app's plugin host)"
        );
    } else if let Some((key, pinned)) = persist_as_built(bundler, &store, cache) {
        save_stylex_rules(bundler, cache, &key);
        save_generated_sheets(bundler, cache, &key);
        oj_server::log_info!(
            "start",
            "client bundle cached (key {}…, {} chunks)",
            key.get(..8).unwrap_or(&key),
            pinned.len()
        );
        return Ok(pinned);
    }
    oj_cache::start_bundle::PinnedBundle::from_build_dir(cache)
        .ok_or_else(|| anyhow::anyhow!("client chunk index missing after successful bundle"))
}

// Client module count written by the client bundle, for update/boot narration.
fn client_module_count(cache: &Path) -> usize {
    std::fs::read_to_string(cache.join("client-entry.modules"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// Vite's rule for the dev server too: the shell's NODE_ENV wins (so
/// `NODE_ENV=production oj dev` is PROD, as in Vite and oj's generic server),
/// else `.env[.mode]` NODE_ENV=development, else development.
/// What the Start scripts (route codegen, the SSR runtime's `process.env`)
/// see: the app root and cache, NODE_ENV, and every var of the mode's `.env`
/// files, the shell winning, as TanStack Start's load-env plugin assigns them.
fn script_vars(env: &oj_env::Env, root: &Path, app_env: &oj_env::AppEnv) -> Vec<(String, String)> {
    let mut vars = vec![
        (
            "OJ_APP_ROOT".to_string(),
            root.to_string_lossy().into_owned(),
        ),
        (
            "OJ_CACHE_ROOT".to_string(),
            oj_cache::cache_root(root).to_string_lossy().into_owned(),
        ),
        ("NODE_ENV".to_string(), app_env.node_env().to_string()),
    ];
    vars.extend(crate::start_bundle::dotenv_process_vars(env, app_env));
    vars
}

fn app_uses_tailwind(root: &Path) -> bool {
    std::fs::read_to_string(root.join("package.json"))
        .map(|s| {
            s.contains("@tailwindcss/postcss")
                || s.contains("@tailwindcss/vite")
                || s.contains("\"tailwindcss\"")
        })
        .unwrap_or(false)
}

async fn compile_css(
    state: &StartState,
    host: &Arc<oj_server::css_engine::CssEngine>,
    source: &str,
    path: &Path,
) -> Option<String> {
    let (css, deps) = host
        .compile_path_tracked(source, path, serde_json::Value::Null, true)
        .await
        .ok()?;
    let mut known = state
        .sheet_deps
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    known.extend(
        deps.files
            .into_iter()
            .filter(|dep| dep != path)
            .map(|dep| std::fs::canonicalize(&dep).unwrap_or(dep)),
    );
    Some(css)
}

/// Whether `file` is a stylesheet one of the pages' linked sheets read when
/// it was compiled: by the CSS engine ([`compile_css`]), or by the app's
/// plugins, which name what a sheet reads with `addWatchFile`.
async fn linked_sheet_reads(state: &StartState, file: &Path) -> bool {
    let sheet = file
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(oj_server::is_style_ext);
    if !sheet || !watch_relevant(file, &state.routes.tree) {
        return false;
    }
    let real = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    if state
        .sheet_deps
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&real)
    {
        return true;
    }
    let Some(host) = state.bundler.plugin_host().await else {
        return false;
    };
    host.watch_files()
        .await
        .unwrap_or_default()
        .iter()
        .any(|watched| Path::new(watched) == file || Path::new(watched) == real)
}

#[derive(Debug, PartialEq)]
enum Route {
    Document,
    /// A GET whose last segment has an extension (`/robots.txt`), or a page
    /// request to one of oj's `/@` urls: the file or module, else SSR.
    StaticOrDocument,
    Api,
    Pass,
}

#[cfg(test)]
fn classify(req: &Request, proxy_prefixes: &[String]) -> Route {
    classify_path(
        req.uri().path(),
        req.uri().path(),
        req.method(),
        req.headers(),
        proxy_prefixes,
    )
}

/// [`classify`] with `path` the request's path past the dev `base` (what
/// oj's own routes see) and `raw` the path as sent (what `server.proxy`
/// matches, as Vite's proxy runs ahead of its base middleware).
fn classify_path(
    path: &str,
    raw: &str,
    method: &Method,
    headers: &header::HeaderMap,
    proxy_prefixes: &[String],
) -> Route {
    // oj's own urls go first; a page request one of them misses reaches SSR.
    if oj_server::is_dev_server_request(path, headers) {
        return if path.starts_with("/@")
            && matches!(*method, Method::GET | Method::HEAD)
            && oj_server::is_page_request(headers)
        {
            Route::StaticOrDocument
        } else {
            Route::Pass
        };
    }
    if proxy_prefixes.iter().any(|p| raw.starts_with(p.as_str())) {
        return Route::Pass;
    }
    // A dotted non-GET (`POST /api/export.csv`, `PUT /files/a.b`) can only be
    // the app's: static files and modules are GET-only, so it goes straight
    // to the SSR handler like every other request nothing else owns.
    let last = path.rsplit('/').next().unwrap_or("");
    if last != "index.html" && last.contains('.') {
        return if *method == Method::GET {
            Route::StaticOrDocument
        } else {
            Route::Api
        };
    }
    if proxy_prefixes.iter().any(|p| raw.starts_with(p.as_str())) {
        return Route::Pass;
    }
    match *method {
        Method::GET => Route::Document,
        _ => Route::Api,
    }
}

fn document_url(url: &str) -> String {
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p, format!("?{q}")),
        None => (url, String::new()),
    };
    let path = match path.strip_suffix("/index.html") {
        Some(prefix) => format!("{prefix}/"),
        None => path.to_string(),
    };
    format!("{path}{query}")
}

/// `path` with the dev `base` stripped (Vite's base middleware); a path
/// outside it is left as it is.
fn strip_base<'a>(base: &str, path: &'a str) -> &'a str {
    match path.strip_prefix(base) {
        Some(rest) if !base.is_empty() && rest.starts_with('/') => rest,
        _ => path,
    }
}

/// `/@vite/client` under Start dev: oj's dev client, as the inner server
/// answers it, after a check that leaves the socket to the Start client on a
/// document oj rendered. Its live-reload tag follows the stream's last chunk,
/// so while the document still parses the decision waits for its end.
fn page_client_js(base: &str, path: &str) -> Option<String> {
    match path {
        "/@vite/client" => Some(format!(
            "import \"{base}/@vite/env\";\nimport \"{base}/@oj-start/page-client.js\";\nexport * from \"{base}/@oj/client.js\";\n"
        )),
        "/@oj-start/page-client.js" => Some(
            "if (document.querySelector('script[src*=\"/@oj-start/live-reload.js\"]:not([data-oj-hmr=\"page\"])')) globalThis.__ojPageClient = \"start\";\n\
             else if (document.readyState === \"loading\") globalThis.__ojPageClient = \"pending\";\n"
                .to_string(),
        ),
        _ => None,
    }
}

/// The Start dev host's own urls (its client, chunks, patches and route
/// list); `None` for any other path.
async fn serve_start_url(
    state: &Arc<StartState>,
    path: &str,
    req: &axum::http::request::Parts,
) -> Option<Response> {
    if path == "/@oj-start/live-reload.js" {
        return Some(match tokio::fs::read_to_string(&state.live_reload).await {
            Ok(js) => (
                [
                    (header::CONTENT_TYPE, "text/javascript"),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                render_live_reload(
                    &js,
                    state.hmr_overlay,
                    &state.base,
                    crate::start_reloads::stamp_in(req.uri.query()),
                    crate::start_hot::hot_change_in(req.uri.query()),
                    state.hmr_ping,
                ),
            )
                .into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("oj start: live-reload client: {e}"),
            )
                .into_response(),
        });
    }
    // The overlay element the live-reload client shows build errors in,
    // written beside it by write_start_assets.
    if path == "/@oj-start/error-overlay.js" {
        let overlay = state.live_reload.with_file_name("error-overlay.js");
        return Some(serve_js(&overlay, "error overlay").await);
    }
    // The app's routes, for a host UI's route picker: oj's own answer, never
    // the app's router (which has no such route and would render its 404).
    if path == crate::start_routes::PATH {
        return Some(routes_json(state, &req.method).await);
    }
    if path == crate::start_hot::ENGINE_PATH {
        return Some(match crate::start_hot::engine_module(req.uri.query()) {
            // The tag is in the url: the answer never changes.
            Some(module) => (
                [
                    (header::CONTENT_TYPE, "text/javascript"),
                    (header::CACHE_CONTROL, "max-age=31536000, immutable"),
                ],
                module,
            )
                .into_response(),
            None => (StatusCode::NOT_FOUND, "oj start: no such engine tag").into_response(),
        });
    }
    if path == crate::start_hot::LAZY_PATH {
        if req.method != Method::GET {
            return Some((StatusCode::METHOD_NOT_ALLOWED, "oj start: lazy: GET").into_response());
        }
        return Some(lazy_chunk(state, req.uri.query()).await);
    }
    if let Some(name) = path.strip_prefix(crate::start_hot::PATCH_PREFIX) {
        let client = req.uri.query().and_then(|q| {
            q.split('&')
                .find_map(|kv| kv.strip_prefix("clientId=").map(percent_decode))
        });
        if let Some(kept) = state.bundler.hot.take(name, client.as_deref()) {
            return Some(kept);
        }
        return Some(state.bundler.hot.serve(name));
    }
    if let Some(rest) = path.strip_prefix("/@oj-start/fs/") {
        return Some(serve_fs_asset(state, &format!("/{rest}")).await);
    }
    if let Some(rest) = path.strip_prefix(crate::start_bundle::assets::DEV_ID_BASE) {
        let Some(id) = served_sheet_id(rest) else {
            return Some(
                (
                    StatusCode::FORBIDDEN,
                    "oj start: not a plugin-served stylesheet",
                )
                    .into_response(),
            );
        };
        return Some(match css_body(state, Path::new(&id)).await {
            Some(body) => css_response(body),
            None => (StatusCode::NOT_FOUND, "oj start: no such stylesheet").into_response(),
        });
    }
    // Not for a page navigation to `/@vite/client`, which Vite's transform
    // middleware never answers: that one is the app's, like any other page.
    if oj_server::is_dev_server_request(path, &req.headers) {
        if let Some(js) = page_client_js(&state.base, path) {
            // Vite's `send`: `no-cache`, and `server.headers` on its client.
            return Some(with_dev_headers(
                state,
                (
                    [
                        (header::CONTENT_TYPE, "text/javascript"),
                        (header::CACHE_CONTROL, "no-cache"),
                    ],
                    js,
                )
                    .into_response(),
            ));
        }
    }
    if let Some(name) = path.strip_prefix("/@oj-start/") {
        let page = oj_server::is_page_request(&req.headers);
        return Some(serve_client_chunk(state, &req.headers, name, page).await);
    }
    None
}

async fn start_route(State(state): State<Arc<StartState>>, req: Request, next: Next) -> Response {
    // oj's own urls answer under `base` too, as Vite's do; a document or a
    // server function is forwarded with its full url.
    let path = strip_base(&state.base, req.uri().path()).to_string();
    let path = path.as_str();
    if path == "/@oj-start/hmr" {
        let (mut parts, _) = req.into_parts();
        return match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
            Ok(ws) => {
                // The page's stamp (the changes its document had): a change it
                // missed while loading reloads it as soon as it connects.
                let epoch = state.reloads.page(parts.uri.query());
                // Subscribed before the replay read: an error landing between
                // the two arrives twice, never not at all.
                let errors = state.error_tx.subscribe();
                let replay = state
                    .build_error
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                // Hot updates reach a page unless a full-reload HMR gate
                // reloads every edit; a granular gate parks them for its flush
                // (HotUpdates::set_gate).
                let has = crate::start_hot::hot_change_in(parts.uri.query());
                let hot = state.bundler.hot_enabled().then(|| {
                    let weak = Arc::downgrade(&state);
                    let owed = {
                        let weak = weak.clone();
                        let query = parts.uri.query().map(str::to_string);
                        Arc::new(move || {
                            weak.upgrade()
                                .is_some_and(|state| state.reloads.owed(query.as_deref()))
                        })
                    };
                    HotPage {
                        has,
                        owed,
                        another_run: state.reloads.another_run(parts.uri.query()),
                        bundler: Arc::clone(&state.bundler),
                        frames: state.bundler.hot.subscribe(),
                        reload_needed: Arc::new(move || {
                            if let Some(state) = weak.upgrade() {
                                state.page_needs_reload();
                            }
                        }),
                    }
                });
                // Echo the `oj-hmr` subprotocol when a client offers it: the
                // positive identity signal for readiness probes, exactly as
                // Vite's `vite-hmr` echo is theirs. oj's own client offers no
                // subprotocol and is untouched (no match, no header).
                // A viewer is a page: a client that offers the subprotocol (a
                // readiness probe, a tool) never answers a snippet.
                let offers_protocol = parts
                    .headers
                    .get(header::SEC_WEBSOCKET_PROTOCOL)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.split(',').any(|p| p.trim() == "oj-hmr"));
                // Nor is the Start client of a document a worker environment
                // rendered (`hmr=page` on its dial): the dev client's own socket
                // is that page's viewer, counted by the inner server.
                let page_hmr = parts
                    .uri
                    .query()
                    .is_some_and(|q| q.split('&').any(|kv| kv == "hmr=page"));
                let events = PageEvents {
                    frames: state.ws_tx.subscribe(),
                    to_plugins: Arc::clone(&state.to_plugins),
                    viewer: if offers_protocol || page_hmr {
                        None
                    } else {
                        state.client_events.viewer()
                    },
                    client: Some(state.client_events.clone()),
                };
                let ping = state.hmr_ping;
                ws.protocols(["oj-hmr"]).on_upgrade(move |socket| {
                    start_hmr_socket(socket, epoch, errors, replay, hot, Some(events), ping)
                })
            }
            Err(e) => e.into_response(),
        };
    }
    let (parts, body) = req.into_parts();
    let own = serve_start_url(&state, path, &parts).await;
    let req = Request::from_parts(parts, body);
    if let Some(resp) = own {
        // A page request for a name oj does not serve (`/@oj-start/posts`).
        if resp.status() != StatusCode::NOT_FOUND
            || !matches!(*req.method(), Method::GET | Method::HEAD)
            || !oj_server::is_page_request(req.headers())
        {
            return resp;
        }
        return forward_document(&state, path_and_query(&req), req.headers(), None).await;
    }
    if path.starts_with("/_serverFn/") {
        return forward_with_body(&state, req).await;
    }
    // A WebSocket upgrade is never a document: the inner app owns them all
    // (vite-hmr endpoint, `ws: true` proxies, plugin `upgrade` listeners).
    if oj_server::is_websocket_upgrade(req.headers()) {
        return next.run(req).await;
    }
    let route = classify_path(
        path,
        req.uri().path(),
        req.method(),
        req.headers(),
        &state.proxy_prefixes,
    );
    // A file under `publicDir` answers before the router and the SSR handler
    // see the request, as Vite's servePublicMiddleware runs ahead of its html
    // middlewares for every appType: `/hub/index.html` is that file, not the
    // `/hub/` document (which the router would redirect or 404), and a
    // dotted or extensionless public path is never the app's 404. Not for a
    // proxied prefix (`Route::Pass`): Vite's proxy middleware comes before
    // its public one.
    if !matches!(route, Route::Pass) {
        if let Some(hit) = public_file(
            &state,
            req.uri().path(),
            path,
            req.uri().query(),
            req.method(),
        )
        .await
        {
            // A plugin's configureServer middleware comes before the public
            // one in Vite: where the plugin middleware is asked first (a
            // document), it still is.
            if matches!(route, Route::Document) && state.plugin_serve.mw_port().is_some() {
                let raw = path_and_query(&req);
                return forward_document(&state, raw, req.headers(), Some(hit)).await;
            }
            return public_response(&state, &hit, req.method(), req.headers()).await;
        }
    }
    match route {
        Route::Document => {
            let raw = path_and_query(&req);
            forward_document(&state, raw, req.headers(), None).await
        }
        Route::StaticOrDocument => {
            let raw = path_and_query(&req);
            let headers = req.headers().clone();
            let resp = next.run(req).await;
            if resp.status() != StatusCode::NOT_FOUND {
                return resp;
            }
            forward_document(&state, raw, &headers, None).await
        }
        Route::Api => forward_with_body(&state, req).await,
        Route::Pass => next.run(req).await,
    }
}

/// A page's end of the hot updates: its patches arrive here, and what it
/// says (its runtime id, a delivered patch, a reload it needs) goes to the
/// bundler.
struct HotPage {
    bundler: Arc<ClientBundler>,
    frames: broadcast::Receiver<Arc<crate::start_hot::Frame>>,
    reload_needed: Arc<dyn Fn() + Send + Sync>,
    /// The hot changes the page says it has (`h` on its socket's url).
    has: Option<u64>,
    /// Its document was served by another run of the dev server.
    another_run: bool,
    /// Whether a reload is owed to it now (see [`crate::start_reloads::Epochs::owed`]).
    owed: Arc<dyn Fn() -> bool + Send + Sync>,
}

type ToPlugins = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// The custom events Vite's ws server carries both ways: a plugin's
/// `server.ws.send` (on the editor channel) to the page, the page's
/// `import.meta.hot.send` to the plugins.
struct PageEvents {
    frames: broadcast::Receiver<String>,
    to_plugins: ToPlugins,
    /// The inner server's take on the page's custom frames (forwarded
    /// console, the viewer bridge's answers); None in the harness.
    client: Option<oj_server::ClientEvents>,
    /// `--viewer-bridge`: this page, counted while the socket lives.
    viewer: Option<oj_server::Viewer>,
}

/// A plugin's frame on the editor channel the page should see: only custom
/// events (the channel also carries the plain dev path's own HMR frames).
fn page_custom_frame(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .is_ok_and(|v| v["type"] == "custom" && v["event"].is_string())
}

/// Sent on connect to a page whose document is older than the published
/// changes (see start_reloads). A client that knows no such frame reloads.
const BEHIND_FRAME: &str = r#"{"type":"oj:behind"}"#;
/// [`BEHIND_FRAME`] for a hot change the page missed.
const HOT_BEHIND_FRAME: &str = r#"{"type":"oj:behind","hot":true}"#;
/// Sent to every page socket each [`StartState::hmr_ping`] while it is open.
/// The page's live-reload client treats any frame as proof the socket is
/// alive and replaces one that stays silent for longer than a few pings: a
/// connection dropped on the way (a proxy, a load balancer, a sleeping
/// laptop) without a close never fires the browser's `onclose`, so the page
/// would otherwise keep a dead socket, and miss every change, until a manual
/// refresh. The keepalive also keeps idle-timeout middleboxes from cutting it.
/// A text frame, as page scripts never see the protocol's own pings.
const PING_FRAME: &str = r#"{"type":"oj:ping"}"#;
/// The close reason a page socket gets when its page's end stopped
/// answering pings, as engine.io's "ping timeout" and Phoenix's "heartbeat
/// timeout".
const PING_TIMEOUT_REASON: &str = "oj: ping timeout";

async fn start_hmr_socket(
    mut socket: WebSocket,
    mut epoch: crate::start_reloads::PageEpoch,
    mut errors: broadcast::Receiver<String>,
    replay: Option<String>,
    mut hot: Option<HotPage>,
    mut events: Option<PageEvents>,
    ping: Option<Duration>,
) {
    use crate::start_hot::PageMessage;
    // Each tick also sends the protocol's own ping, which the browser's
    // network stack answers by itself: a page paused at a breakpoint or in
    // an alert() still answers, where an answer from its scripts (engine.io's
    // pong, Phoenix's heartbeat) would stop. So a socket that hears nothing
    // from the page's end for the deadline lost it on the way: close it, as
    // Socket.IO does a missed pong and Phoenix 60s without data. The page's
    // hot client then leaves the bundler (`page_gone` below) instead of
    // staying listed until TCP gives up, minutes later.
    let deadline = ping.map(silent_deadline);
    let mut heard = tokio::time::Instant::now();
    // The first ping one interval in: the page's deadline runs from its
    // connect, so it hears in time, and an answer from it starts this
    // end's clock afresh.
    let mut ping = oj_server::ping_ticks(ping);
    // A change went out while the page loaded, before this socket could
    // take it. Its own frame, so the client can tell a document that keeps
    // coming back behind (served from a cache) from a new change.
    // A page told to reload (here, or by a frame below): the viewer bridge
    // waits for it to be back before it runs anything in the pages.
    let viewer = events.as_mut().and_then(|e| e.viewer.take());
    let reloading = || {
        if let Some(viewer) = &viewer {
            viewer.reloading();
        }
    };
    // Not marked: a document served from a cache with the stamp it already
    // reloaded for stays (live-reload.js reloads once per stamp), and a mark
    // nothing replaces would hold the bridge for its whole window.
    if epoch.behind()
        && socket
            .send(Message::Text(BEHIND_FRAME.into()))
            .await
            .is_err()
    {
        return;
    }
    // The same for a hot change: a frame goes once, to the pages connected
    // then, so one that went out while this page loaded or while its socket
    // was down (subscribed above, so none is missed from here on) leaves it
    // behind for good unless it reloads now.
    if hot.as_ref().is_some_and(|h| h.bundler.hot.behind(h.has))
        && socket
            .send(Message::Text(HOT_BEHIND_FRAME.into()))
            .await
            .is_err()
    {
        return;
    }
    if let Some(frame) = replay {
        if socket.send(Message::Text(frame.into())).await.is_err() {
            return;
        }
    }
    let mut page: Option<String> = None;
    loop {
        let frame = async {
            match hot.as_mut() {
                Some(h) => h.frames.recv().await,
                None => std::future::pending().await,
            }
        };
        let custom = async {
            match events.as_mut() {
                Some(e) => e.frames.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = oj_server::ping_due(&mut ping) => {
                if deadline.is_some_and(|d| heard.elapsed() > d) {
                    // The page's end is gone: say why, but never wait on a dead
                    // connection to take it (engine.io tears its transport
                    // down the same way).
                    oj_server::log_info!("start", "a page stopped answering pings; closed its socket");
                    let close = Message::Close(Some(axum::extract::ws::CloseFrame {
                        code: axum::extract::ws::close_code::NORMAL,
                        reason: PING_TIMEOUT_REASON.into(),
                    }));
                    let _ = tokio::time::timeout(Duration::from_secs(1), socket.send(close)).await;
                    break;
                }
                if !send_within(&mut socket, Message::Ping(Default::default()), deadline).await {
                    break;
                }
                if !send_within(&mut socket, Message::Text(PING_FRAME.into()), deadline).await {
                    break;
                }
            },
            custom = custom => match custom {
                Ok(text) if page_custom_frame(&text) => {
                    if !send_within(&mut socket, Message::Text(text.into()), deadline).await {
                        break;
                    }
                }
                // Events, not state: a lagged page skips them, as oj_server's
                // HMR socket does.
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => events = None,
            },
            error = errors.recv() => match error {
                Ok(frame) => {
                    if !send_within(&mut socket, Message::Text(frame.into()), deadline).await {
                        break;
                    }
                }
                // A lagged receiver missed older failures; the newest one
                // still arrives (or the reload that clears them).
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
            behind = epoch.fell_behind() => match behind {
                None => break,
                // A count, not a queue: however many changes went out, the
                // page reloads once onto the newest.
                Some(()) => {
                    reloading();
                    if !send_within(&mut socket, Message::Text("reload".into()), deadline).await {
                        break;
                    }
                }
            },
            frame = frame => {
                let text = match frame {
                    Ok(f) if f.client.is_none() || f.client == page => f.text.clone(),
                    Ok(_) => continue,
                    // A missed patch leaves the page behind: reload it.
                    Err(broadcast::error::RecvError::Lagged(_)) => "reload".into(),
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if text == "reload" {
                    reloading();
                }
                if !send_within(&mut socket, Message::Text(text), deadline).await {
                    break;
                }
            },
            incoming = socket.recv() => {
                // Any frame from the page's end shows it alive, the
                // browser's pong to our protocol ping included.
                if matches!(incoming, Some(Ok(_))) {
                    heard = tokio::time::Instant::now();
                }
                match incoming {
                    None | Some(Err(_)) => break,
                    // The page closed it: answer, but never wait long on it.
                    Some(Ok(Message::Close(_))) => {
                        let _ = tokio::time::timeout(Duration::from_secs(1), socket.close()).await;
                        break;
                    }
                    Some(Ok(Message::Text(text))) => {
                        let message = crate::start_hot::page_message(&text);
                        if let (Some(PageMessage::Custom { event, data }), Some(e)) = (&message, &events) {
                            if let Some(client) = &e.client {
                                let value = serde_json::from_str(data).unwrap_or(serde_json::Value::Null);
                                client.custom(event, &value, viewer.as_ref());
                                // A page's answer to the bridge is nobody else's.
                                if event == oj_server::EXECUTE_RESULT_EVENT {
                                    continue;
                                }
                            }
                            (e.to_plugins)(event, data);
                            continue;
                        }
                        let Some(h) = hot.as_ref() else { continue };
                        match message {
                            // Said again on the same socket, the same page: no change.
                            Some(PageMessage::Client(id)) if page.as_deref() == Some(id.as_str()) => {}
                            Some(PageMessage::Client(id)) => {
                                if let Some(old) = page.replace(id.clone()) {
                                    h.bundler.page_gone(&old);
                                }
                                // A patch made for it before its socket
                                // opened (the bundler knew the page from an
                                // `import()` it made first) reached no
                                // socket: the page reloads onto it.
                                if h.bundler.page_connected(
                                    &id,
                                    h.another_run,
                                    (h.owed)() || h.bundler.hot.behind(h.has),
                                )
                                    && socket
                                        .send(Message::Text(HOT_BEHIND_FRAME.into()))
                                        .await
                                        .is_err()
                                {
                                    break;
                                }
                            }
                            Some(PageMessage::Delivered(file)) => h.bundler.patch_delivered(&file),
                            Some(PageMessage::ReloadNeeded) => (h.reload_needed)(),
                            Some(PageMessage::Invalidate(modules)) => {
                                if !h.bundler.resend(&modules) {
                                    (h.reload_needed)();
                                }
                            }
                            Some(PageMessage::Custom { .. }) | None => {}
                        }
                    }
                    Some(Ok(_)) => {}
                }
            },
        }
    }
    if let (Some(h), Some(id)) = (hot.as_ref(), page) {
        h.bundler.page_gone(&id);
    }
}

fn path_and_query(req: &Request) -> String {
    req.uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/")
        .to_string()
}

/// `public`: the `publicDir` file the url names, when there is one. It is
/// served instead of the document unless a plugin's configureServer
/// middleware answers the url or rewrites it (Vite runs those before its
/// public one); a middleware a plugin registers from its post hook (the
/// Cloudflare plugin's catch-all into the worker) comes after Vite's public
/// one, so the host's stand-in for it ends the walk when oj says it holds
/// the file. It does not wait for the client output.
async fn forward_document(
    state: &Arc<StartState>,
    raw: String,
    headers: &header::HeaderMap,
    mut public: Option<PublicHit>,
) -> Response {
    let hot_has = hot_has_now(state);
    // The plugin host asked, for a request that began inside it, at the
    // place of Vite's public and transform middlewares: the public file is
    // what Vite would serve there, and anything else goes back to the
    // host's stack, past that place, with oj's unclaimed mark.
    if oj_server::from_plugin_host(headers) {
        if let Some(hit) = public {
            return public_response(state, &hit, &Method::GET, headers).await;
        }
        let mut missing =
            (StatusCode::NOT_FOUND, format!("oj: no such file: {raw}")).into_response();
        missing
            .headers_mut()
            .insert("x-oj-unclaimed", header::HeaderValue::from_static("1"));
        return missing;
    }
    // A document loads the client output: never one from before a hot update.
    if public.is_none() {
        state.client_output_fresh().await;
    }
    // Editor plugins (dev-server bridge) register configureServer routes
    // with no path prefix, so a GET like /_sandbox/preview/viewers can only
    // be told from an app route by asking the middleware first; it returns
    // x-oj-fallthrough when it does not own the path, and then we SSR.
    // The changes the document has, stamped before it renders: one that goes
    // out while it loads reaches its socket on connect.
    let mut raw = raw;
    if let Some(port) = state.plugin_serve.mw_port() {
        let stamp = document_stamp(state, hot_has);
        // The host's stand-in for Vite's public middleware ends the walk
        // on the mark, so a post-hook middleware never sees a public file's
        // url (a middleware above it may still rewrite the url away).
        match oj_server::forward_get_to_plugin_mw_marked(port, &raw, headers, public.is_some())
            .await
        {
            oj_server::Forwarded::Answered(resp) => {
                if public.is_some() {
                    state.client_output_fresh().await;
                }
                // A worker-served document needs the live-reload client like the
                // runner-served ones, or edits never reload the page.
                // The worker environment rendered it: the page's own HMR.
                return inject_reload_client(
                    resp,
                    &state.base,
                    &stamp,
                    state.csp_nonce.as_deref(),
                    true,
                );
            }
            // A middleware rewrote `req.url` and passed the request on: the
            // document it named is the one to render, as Vite's own
            // middlewares after it would serve that url.
            oj_server::Forwarded::FellThrough {
                rewritten: Some(target),
            } => {
                raw = target
                    .path_and_query()
                    .map(|p| p.as_str().to_string())
                    .unwrap_or_else(|| target.path().to_string());
                // The url the middleware left is the one to serve: no longer
                // the public file's.
                if public.take().is_some() {
                    state.client_output_fresh().await;
                }
            }
            oj_server::Forwarded::FellThrough { rewritten: None } => {}
        }
    }
    if let Some(hit) = public {
        return public_response(state, &hit, &Method::GET, headers).await;
    }
    ensure_bundle_current(state).await;
    // The run waited for may have ended as a hot update.
    state.client_output_fresh().await;
    ensure_runner_fresh(state).await;
    forward(
        state,
        &document_stamp(state, hot_has),
        "GET".into(),
        document_url(&raw),
        headers,
        None,
    )
    .await
}

/// The cap on a buffered request body (`OJ_START_MAX_BODY`, bytes). Bodies
/// reaching the engine are buffered whole because the call transport is
/// JSON-over-V8 (base64 in a string; op-streaming is the known follow-up), so
/// an unbounded body would balloon ~2.3x through base64 + JSON before the
/// handler sees it. The default is deliberately generous — the cap prevents
/// accidental OOM, it does not ration uploads.
fn start_max_body_bytes() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        oj_env::get()
            .knobs
            .start_max_body
            .unwrap_or(128 * 1024 * 1024)
    })
}

/// Reads a request body whole, bounded by `cap` ([`start_max_body_bytes`] at
/// the call sites). A body past the cap is a 413 naming the knob; a read
/// failure (a client aborting mid-upload) is a 400 — never an empty body
/// reaching the handler as if the client had sent one.
#[allow(clippy::result_large_err, reason = "the Err is the handler's response")]
async fn read_body_capped(body: axum::body::Body, cap: usize) -> Result<Option<Vec<u8>>, Response> {
    use tokio_stream::StreamExt;
    let mut stream = body.into_data_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(frame) = stream.next().await {
        match frame {
            Ok(bytes) => {
                if buf.len().saturating_add(bytes.len()) > cap {
                    return Err((
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!(
                            "oj start: request body exceeds the {cap}-byte buffer cap; raise OJ_START_MAX_BODY to accept larger bodies"
                        ),
                    )
                        .into_response());
                }
                buf.extend_from_slice(&bytes);
            }
            Err(e) => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("oj start: request body read failed: {e}"),
                )
                    .into_response())
            }
        }
    }
    Ok(if buf.is_empty() { None } else { Some(buf) })
}

async fn forward_with_body(state: &Arc<StartState>, req: Request) -> Response {
    // The plugin host asked, for a request that began inside it, at the
    // place of Vite's public and transform middlewares: nothing of oj's own
    // answers there, so the host's stack goes on, past that place, with
    // oj's unclaimed mark, and is not entered a second time.
    if oj_server::from_plugin_host(req.headers()) {
        let mut missing = (StatusCode::NOT_FOUND, "oj: not found").into_response();
        missing
            .headers_mut()
            .insert("x-oj-unclaimed", header::HeaderValue::from_static("1"));
        return missing;
    }
    // The middleware may pipe an unclaimed request on to the runner
    // (x-oj-forward-to), so start refreshing it — without blocking this
    // request, which the worker middleware typically serves itself.
    if state.lazy_runner() && state.runner_dirty.load(std::sync::atomic::Ordering::SeqCst) {
        let st = Arc::clone(state);
        tokio::spawn(async move { ensure_runner_fresh(&st).await });
    }
    let method = req.method().to_string();
    let url = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/")
        .to_string();
    let mut headers = req.headers().clone();
    let stamp = document_stamp(state, hot_has_now(state));
    // A configureServer middleware may claim the request first; since a
    // streamed body cannot be replayed, the plugin host pipes an unclaimed
    // request on to the engine's loopback shim (x-oj-forward-to) instead of
    // falling through. Without a middleware the request body is read whole
    // and handed to the engine (the call takes it as one argument); the
    // response body streams back on either path.
    let Some(port) = state.plugin_serve.mw_port() else {
        let body = match read_body_capped(req.into_body(), start_max_body_bytes()).await {
            Ok(body) => body,
            Err(resp) => return resp,
        };
        return forward(state, &stamp, method, url, &headers, body).await;
    };
    if let Ok(v) = header::HeaderValue::from_str(&state.loopback_port.to_string()) {
        headers.insert("x-oj-forward-to", v);
    }
    match oj_server::proxy_to_loopback_streaming(
        port,
        &method,
        &url,
        &headers,
        Some(req.into_body()),
    )
    .await
    {
        Ok(resp) if resp.headers().contains_key("x-oj-fallthrough") => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "oj start: request fell through the plugin middleware without reaching the app",
        )
            .into_response(),
        // Answered by the middleware: a worker environment's document when
        // one serves them (page HMR), else the runner's through the shim.
        Ok(resp) => inject_reload_client(
            resp,
            &state.base,
            &stamp,
            state.csp_nonce.as_deref(),
            state.lazy_runner(),
        ),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("oj start: {e}")).into_response(),
    }
}

/// Tells the open pages that `name`, which one of them just asked for, is
/// not a chunk the dev server can serve any more: the one that asked reloads
/// (see [`crate::start_chunks::chunk_gone_frame`]). Said of any name the
/// served bundles do not hold, not only of ones they once held: a page left
/// open across a restart of the dev server names chunks this run never had,
/// and its socket is not reloaded on connect (a stamp from another run
/// counts as current, see start_reloads), so this is what brings it back. A
/// page that asks for a name nothing ever had reloads for it once per
/// document it is served (its stamp and the hot changes it has), and stays
/// when the reload brings the same document back.
/// A source map is asked for by the browser's tools, not by a page.
fn chunk_gone(pages: &broadcast::Sender<String>, name: &str) {
    if !name.ends_with(".map") {
        let _ = pages.send(crate::start_chunks::chunk_gone_frame(name));
    }
}

/// A served chunk's bytes. One pinned from the store is checked against the
/// size the store recorded. One pinned from the build dir (a bundle that was
/// not cached) has no hash, and its size is the file's when it was pinned:
/// the next bundle swaps a new entry in under the same fixed name before it
/// is installed as current, so another size there is that bundle's entry,
/// whole (it is renamed into place), and not a damaged file to refuse.
fn read_chunk(
    path: &Path,
    expected: &oj_cache::integrity::ExpectedFile,
) -> Result<Vec<u8>, oj_cache::integrity::VerifyError> {
    if expected.hash.is_empty() {
        return std::fs::read(path).map_err(oj_cache::integrity::VerifyError::Io);
    }
    oj_cache::integrity::verified_read(path, expected, oj_cache::integrity::VerifyMode::Standard)
}

async fn serve_client_chunk(
    state: &StartState,
    req: &axum::http::HeaderMap,
    name: &str,
    page: bool,
) -> Response {
    let name = percent_decode(name);
    let served = state
        .bundle
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .chunk(&name);
    let Some(served) = served else {
        // A page request is no stale chunk of an open page: the app answers it.
        if !page {
            chunk_gone(&state.error_tx, &name);
        }
        return (
            StatusCode::NOT_FOUND,
            format!("oj start: {name} is not in the client bundle manifest"),
        )
            .into_response();
    };
    let pages = state.error_tx.clone();
    let hash = served.chunk.hash;
    let expected = oj_cache::integrity::ExpectedFile {
        size: served.chunk.size,
        hash: hash.clone().unwrap_or_default(),
    };
    let path = served.chunk.path;
    let mime = asset_mime(name.rsplit('.').next().unwrap_or(""));
    let what = name;
    let retained = !served.current;
    let read = move || async move {
        match tokio::task::spawn_blocking(move || read_chunk(&path, &expected)).await {
            Ok(Ok(bytes)) => Ok(axum::body::Bytes::from(bytes)),
            // An earlier bundle's chunk file the store has swept (or a build
            // dir the next bundle rewrote): the page is too old to serve,
            // and that is a 404, not a server fault.
            Ok(Err(oj_cache::integrity::VerifyError::Io(e)))
                if retained && e.kind() == std::io::ErrorKind::NotFound =>
            {
                chunk_gone(&pages, &what);
                Err((
                    StatusCode::NOT_FOUND,
                    format!("oj start: {what} is from an earlier bundle and no longer on disk; reload the page"),
                )
                    .into_response())
            }
            Ok(Err(e)) => {
                oj_server::log_error!(
                    "start",
                    "chunk {what} failed verification ({e}); refusing to serve"
                );
                Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("oj start: chunk {what}: {e}"),
                )
                    .into_response())
            }
            Err(_) => Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "oj start: chunk read task failed".to_string(),
            )
                .into_response()),
        }
    };
    // Every chunk but the entry is named by rolldown's `[name]-[hash]`, and
    // a name's content never changes. What changes is whether the dev
    // server still answers for the name: a page that took a change as a hot
    // update was not reloaded for it, so it can ask for a chunk long after
    // the bundle that named it, and one the server no longer has is how
    // such a page learns it is too old (`chunk_gone`). A browser that cached
    // the chunk for good never asks, and runs the old code out of its
    // cache. So with hot updates on the browser asks each time and the ETag
    // makes that a 304, as Vite's dev server sends every module
    // (server/send.ts `send`: `Cache-Control: no-cache` with an `Etag`, 304
    // on `If-None-Match`; server/middlewares/transform.ts keeps
    // `max-age=31536000,immutable` for versioned dependency urls alone).
    // This only reaches a chunk the document has yet to import: one in its
    // module map is never asked for again.
    //
    // Without hot updates a change reloads the pages onto the new names
    // (once the editor's gate lets the reload through), and a page still on
    // an old entry with an old chunk in the cache is consistent with
    // itself, so a name is fetched once. Left open in that mode: a page
    // kept across a restart of the dev server, which nothing reloads, runs
    // a cached chunk of the run before.
    //
    // `hot_bundle` is the gate's and the client's word alone: an app with
    // `server.hmr: false` reloads for every change too (its bundle is not
    // built hot, see `DevBundler::run`) and still revalidates here, which
    // costs it a 304 per chunk and no more.
    let immutable = !served.entry && !state.bundler.hot_bundle();
    match &hash {
        Some(hash) => {
            let chunk = Chunk {
                mime,
                hash,
                immutable,
            };
            respond(req, chunk, Some(&state.gzip), read).await
        }
        // A bundle the store could not persist carries no hash: read first,
        // hash the bytes, and keep no gzip body for it.
        None => {
            let bytes = match read().await {
                Ok(b) => b,
                Err(resp) => return resp,
            };
            let hash = blake3::hash(&bytes).to_hex().to_string();
            let chunk = Chunk {
                mime,
                hash: &hash,
                immutable,
            };
            respond(req, chunk, None, || async { Ok(bytes) }).await
        }
    }
}

/// The live-reload client with Vite's `__HMR_ENABLE_OVERLAY__` filled in.
fn render_live_reload(
    js: &str,
    overlay: bool,
    url_base: &str,
    stamp: Option<String>,
    hot_has: Option<u64>,
    ping: Option<Duration>,
) -> String {
    js.replace(
        "__HMR_ENABLE_OVERLAY__",
        if overlay { "true" } else { "false" },
    )
    .replace(
        "__OJ_DEV_BASE__",
        &serde_json::Value::String(url_base.to_string()).to_string(),
    )
    .replace(
        "__OJ_PAGE_STAMP__",
        &stamp.map_or_else(
            || "null".to_string(),
            |s| serde_json::Value::String(s).to_string(),
        ),
    )
    .replace(
        "__OJ_HOT_CHANGE__",
        &hot_has.map_or_else(|| "null".to_string(), |h| h.to_string()),
    )
    // The keepalive interval the client's watchdog counts on; 0 turns it off.
    .replace(
        "__OJ_PING_MS__",
        &ping.map_or(0, |p| p.as_millis()).to_string(),
    )
}

/// `GET /@oj-start/hmr/lazy?id=<proxy id>&clientId=<runtime id>`: the module
/// behind an open page's `import()`, as it is now. Under Vite's dev server
/// the page's `import()` is a request for the module itself, which the
/// transform middleware answers `no-cache` with the module's current code
/// (and import analysis has given the importer the module's url with the
/// `?t=` of its last hot update); here the page's bundle holds a call into
/// its module registry, which asks for the module, and the static imports
/// the page lacks, by id.
async fn lazy_chunk(state: &StartState, query: Option<&str>) -> Response {
    use crate::start_bundle::dev::LazyAnswer;
    let param = |name: &str| {
        query.unwrap_or("").split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (k == name).then(|| percent_decode(v))
        })
    };
    let (Some(id), Some(client)) = (param("id"), param("clientId")) else {
        return (StatusCode::BAD_REQUEST, "oj start: lazy: id and clientId").into_response();
    };
    let module = |code: String| {
        (
            [
                (header::CONTENT_TYPE, "text/javascript"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            code,
        )
            .into_response()
    };
    // A tab left open across a restart of the dev server runs a bundle this
    // run never made: no module of this one fits it. It is told to reload
    // as its socket reconnects; an `import()` it makes before that reloads
    // it too, through the same guard (once per stamp: a document that comes
    // back from a cache under the same stamp is not reloaded again), and
    // stays pending while it does. Past the guard the import rejects.
    //
    // The request says which run rendered its page (the document's stamp,
    // as its socket does): the socket of such a tab may not have come back
    // yet, or may never open.
    if state.reloads.another_run(query) || state.bundler.page_from_another_run(&client) {
        return module(
            "if (globalThis.__ojStartHmr?.reloadBehind?.()) await new Promise(() => {});\n\
             throw new Error(\"[oj] this page was served by another run of the dev server: reload it\");\n\
             export {};\n"
                .to_string(),
        );
    }
    // The engine forgets a page with no socket open some time after its
    // last request ends, however it ends.
    let _forget = ForgetUnconnected {
        bundler: Arc::clone(&state.bundler),
        client: client.clone(),
    };
    let end = tokio::time::Instant::now() + LAZY_WAIT_CAP;
    // When a flush was seen with its patches still to be sent.
    let mut flushed_at: Option<tokio::time::Instant> = None;
    let answer = loop {
        // Subscribed before the gate is read: a flush between the two is
        // not missed.
        let mut flushes = state.gate.as_ref().map(|gate| gate.subscribe_flush());
        // In a task of its own: a page that goes away mid-request must not
        // cancel a compile half-way (the engine's scan is not written to be
        // cancelled). Its waits (for a bundle run, for the engine) end with
        // the cap all the same; the task ends on its own.
        let compile = {
            let (bundler, id, client) = (Arc::clone(&state.bundler), id.clone(), client.clone());
            // Behind a reload, or behind a hot change (one the gate holds,
            // or one its socket missed): either way the bundler's newest
            // output is not what the page runs.
            let owed = state.reloads.owed(query)
                || state
                    .bundler
                    .hot
                    .behind(crate::start_hot::hot_change_in(query));
            // Named by the request, or not yet known to the page (its
            // live-reload client, the document's last tag, has not run).
            let named = param("g").is_some() || param("h").is_some();
            tokio::spawn(async move { bundler.lazy_chunk(&id, &client, owed, named).await })
        };
        let answer = match tokio::time::timeout_at(end, compile).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) | Err(_) => {
                LazyAnswer::Unavailable(crate::start_bundle::errors::BundleError::from_message(
                    "the dev server did not compile the module in time",
                ))
            }
        };
        let now = tokio::time::Instant::now();
        match &answer {
            // While the editor's gate holds changes, a chunk that carries a
            // module among them would run code the gate has not released,
            // next to the modules whose patches it holds. Its answer waits
            // for the flush (the editor's, or the hold cap's) and for the
            // patches the flush releases to go out, and is compiled again:
            // the rule is asked again of what it carries then (another
            // change may be held by now).
            LazyAnswer::Compiled(code) if now < end => {
                let Some(gate) = &state.gate else {
                    break answer;
                };
                if !gate.reload_is_held() && !state.bundler.hot.has_parked() {
                    break answer;
                }
                if gate.reload_is_held() {
                    let held = held_modules(code, state.bundler.root(), &gate.pending_paths());
                    let Some(held) = held else {
                        // Factories with no list of what they are: waited
                        // for, as carrying a held module.
                        flushed_at = None;
                        if let Some(flushes) = &mut flushes {
                            let _ = tokio::time::timeout_at(end, flushes.recv()).await;
                        }
                        continue;
                    };
                    if held.is_empty() {
                        break answer;
                    }
                    // The chunk carries modules of the held change. A page
                    // that already runs every one of them may take it: a
                    // module that ran is not run again, and the chunk's
                    // registrations of the held modules are skipped, so
                    // the chunk runs none of the held change's own code.
                    // (What it does run was compiled against the change:
                    // a held edit that turns a module from an ES module
                    // into a CommonJS one, or back, changes how its
                    // importers are compiled, and such an importer is
                    // taken against the page's instance of the old shape
                    // until the flush. That case is not detected.) Only
                    // the page knows what it has run (a patch can carry a
                    // module it never ran), so it is asked: it takes the
                    // kept chunk, or asks for the module again with
                    // `held=1` to wait for the flush.
                    if param("held").as_deref() != Some("1") {
                        let kept = format!(
                            "await __rolldown_runtime__.ojPatched({});\n__rolldown_runtime__.ojSkipHeld({});\n{code}\n;__rolldown_runtime__.ojSkipHeld(null);\n",
                            state.bundler.hot.sent_seq(&client),
                            serde_json::json!(held),
                        );
                        let take = format!(
                            "{}?clientId={client}",
                            state.bundler.hot.keep(&client, kept)
                        );
                        return module(format!(
                            "await __rolldown_runtime__.ojLazyWhileHeld({}, {}, {});\nexport {{}};\n",
                            serde_json::json!(held),
                            serde_json::Value::String(take),
                            serde_json::Value::String(id.clone()),
                        ));
                    }
                    flushed_at = None;
                    if let Some(flushes) = &mut flushes {
                        let _ = tokio::time::timeout_at(end, flushes.recv()).await;
                    }
                } else {
                    // Flushed, its patches not sent yet (a flush that lands
                    // while a rebundle runs releases at the run's end): a
                    // moment, and bounded, so that frames no run comes to
                    // release cannot keep an import waiting.
                    let since = *flushed_at.get_or_insert(now);
                    if now.duration_since(since) > PARKED_AFTER_FLUSH {
                        break answer;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
            // The engine compiled nothing: some module does not compile (an
            // edit mid-way), and the engine then fails every compile with
            // that module's error; the overlay shows it to every page from
            // the rebundle that failed. An import of the module the error
            // is about rejects with it at once, as the request for a module
            // that does not transform does under Vite. One of another
            // module waits for a bundle that builds: the engine cannot
            // compile it meanwhile, and failing it for an error that is not
            // its own would be worse than the wait.
            LazyAnswer::Unavailable(e) if now < end => {
                // The bundle's recorded failure first: after a failed full
                // build the engine's own error names the module asked for
                // whatever is broken ("cannot compile …: the last full build
                // failed").
                if let Some(own) = build_error_of(state, &id) {
                    break LazyAnswer::Failed(own);
                }
                if !e.message.contains("the last full build failed")
                    && names_module(&e.payload(), &id)
                {
                    break answer;
                }
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
            _ => break answer,
        }
    };
    match answer {
        // Compiled against every patch sent to the page so far: the page
        // applies them before it runs the module (a frame can be slower than
        // this answer).
        LazyAnswer::Compiled(code) => module(format!(
            "await __rolldown_runtime__.ojPatched({});\n{code}",
            state.bundler.hot.sent_seq(&client)
        )),
        LazyAnswer::Restored(code) => module(code),
        LazyAnswer::Unknown => (StatusCode::NOT_FOUND, "oj start: no such module").into_response(),
        // A module that throws, with the error as the bundler gave it, after
        // showing it in the overlay of the page that asked (Vite's client
        // shows the error of a failed transform).
        // A module, like the other answers: the `export` makes it a syntax
        // error as a classic script, so a page of another origin cannot run
        // it with a `<script>` and read the error (see `start_hot`).
        LazyAnswer::Unavailable(e) | LazyAnswer::Failed(e) => module(format!(
            "globalThis.__ojStartHmr?.showBuildError?.({});\nthrow new Error({});\nexport {{}};\n",
            e.payload(),
            serde_json::Value::String(e.message.clone())
        )),
    }
}

/// How long frames may stay parked after a flush before an `import()` stops
/// waiting for them to go out.
const PARKED_AFTER_FLUSH: std::time::Duration = std::time::Duration::from_secs(5);

/// Tells the bundler, ten seconds after a request for a module ends, to
/// forget the page that made it unless its socket is open by then (it
/// would otherwise render a patch at every edit for a page that left, or
/// whose proxy passes no socket).
struct ForgetUnconnected {
    bundler: Arc<ClientBundler>,
    client: String,
}

impl Drop for ForgetUnconnected {
    fn drop(&mut self) {
        let (bundler, client) = (Arc::clone(&self.bundler), std::mem::take(&mut self.client));
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            bundler.forget_unconnected(&client);
        });
    }
}

/// The client bundle's failure, when it is about the module `proxy` stands
/// for (the error names its file): what an `import()` of that module
/// rejects with while the bundle does not build.
fn build_error_of(
    state: &StartState,
    proxy: &str,
) -> Option<crate::start_bundle::errors::BundleError> {
    let frame = state
        .build_error
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()?;
    let err = serde_json::from_str::<serde_json::Value>(&frame).ok()?;
    names_module(&err["err"], proxy).then(|| {
        let mut own = crate::start_bundle::errors::BundleError::from_message(
            err["err"]["message"].as_str().unwrap_or_default(),
        );
        own.id = err["err"]["id"].as_str().map(str::to_string);
        own.frame = err["err"]["frame"].as_str().unwrap_or_default().to_string();
        own
    })
}

/// Whether the error payload `err` (Vite's shape) is about the file of the
/// module `proxy` stands for.
fn names_module(err: &serde_json::Value, proxy: &str) -> bool {
    let Some(target) = rolldown_common::lazy_proxy_target(proxy) else {
        return false;
    };
    let file = target.split('?').next().unwrap_or(target);
    let about = |v: &serde_json::Value| {
        v.as_str()
            .is_some_and(|s| s.split('?').next().unwrap_or(s) == file)
    };
    // By its id or location where the bundler gave one; a plugin's failed
    // transform names the file in its message alone.
    !file.is_empty()
        && (about(&err["id"])
            || about(&err["loc"]["file"])
            || err["message"].as_str().is_some_and(|m| {
                // The path where it ends: `note.ts` is not named by an error
                // about `note.tsx`.
                m.match_indices(file).any(|(at, _)| {
                    !m[at + file.len()..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
                })
            }))
}

/// The files among what the bundler's engine reports as changed, which is
/// also `*` (everything, before a full rebuild) and module ids that are no
/// file (a lazy boundary's proxy, a virtual module): the ones the dev
/// server's watcher would rebuild for.
fn changed_files(reported: &[String], tree: &Path) -> Vec<PathBuf> {
    reported
        .iter()
        .filter(|id| !id.contains(['?', '\0', '*']))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && watch_relevant(p, tree))
        .collect()
}

/// How long a page's `import()` waits at most, for the editor's gate (past
/// the gate's own hold cap, which flushes) or for a bundle that builds.
const LAZY_WAIT_CAP: std::time::Duration = std::time::Duration::from_secs(300);

/// The modules a lazy chunk carries whose files are among `pending` (the
/// changes the editor's gate holds), by the ids the page's registry knows
/// them by; `None` for a chunk with factories and no list of what they are
/// (taken as carrying a held module, not as carrying none). The chunk
/// opens with rolldown's `registerGraph({ids:[…],localCount:N,…})`: its
/// first `localCount` ids are the modules it carries, each a path from the
/// app root with the module's query. (The engine's own list of what a
/// chunk carries is emptied before the chunk is returned.)
fn held_modules(code: &str, root: &Path, pending: &[PathBuf]) -> Option<Vec<String>> {
    let Some(at) = code.find("registerGraph({ids:") else {
        return (!code.contains("registerFactory(")).then(Vec::new);
    };
    let rest = &code[at + "registerGraph({ids:".len()..];
    let mut ids = serde_json::Deserializer::from_str(rest).into_iter::<Vec<String>>();
    let Some(Ok(list)) = ids.next() else {
        return None;
    };
    let after = &rest[ids.byte_offset()..];
    let local = after
        .strip_prefix(",localCount:")
        .map(|s| {
            s.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(list.len());
    Some(
        list.into_iter()
            .take(local)
            .filter(|id| {
                let file = root.join(id.split('?').next().unwrap_or(id));
                pending.iter().any(|p| {
                    *p == file
                        || std::fs::canonicalize(p)
                            .ok()
                            .zip(std::fs::canonicalize(&file).ok())
                            .is_some_and(|(a, b)| a == b)
                })
            })
            .collect(),
    )
}

/// `GET /@oj/tanstack/routes.json`: the generated route tree's routes, read
/// when asked (the generator rewrites the file as routes come and go).
async fn routes_json(state: &StartState, method: &Method) -> Response {
    if *method != Method::GET && *method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
            "oj start: the route list answers GET",
        )
            .into_response();
    }
    let (tree, root) = (
        state.routes.tree.clone(),
        state.bundler.root().to_path_buf(),
    );
    let body = tokio::task::spawn_blocking(move || crate::start_routes::body(&tree, &root))
        .await
        .unwrap_or_else(|_| r#"{"routes":[]}"#.to_string());
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

async fn serve_js(path: &Path, what: &str) -> Response {
    match tokio::fs::read(path).await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "text/javascript"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("oj start: {what}: {e}"),
        )
            .into_response(),
    }
}

/// A stylesheet the dev client loads, when it is not served as written: a
/// CSS module or a preprocessor file is the sheet SSR compiles (preprocessed,
/// scoped under the names SSR renders and the bundle's class map carries),
/// and a Tailwind sheet is compiled after that, as the app's postcss plugins
/// run after Vite's preprocessors and postcss-modules.
/// The client environment's plugins see it as the sheet's own id, as under
/// TanStack Start's dev styles on Vite, which take a sheet's CSS from the
/// client's transform of it: "pre" transforms on the source, "normal" ones
/// on the sheet (the "post" ones see the module the client bundle imports).
async fn css_body(state: &StartState, file: &Path) -> Option<Result<String, String>> {
    // The client bundle ran this sheet through the plugins already.
    if let Some(css) = state.bundler.linked_sheet(file) {
        return Some(Ok(css));
    }
    let host = state.bundler.plugin_host().await;
    let id = file.display().to_string();
    let slots = host
        .as_deref()
        .map(|host| oj_server::StyleSlots { host, id: &id });
    let pipeline = oj_css::is_css_module(&file.to_string_lossy())
        || file.extension().and_then(|e| e.to_str()) != Some("css");
    let src = if pipeline {
        match state.ssr.style_sheet(file, slots).await {
            Ok(m) => m.css,
            Err(e) => return Some(Err(e)),
        }
    } else {
        let served = slots.is_some_and(|s| s.host.hook_wants_load(s.id));
        match oj_server::read_style_source(slots, file).await {
            // The plugin still loads what the bundle ran through the plugins.
            Ok(src) if !file.is_file() => match state.bundler.linked_served_sheet(file, &src) {
                Some(css) => return Some(Ok(css)),
                None => match oj_server::style_slot(slots, src, "pre").await {
                    Ok(src) => src,
                    Err(e) => return Some(Err(e)),
                },
            },
            Ok(src) => match oj_server::style_slot(slots, src, "pre").await {
                Ok(src) => src,
                Err(e) => return Some(Err(e)),
            },
            // A plugin's load failing is its error to show, as Vite's 500.
            Err(e) if served => return Some(Err(e)),
            Err(_) => return None,
        }
    };
    let compiled = match state.css_host.as_ref().filter(|_| needs_css_compile(&src)) {
        Some(host) => compile_css(state, host, &src, file).await,
        None => None,
    };
    if compiled.is_none() && !pipeline && slots.is_none() {
        return None;
    }
    let css = compiled.unwrap_or(src);
    Some(oj_server::style_slot(slots, css, "normal").await)
}

/// The id a `/@oj-start/id/` request names, when it is a sheet a plugin
/// serves with no file behind it. Files go through `/@oj-start/fs/` and its
/// workspace check, so this route never reads one.
fn served_sheet_id(rest: &str) -> Option<String> {
    let id = crate::start_bundle::assets::id_of_dev_url(&percent_decode(rest));
    let module_id = id.starts_with('\0') || id.starts_with('/');
    (module_id && crate::start_bundle::host::is_served_stylesheet(&id)).then_some(id)
}

fn css_response(body: Result<String, String>) -> Response {
    match body {
        Ok(css) => (
            [
                (header::CONTENT_TYPE, "text/css; charset=utf-8"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            css,
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("oj start: css: {e}"),
        )
            .into_response(),
    }
}

async fn serve_fs_asset(state: &StartState, abs: &str) -> Response {
    let decoded = percent_decode(abs);
    let path = PathBuf::from(&decoded);
    let canon = match tokio::fs::canonicalize(&path).await {
        Ok(c) => c,
        Err(e) => return (StatusCode::NOT_FOUND, format!("oj start: asset: {e}")).into_response(),
    };
    if !canon.starts_with(&state.workspace_root) {
        return (StatusCode::FORBIDDEN, "oj start: asset outside workspace").into_response();
    }
    if canon
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(oj_server::is_style_ext)
    {
        if let Some(body) = css_body(state, &canon).await {
            return css_response(body);
        }
    }
    match tokio::fs::read(&canon).await {
        Ok(bytes) => {
            let ext = canon.extension().and_then(|e| e.to_str()).unwrap_or("");
            (
                [
                    (header::CONTENT_TYPE, asset_mime(ext)),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                bytes,
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("oj start: asset: {e}"),
        )
            .into_response(),
    }
}

/// The file under `public_dir` that `path` names, or None when the request
/// is not for one. Vite's servePublicMiddleware: the exact path of a file
/// in the dir, decoded as `decodeURI` does (its `toFilePath`), with no
/// extension guessing and no `index.html` for a directory (sirv with
/// `extensions: []`), skipping oj's own `/@` urls (its `isInternalRequest`)
/// and the `?url` and `?import` requests whose module the transform
/// pipeline makes (`urlRE`, `isImportRequest`: `/logo.svg?url` is a module).
/// Only a path of plain segments names a file: nothing that could leave the
/// dir, on any platform.
fn public_file_path(
    public_dir: &Path,
    path: &str,
    query: Option<&str>,
    method: &Method,
) -> Option<PathBuf> {
    if *method != Method::GET && *method != Method::HEAD {
        return None;
    }
    if oj_server::is_dev_server_path(path) {
        return None;
    }
    // Vite's urlRE is `(\?|&)url(?:&|$)`, its importQueryRE
    // `(\?|&)import=?(?:&|$)`.
    if query.is_some_and(|q| {
        q.split('&')
            .any(|flag| flag == "url" || flag == "import" || flag == "import=")
    }) {
        return None;
    }
    // A malformed escape leaves the path as it was written (Vite catches
    // decodeURI's error), which then names a file only literally.
    let decoded = if path.contains('%') {
        decode_uri(path).unwrap_or_else(|| path.to_string())
    } else {
        path.to_string()
    };
    let rel = decoded.strip_prefix('/')?;
    if rel.is_empty()
        || rel
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    // A drive, a root or a separator the platform reads inside a segment.
    let plain = Path::new(rel)
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    if !plain || rel.contains('\\') {
        return None;
    }
    Some(public_dir.join(rel))
}

/// JavaScript's `decodeURI`: every escape decoded but those of the reserved
/// characters (`; / ? : @ & = + $ , #`), which stay as written, so `%2F` is
/// never a path separator. None for what `decodeURI` throws on: an escape
/// that is not two hex digits, or bytes that are not UTF-8.
fn decode_uri(s: &str) -> Option<String> {
    const RESERVED: &[u8] = b";/?:@&=+$,#";
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let byte = hex_val(*bytes.get(i + 1)?)? << 4 | hex_val(*bytes.get(i + 2)?)?;
        if RESERVED.contains(&byte) {
            out.extend_from_slice(&bytes[i..i + 3]);
        } else {
            out.push(byte);
        }
        i += 3;
    }
    String::from_utf8(out).ok()
}

/// A `publicDir` file a request names: where it is and its metadata.
struct PublicHit {
    file: PathBuf,
    meta: std::fs::Metadata,
}

/// The `publicDir` file the request is for, if it names one: see
/// [`public_file_path`]. `raw` is the request's path, `path` the same past
/// the dev `base`. Vite's base middleware comes before its public one, so
/// with a `base` only a url under it names a public file. Vite matches the
/// url against the names in the dir, so a name in another case is no match
/// even where the file system would open it.
async fn public_file(
    state: &StartState,
    raw: &str,
    path: &str,
    query: Option<&str>,
    method: &Method,
) -> Option<PublicHit> {
    let public = state.public_dir.as_deref()?;
    if !state.base.is_empty() && raw.len() == path.len() {
        return None;
    }
    let file = public_file_path(public, path, query, method)?;
    let meta = tokio::fs::metadata(&file).await.ok()?;
    if !meta.is_file() || !named_as_written(public, &file).await {
        return None;
    }
    Some(PublicHit { file, meta })
}

/// Whether `file` (which exists, under `public`) is spelled as its name on
/// disk is. A case-insensitive file system opens `Hub/Index.html` for
/// `hub/index.html`; Vite's set of public file names does not hold it. A
/// name that resolves elsewhere altogether (a symlink) is the file asked for.
async fn named_as_written(public: &Path, file: &Path) -> bool {
    let (Ok(real_dir), Ok(real)) = (
        tokio::fs::canonicalize(public).await,
        tokio::fs::canonicalize(file).await,
    ) else {
        return true;
    };
    let (Ok(asked), Ok(found)) = (file.strip_prefix(public), real.strip_prefix(&real_dir)) else {
        return true;
    };
    let (asked, found) = (asked.to_string_lossy(), found.to_string_lossy());
    asked == found || asked.to_lowercase() != found.to_lowercase()
}

/// A `publicDir` file's response, as Vite's public middleware serves it:
/// the bytes as they are (never compiled, never given the live-reload
/// client), with sirv's type, validators and byte ranges
/// ([`oj_server::public_file_response`]) and `server.headers`, which its
/// sirv `setHeaders` puts on every file it serves.
async fn public_response(
    state: &StartState,
    hit: &PublicHit,
    method: &Method,
    headers: &header::HeaderMap,
) -> Response {
    let response = oj_server::public_file_response(&hit.file, &hit.meta, method, headers).await;
    with_dev_headers(state, response)
}

/// `response` with `server.headers` set over its own, as Vite's `send` and
/// sirv's `setHeaders` set them.
fn with_dev_headers(state: &StartState, mut response: Response) -> Response {
    for (name, value) in state.dev_headers.iter() {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    response
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Builds the engine request for one incoming request. The browser's Host is
/// taken from the `Host` header (first value, Node's rule); on the loopback
/// shim (`from_loopback`) the plugin middleware forwards the original Host as
/// `x-oj-host`, which wins there — and is dropped from a direct request so a
/// client cannot spoof it, exactly as `loopback_request_headers` did.
fn engine_request(
    method: String,
    url: String,
    req_headers: &header::HeaderMap,
    body: Option<Vec<u8>>,
    from_loopback: bool,
) -> StartRequest {
    let first_value = |name: &str| {
        req_headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let host = from_loopback
        .then(|| first_value("x-oj-host"))
        .flatten()
        .or_else(|| first_value("host"))
        .unwrap_or_else(|| "localhost".to_string());
    let headers = req_headers
        .iter()
        .filter(|(name, _)| {
            let n = name.as_str();
            n != "host" && !oj_server::is_loopback_private(n)
        })
        .filter_map(|(name, value)| {
            Some((name.as_str().to_string(), value.to_str().ok()?.to_string()))
        })
        .collect();
    StartRequest {
        method,
        url,
        host,
        headers,
        body,
    }
}

/// The runner's reply as the HTTP response, its body streamed chunk by chunk
/// as the handler writes them (hyper flushes each one).
fn engine_response(resp: StartResponse) -> Response {
    let mut out = Response::new(axum::body::Body::from_stream(resp.body));
    *out.status_mut() =
        StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let headers = out.headers_mut();
    for (name, value) in resp.headers {
        if let (Ok(n), Ok(v)) = (
            header::HeaderName::from_bytes(name.as_bytes()),
            header::HeaderValue::from_str(&value),
        ) {
            headers.append(n, v);
        }
    }
    for cookie in resp.set_cookies {
        if let Ok(v) = header::HeaderValue::from_str(&cookie) {
            headers.append(header::SET_COOKIE, v);
        }
    }
    out
}

/// The request through the engine, the reply given the live-reload client
/// (with the document's stamp and the state's nonce, see
/// [`inject_reload_client`]).
async fn forward(
    state: &StartState,
    stamp: &str,
    method: String,
    url: String,
    req_headers: &header::HeaderMap,
    body: Option<Vec<u8>>,
) -> Response {
    match state
        .engine
        .handle(engine_request(method, url, req_headers, body, false))
        .await
    {
        Ok(resp) => inject_reload_client(
            engine_response(resp),
            &state.base,
            stamp,
            state.csp_nonce.as_deref(),
            false,
        ),
        Err(e) => {
            // The runner's 500 page shape (Vite's errorMiddleware): message +
            // stack in an HTML page the overlay can read.
            let esc = |s: &str| {
                s.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            };
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                format!(
                    "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"UTF-8\" /><title>Error</title></head>\n<body><h1>Internal Server Error</h1><pre>{}</pre></body></html>\n",
                    esc(&e)
                ),
            )
                .into_response()
        }
    }
}

/// The loopback shim standing in for the node runner's HTTP server: the
/// plugin middleware pipes unclaimed requests here (`x-oj-forward-to`), and
/// the shim calls the engine. Responses go back raw; the dev-server side
/// injects the reload client where needed.
async fn spawn_engine_loopback(engine: Arc<StartEngine>) -> anyhow::Result<u16> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let app = axum::Router::new()
        .fallback(axum::routing::any(
            |State(engine): State<Arc<StartEngine>>, req: Request| async move {
                let method = req.method().to_string();
                let url = path_and_query(&req);
                let headers = req.headers().clone();
                let body = match read_body_capped(req.into_body(), start_max_body_bytes()).await {
                    Ok(body) => body,
                    Err(resp) => return resp,
                };
                match engine
                    .handle(engine_request(method, url, &headers, body, true))
                    .await
                {
                    Ok(resp) => engine_response(resp),
                    Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("oj start: {e}"))
                        .into_response(),
                }
            },
        ))
        .with_state(engine);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(port)
}

/// Append the live-reload client to a streamed HTML document. The stream is
/// passed through untouched (TanStack streams its dehydrated data into the
/// page) and the script tag follows the final chunk; browsers parse a trailing
/// `<script>` after `</html>` into the body.
///
/// The tag carries a CSP nonce when the document has one: the nonce the
/// document's own script tags carry ([`ScriptNonceScan`]), which is the one
/// this request's policy header names (the app writes both from the same
/// request context), else `config_nonce` (Vite's `html.cspNonce`, which its
/// `injectNonceAttributeTagHook` in plugins/html.ts puts on the tags it
/// injects into a page, a static value the app's policy must name). Under a
/// strict policy (`script-src 'nonce-..' 'strict-dynamic'`) a tag without it
/// is refused; Vite's own client needs none there, since it arrives as an
/// import of the app's nonced client entry rather than as a tag of its own.
/// The app's tags are left as they are: Vite adds no nonce to a Start
/// document.
fn inject_reload_client(
    resp: Response,
    url_base: &str,
    stamp: &str,
    config_nonce: Option<&str>,
    page_hmr: bool,
) -> Response {
    use tokio_stream::StreamExt;
    let is_html = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|c| c.to_str().ok())
        .is_some_and(|c| c.contains("text/html"));
    // A compressed body (a worker may set content-encoding) cannot take a
    // plain-text tail without corrupting the stream.
    let encoded = resp
        .headers()
        .get(header::CONTENT_ENCODING)
        .and_then(|c| c.to_str().ok())
        .is_some_and(|c| !c.eq_ignore_ascii_case("identity"));
    if !is_html || encoded {
        return resp;
    }
    let (parts, body) = resp.into_parts();
    let tag = {
        let (url_base, stamp) = (url_base.to_string(), stamp.to_string());
        let config_nonce = config_nonce.map(str::to_string);
        move |document_nonce: Option<&str>| {
            reload_client(
                &url_base,
                &stamp,
                document_nonce.or(config_nonce.as_deref()),
                page_hmr,
            )
        }
    };
    // The tail is made once the body ended, when the scan has seen every tag.
    let stream = futures_util::stream::unfold(
        (
            body.into_data_stream(),
            ScriptNonceScan::default(),
            Some(tag),
        ),
        |(mut body, mut scan, tag)| async move {
            let tag = tag?;
            match body.next().await {
                Some(chunk) => {
                    if let Ok(bytes) = &chunk {
                        scan.feed(bytes);
                    }
                    Some((chunk, (body, scan, Some(tag))))
                }
                None => {
                    let tail = axum::body::Bytes::from(tag(scan.nonce()));
                    Some((Ok::<_, axum::Error>(tail), (body, scan, None)))
                }
            }
        },
    );
    Response::from_parts(parts, axum::body::Body::from_stream(stream))
}

/// The signals the Cloudflare prewarm hold selects on, captured from the boot
/// plugin host once the server build joins.
type ServeInfoUpdates = tokio::sync::watch::Receiver<Option<oj_server::plugins::ServeInfo>>;
struct PrewarmHold {
    updates: ServeInfoUpdates,
    host_gone: tokio::sync::watch::Receiver<bool>,
    init_failed: tokio::sync::watch::Receiver<bool>,
    init_deadline: tokio::time::Instant,
    /// How long an evidence release stays PENDING before the prewarm commits
    /// (the probe-window scale, matching the stall monitor's window): the
    /// stall monitor's evidence is clearable — one silent >window step of a
    /// healthy boot flips it and the next milestone clears it — so a clear
    /// landing within this window re-arms the hold instead of the release
    /// being one-shot. Host death and the init warn bound still release
    /// immediately.
    confirm: std::time::Duration,
}

/// Holds the Cloudflare prewarm until the plugin host's serve info is KNOWN,
/// releasing early only on wedge EVIDENCE: (a) the info arriving decides
/// (worker environments render → skip the prewarm; none → prewarm), (b) the
/// host dying (`host_gone`) releases immediately, while the init-failure
/// evidence watch — the host's stall monitor flipping it when a full probe
/// window passed with no init milestone — makes the release PENDING for one
/// more probe window (`PrewarmHold::confirm`): the evidence is clearable, so
/// a milestone landing within that window re-arms the hold instead of a
/// single silent step of a healthy boot one-shot-releasing a wasted prewarm,
/// and (c) the host's OWN init warn bound (spawn-anchored — never a fresh
/// full period measured from here) is the outer bound, so a boot slower than
/// anyone reasonably waits does not hold the warm engine hostage. A merely
/// slow, healthy boot — elapsed time short of that bound, with no evidence —
/// keeps holding: the earlier flat probe-scale timer prewarmed (wasted CPU,
/// competing with the boot) on every healthy boot slower than one window.
/// `None` means "not known: prewarm"; a LATE serve-info activation still supersedes.
async fn hold_prewarm_for_serve_info(
    hold: &mut PrewarmHold,
) -> Option<oj_server::plugins::ServeInfo> {
    loop {
        if let Some(info) = *hold.updates.borrow_and_update() {
            return Some(info);
        }
        if *hold.host_gone.borrow_and_update() {
            return None;
        }
        if *hold.init_failed.borrow_and_update() {
            // Init-failure evidence: a wedge — or one clearable silent step
            // of a healthy boot (the stall monitor flips on any full window
            // with no milestone; the next milestone clears it). The release
            // is therefore not one-shot: it stays PENDING for one more
            // RPC-scale window, and an evidence-clear landing within it
            // re-arms the hold (the prewarm has not started while we are
            // still in here). Serve info, host death and the init deadline
            // decide immediately as before.
            let confirm = std::cmp::min(
                hold.init_deadline,
                tokio::time::Instant::now() + hold.confirm,
            );
            loop {
                tokio::select! {
                    changed = hold.updates.changed() => {
                        if changed.is_err() {
                            return None;
                        }
                        if let Some(info) = *hold.updates.borrow_and_update() {
                            return Some(info);
                        }
                    }
                    changed = hold.host_gone.changed() => {
                        if changed.is_err() || *hold.host_gone.borrow_and_update() {
                            return None;
                        }
                    }
                    changed = hold.init_failed.changed() => {
                        if changed.is_err() {
                            return None;
                        }
                        if !*hold.init_failed.borrow_and_update() {
                            break; // cleared: a false positive — re-arm
                        }
                    }
                    _ = tokio::time::sleep_until(confirm) => {
                        return None; // still standing: release, prewarm
                    }
                }
            }
            continue;
        }
        tokio::select! {
            changed = hold.updates.changed() => {
                if changed.is_err() {
                    return None;
                }
            }
            changed = hold.host_gone.changed() => {
                if changed.is_err() {
                    return None;
                }
            }
            changed = hold.init_failed.changed() => {
                if changed.is_err() {
                    return None;
                }
            }
            _ = tokio::time::sleep_until(hold.init_deadline) => {
                return None;
            }
        }
    }
}

#[cfg(test)]
fn collect_headers(headers: &header::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // The deferred bundle and the boot's rebuild can both be pending: a
    // document waits for the last of them, not the first to end.
    #[tokio::test]
    async fn documents_wait_for_every_hold() {
        let holds = tokio::sync::watch::channel(0).0;
        let (boot, boot_done) = tokio::sync::oneshot::channel();
        let (deferred, deferred_done) = tokio::sync::oneshot::channel::<()>();
        hold_documents(&holds, boot_done);
        hold_documents(&holds, deferred_done);
        let mut waiting = holds.subscribe();
        boot.send(()).unwrap();
        let left = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            waiting.wait_for(|n| *n < 2),
        )
        .await
        .unwrap()
        .map(|n| *n)
        .unwrap();
        assert_eq!(left, 1, "documents let through with a hold still pending");
        drop(deferred);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            waiting.wait_for(|n| *n == 0),
        )
        .await
        .unwrap()
        .unwrap();
    }

    #[test]
    fn start_build_out_dir_follows_vites_empty_out_dir_rule() {
        let base = tmp("start-out-dir");
        let root = base.join("app");
        let outside = base.join("shared");
        for dir in [root.join("dist"), outside.clone()] {
            std::fs::create_dir_all(dir.join(".git")).unwrap();
            std::fs::write(dir.join("keep.txt"), "x").unwrap();
        }
        let cfg = oj_config::BuildConfig::default();
        // The outDir as `start_build` resolves it, emptied as the build
        // empties a Node server layout's (the command line's `--emptyOutDir`
        // over the config's).
        let prepare_start_out_dir = |root: &Path,
                                     out: Option<PathBuf>,
                                     cfg: &oj_config::BuildConfig,
                                     empty: Option<bool>|
         -> anyhow::Result<PathBuf> {
            let dir = start_out_dir(root, out, cfg);
            crate::build::prepare_out_dir(root, &dir, empty.or(cfg.empty_out_dir))?;
            Ok(dir)
        };

        // Inside the root: emptied, `.git` kept.
        let dist = prepare_start_out_dir(&root, None, &cfg, None).unwrap();
        assert_eq!(dist, root.join("dist"));
        assert!(!dist.join("keep.txt").exists());
        assert!(dist.join(".git").is_dir());

        // Outside the root: left alone.
        prepare_start_out_dir(&root, Some(outside.clone()), &cfg, None).unwrap();
        assert!(
            outside.join("keep.txt").exists(),
            "an outside outDir was emptied"
        );

        // `--emptyOutDir` and `build.emptyOutDir: true` opt in.
        prepare_start_out_dir(&root, Some(outside.clone()), &cfg, Some(true)).unwrap();
        assert!(!outside.join("keep.txt").exists());
        std::fs::write(outside.join("keep.txt"), "x").unwrap();
        let opted = oj_config::BuildConfig {
            empty_out_dir: Some(true),
            out_dir: Some(outside.display().to_string()),
            ..Default::default()
        };
        prepare_start_out_dir(&root, None, &opted, None).unwrap();
        assert!(!outside.join("keep.txt").exists());

        // `build.emptyOutDir: false` keeps an inside outDir.
        std::fs::write(root.join("dist/keep.txt"), "x").unwrap();
        let kept = oj_config::BuildConfig {
            empty_out_dir: Some(false),
            ..Default::default()
        };
        prepare_start_out_dir(&root, None, &kept, None).unwrap();
        assert!(root.join("dist/keep.txt").exists());

        // The root itself is refused even when asked.
        std::fs::write(root.join("src.ts"), "x").unwrap();
        assert!(prepare_start_out_dir(&root, Some(root.clone()), &cfg, Some(true)).is_err());
        assert!(root.join("src.ts").exists());
    }

    #[test]
    fn only_a_full_reload_gate_turns_the_bundlers_hot_updates_off() {
        // No gate: edits apply in place.
        assert!(hot_under_gate(None));
        // A granular gate parks the hot updates for its flush instead of
        // reloading every edit.
        assert!(hot_under_gate(Some(false)));
        // A full-reload gate reloads on every release.
        assert!(!hot_under_gate(Some(true)));
        let bundler = ClientBundler::for_tests(Path::new("/app"));
        bundler.set_hot_enabled(true);
        // The bundle store keys a generation by the mode too: a development
        // client with hot updates on is a hot bundle, nothing else is.
        assert!(bundler.hot_bundle());
        bundler.set_hot_enabled(false);
        assert!(!bundler.hot_enabled());
        assert!(!bundler.hot_bundle());
        // A fresh bundler takes the gate from the config (the knob or the
        // app's `hmr-gate` plugin, which extraction records as
        // `server.hmrGate`), so the boot bundle and its cache key already
        // know the mode: with the default full-reload gate, not hot.
        let mut start = crate::start_bundle::dev::tests::start_at(Path::new("/app"));
        start
            .config
            .server
            .get_or_insert_with(Default::default)
            .hmr_gate = Some(true);
        let gated = ClientBundler::new(start, None);
        assert_eq!(
            gated.hot_enabled(),
            !oj_env::get().knobs.hmr_full_reload,
            "a config gate resolves as the server's own will"
        );
        // A bundle built without the dev server's plugin host is never cached.
        assert!(bundler.cacheable());
    }

    /// The refresher waits out the pause for edits, and not for a bundler
    /// that is to start over: that wait ends as soon as it is asked.
    #[tokio::test(start_paused = true)]
    async fn the_refreshers_pause_ends_when_the_bundler_is_to_start_over() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let began = tokio::time::Instant::now();
        assert!(refresh_pause(|| async { false }).await, "edits paused");
        assert_eq!(began.elapsed(), REFRESH_PAUSE);

        let began = tokio::time::Instant::now();
        assert!(!refresh_pause(|| async { true }).await);
        assert_eq!(began.elapsed(), std::time::Duration::ZERO);

        // Due part of the way through the pause.
        let due = Arc::new(AtomicBool::new(false));
        let later = Arc::clone(&due);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(450)).await;
            later.store(true, SeqCst);
        });
        let began = tokio::time::Instant::now();
        assert!(!refresh_pause(|| async { due.load(SeqCst) }).await);
        assert!(
            began.elapsed() <= std::time::Duration::from_millis(450) + RESTART_CHECK,
            "{:?}",
            began.elapsed()
        );
    }

    #[test]
    fn a_style_edit_moves_the_bundlers_style_epoch() {
        let bundler = ClientBundler::for_tests(Path::new("/app"));
        let epoch = || bundler.style_epoch();
        bundler.note_changes(&[PathBuf::from("/app/src/routes/about.tsx")]);
        assert_eq!(epoch(), 0, "a script edit keeps every style import cached");
        bundler.note_changes(&[
            PathBuf::from("/app/src/a.tsx"),
            PathBuf::from("/app/src/_vars.scss"),
        ]);
        assert_eq!(
            epoch(),
            1,
            "a partial edit recompiles the sheets that use it"
        );
        bundler.note_changes(&[PathBuf::from("/app/postcss.config.mjs")]);
        bundler.note_changes(&[PathBuf::from("/app/src/card.module.css")]);
        assert_eq!(epoch(), 3);
    }
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message as ClientMessage};

    // The watcher re-probes the start entry only for paths that can flip it:
    // the src/start.* ladder and any package.json (its `imports` may map the
    // entry). Ordinary sources never trigger the probe, so an edit to an existing src/start.ts stays an
    // ordinary rebundle (the probe's answer is unchanged either way).
    #[test]
    fn start_entry_candidates_are_the_probe_shapes() {
        let hit = |p: &str| start_entry_candidate(&PathBuf::from(p));
        assert!(hit("/app/src/start.ts"));
        assert!(hit("/app/src/start.jsx"));
        assert!(
            !hit("/app/src/start/index.ts"),
            "a directory index is not an entry"
        );
        assert!(hit("/app/package.json"));
        assert!(hit("/app/packages/dep/package.json"));
        assert!(!hit("/app/src/starter.ts"));
        assert!(!hit("/app/src/start-page.tsx"));
        assert!(
            !hit("/app/src/routes/start.ts"),
            "only directly under a src dir"
        );
        assert!(!hit("/app/src/main.tsx"));
        assert!(!hit("/app/other/start.ts"));
    }

    // The route tree's footer names the start entry, so a tree cached without
    // one must not restore once src/start.ts exists (and the reverse). Edits to
    // the entry's content keep the key. The server-fn resolver never reads it.
    // A bundle that was not cached is served from the build dir, where the
    // next bundle replaces the entry under its fixed name before it becomes
    // the current one: a request in between gets that entry, not a 500.
    #[test]
    fn a_build_dir_entry_the_next_bundle_replaced_is_still_served() {
        let dir = std::env::temp_dir().join(format!("oj-read-chunk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("client-entry.js");
        std::fs::write(&entry, "first bundle").unwrap();
        let pinned = |hash: &str| oj_cache::integrity::ExpectedFile {
            size: "first bundle".len() as u64,
            hash: hash.to_string(),
        };
        assert_eq!(read_chunk(&entry, &pinned("")).unwrap(), b"first bundle");

        std::fs::write(&entry, "the next bundle's entry").unwrap();
        assert_eq!(
            read_chunk(&entry, &pinned("")).unwrap(),
            b"the next bundle's entry"
        );
        // A store blob of another size than recorded is still refused.
        assert!(matches!(
            read_chunk(&entry, &pinned("abc")),
            Err(oj_cache::integrity::VerifyError::WrongSize { .. })
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn route_tree_cache_keys_on_the_start_entry() {
        let root = std::env::temp_dir().join(format!("oj-treekey-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/routes")).unwrap();
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(root.join("src/routes/index.tsx"), "export const Route = 1;").unwrap();
        let tree = root.join("src/routeTree.gen.ts");
        std::fs::write(&tree, "// tree").unwrap();
        let inputs = vec![root.join("src/routes/index.tsx")];
        let outputs = [("routeTree.gen.ts", tree.as_path())];
        let store =
            |kind: &str| codegen_store(&root, &cache, kind, Some("generate.mjs"), None, &[]);

        store("route-tree").persist(&inputs, &outputs).unwrap();
        store("server-fn").persist(&inputs, &outputs).unwrap();
        assert!(store("route-tree").restore(&inputs, &outputs).is_ok());

        std::fs::write(root.join("src/start.ts"), "export const startInstance = 1;").unwrap();
        assert!(
            store("route-tree").restore(&inputs, &outputs).is_err(),
            "a created start entry re-keys the route tree"
        );
        assert!(
            store("server-fn").restore(&inputs, &outputs).is_ok(),
            "the server-fn resolver does not key on the start entry"
        );

        store("route-tree").persist(&inputs, &outputs).unwrap();
        std::fs::write(root.join("src/start.ts"), "export const startInstance = 2;").unwrap();
        assert!(
            store("route-tree").restore(&inputs, &outputs).is_ok(),
            "an edit to the entry keeps the key"
        );

        std::fs::remove_file(root.join("src/start.ts")).unwrap();
        assert!(
            store("route-tree").restore(&inputs, &outputs).is_ok(),
            "removing it restores the entry-less tree"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // `oj dev` and `oj build` generate the route tree under their own env
    // (development and production), which the generator's app code can read:
    // one's tree must not restore for the other.
    #[test]
    fn route_tree_cache_keys_on_the_generator_env() {
        let root = tmp("treeenv");
        std::fs::create_dir_all(root.join("src/routes")).unwrap();
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(root.join("src/routes/index.tsx"), "export const Route = 1;").unwrap();
        let tree = root.join("src/routeTree.gen.ts");
        std::fs::write(&tree, "// tree").unwrap();
        let inputs = vec![root.join("src/routes/index.tsx")];
        let outputs = [("routeTree.gen.ts", tree.as_path())];
        let env = |node_env: &str| vec![("NODE_ENV".to_string(), node_env.to_string())];
        let store = |env: &[(String, String)]| {
            codegen_store(&root, &cache, "route-tree", Some("generate.mjs"), None, env)
        };

        store(&env("development"))
            .persist(&inputs, &outputs)
            .unwrap();
        assert!(
            store(&env("production"))
                .restore(&inputs, &outputs)
                .is_err(),
            "a tree generated under development must not restore for a build"
        );
        assert!(store(&env("development"))
            .restore(&inputs, &outputs)
            .is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A store is built once for its arguments and handed out again while
    /// the files its salt reads stand as they did; one of them moving builds
    /// it again, under a key of its own.
    #[test]
    fn the_codegen_store_is_reused_until_a_salt_input_moves() {
        let root = tmp("storememo");
        std::fs::create_dir_all(root.join("src/routes")).unwrap();
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(root.join("src/routes/index.tsx"), "export const Route = 1;").unwrap();
        std::fs::write(root.join("package.json"), r#"{"name":"app"}"#).unwrap();
        let tree = root.join("src/routeTree.gen.ts");
        std::fs::write(&tree, "// tree").unwrap();
        let inputs = vec![root.join("src/routes/index.tsx")];
        let outputs = [("routeTree.gen.ts", tree.as_path())];
        let store = || codegen_store(&root, &cache, "route-tree", Some("generate.mjs"), None, &[]);

        let first = store();
        assert!(
            Arc::ptr_eq(&first, &store()),
            "the same arguments, nothing moved: the same store"
        );
        assert!(
            !Arc::ptr_eq(
                &first,
                &codegen_store(&root, &cache, "server-fn", None, None, &[])
            ),
            "another kind is another store"
        );
        first.persist(&inputs, &outputs).unwrap();
        assert!(store().restore(&inputs, &outputs).is_ok());

        std::fs::write(root.join("package.json"), r#"{"name":"app","version":"2"}"#).unwrap();
        let second = store();
        assert!(
            !Arc::ptr_eq(&first, &second),
            "package.json rewritten: the salt is read again"
        );
        assert!(
            second.restore(&inputs, &outputs).is_err(),
            "and the tree is keyed anew"
        );
        assert!(Arc::ptr_eq(&second, &store()), "held again from there");

        std::fs::write(cache.join("generate.mjs"), "// script").unwrap();
        let third = store();
        assert!(!Arc::ptr_eq(&second, &third), "the codegen script appeared");
        std::fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: 9").unwrap();
        assert!(!Arc::ptr_eq(&third, &store()), "a lockfile appeared");
        let _ = std::fs::remove_dir_all(&root);
    }

    struct HmrTestServer {
        url: String,
        reloads: Arc<crate::start_reloads::Epochs>,
        error_tx: broadcast::Sender<String>,
        /// The editor channel a plugin's `server.ws.send` lands on.
        ws_tx: broadcast::Sender<String>,
        /// What pages sent the plugins (event, data).
        to_plugins: Arc<std::sync::Mutex<Vec<(String, String)>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for HmrTestServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    type HmrTestState = (
        Arc<crate::start_reloads::Epochs>,
        broadcast::Sender<String>,
        Option<String>,
        Option<Arc<tokio::sync::Notify>>,
        broadcast::Sender<String>,
        ToPlugins,
    );

    impl HmrTestServer {
        async fn start() -> Self {
            Self::start_with(None, None, None, None).await
        }

        async fn start_with_gate(gate: Option<Arc<tokio::sync::Notify>>) -> Self {
            Self::start_with(gate, None, None, None).await
        }

        async fn start_with_ping(ping: Duration) -> Self {
            Self::start_with(None, None, Some(ping), None).await
        }

        /// Pages with a hot client, registering with `bundler`.
        async fn start_hot(ping: Duration, bundler: Arc<ClientBundler>) -> Self {
            Self::start_with(None, None, Some(ping), Some(bundler)).await
        }

        async fn start_with(
            gate: Option<Arc<tokio::sync::Notify>>,
            replay: Option<String>,
            ping: Option<Duration>,
            bundler: Option<Arc<ClientBundler>>,
        ) -> Self {
            let reloads = Arc::new(crate::start_reloads::Epochs::new(None));
            let (error_tx, _) = broadcast::channel(16);
            let (ws_tx, _) = broadcast::channel(16);
            let to_plugins = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink: ToPlugins = {
                let to_plugins = Arc::clone(&to_plugins);
                Arc::new(move |event: &str, data: &str| {
                    to_plugins
                        .lock()
                        .unwrap()
                        .push((event.to_string(), data.to_string()));
                })
            };
            let app = axum::Router::new()
                .route(
                    "/@oj-start/hmr",
                    axum::routing::get(
                        move |ws: WebSocketUpgrade,
                              uri: axum::http::Uri,
                              State((tx, error_tx, replay, gate, ws_tx, sink)): State<
                            HmrTestState,
                        >| async move {
                            let epoch = tx.page(uri.query());
                            let errors = error_tx.subscribe();
                            let events = PageEvents {
                                frames: ws_tx.subscribe(),
                                to_plugins: sink,
                                client: None,
                                viewer: None,
                            };
                            let hot = bundler.as_ref().map(|bundler| HotPage {
                                bundler: Arc::clone(bundler),
                                frames: bundler.hot.subscribe(),
                                reload_needed: Arc::new(|| {}),
                                has: None,
                                another_run: false,
                                owed: Arc::new(|| false),
                            });
                            ws.on_upgrade(move |socket| async move {
                                if let Some(gate) = gate {
                                    gate.notified().await;
                                }
                                start_hmr_socket(
                                    socket,
                                    epoch,
                                    errors,
                                    replay,
                                    hot,
                                    Some(events),
                                    ping,
                                )
                                .await;
                            })
                        },
                    ),
                )
                .with_state((
                    Arc::clone(&reloads),
                    error_tx.clone(),
                    replay,
                    gate,
                    ws_tx.clone(),
                    sink,
                ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}/@oj-start/hmr", listener.local_addr().unwrap());
            let task = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            Self {
                url,
                reloads,
                error_tx,
                ws_tx,
                to_plugins,
                task,
            }
        }

        async fn wait_for_no_subscribers(&self) {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while self.reloads.receivers() != 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("disconnected HMR client retained its reload subscription");
        }
    }

    async fn next_text<S>(client: &mut S) -> String
    where
        S: futures_util::Stream<
                Item = Result<ClientMessage, tokio_tungstenite::tungstenite::Error>,
            > + Unpin,
    {
        // The protocol's pings and pongs are the socket's own (the client
        // answers a ping by itself as it reads); the frames are the page's.
        loop {
            let msg = tokio::time::timeout(std::time::Duration::from_secs(2), client.next())
                .await
                .expect("a frame arrives")
                .unwrap()
                .unwrap();
            match msg {
                ClientMessage::Text(t) => return t.to_string(),
                ClientMessage::Ping(_) | ClientMessage::Pong(_) => {}
                other => panic!("expected a text frame, got {other:?}"),
            }
        }
    }

    /// An open page socket gets a keepalive frame each interval, with
    /// nothing else to send: the page's watchdog counts on hearing from the
    /// server, and a frame on the wire keeps idle-timeout proxies from
    /// cutting the socket.
    #[tokio::test]
    async fn an_idle_page_socket_gets_a_ping_each_interval() {
        let server = HmrTestServer::start_with_ping(Duration::from_millis(100)).await;
        let (mut client, _) = tokio_tungstenite::connect_async(&server.url).await.unwrap();
        let started = std::time::Instant::now();
        for _ in 0..3 {
            assert_eq!(next_text(&mut client).await, PING_FRAME);
        }
        // Three intervals, not a burst on connect.
        assert!(
            started.elapsed() >= Duration::from_millis(250),
            "three pings came in {:?}",
            started.elapsed()
        );
    }

    /// Pings go between the page's real frames, not instead of them.
    #[tokio::test]
    async fn pings_leave_the_pages_frames_alone() {
        let server = HmrTestServer::start_with_ping(Duration::from_millis(100)).await;
        let (mut client, _) = tokio_tungstenite::connect_async(&server.url).await.unwrap();
        assert_eq!(next_text(&mut client).await, PING_FRAME);
        while server.ws_tx.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
        let custom = r#"{"type":"custom","event":"app:hi","data":1}"#;
        server.ws_tx.send(custom.to_string()).unwrap();
        let mut seen = Vec::new();
        while seen.iter().all(|f| f != custom) {
            seen.push(next_text(&mut client).await);
        }
        assert!(
            seen.iter().all(|f| f == custom || f == PING_FRAME),
            "{seen:?}"
        );
    }

    /// A page that stops answering pings is gone, as far as its socket
    /// knows: the server closes the socket after the deadline instead of
    /// keeping it (and the page's hot client) until TCP gives up.
    #[tokio::test]
    async fn a_socket_whose_page_stops_answering_is_closed() {
        let ping = Duration::from_millis(100);
        let server = HmrTestServer::start_with_ping(ping).await;
        let (mut client, _) = tokio_tungstenite::connect_async(&server.url).await.unwrap();
        let started = std::time::Instant::now();
        // A client end that reads nothing answers no protocol ping: a page
        // whose connection is gone.
        tokio::time::sleep(silent_deadline(ping) + ping * 2).await;
        let closed = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match client.next().await {
                    Some(Ok(ClientMessage::Close(frame))) => return frame,
                    None | Some(Err(_)) => return None,
                    Some(Ok(_)) => {}
                }
            }
        })
        .await;
        let frame = closed.expect("the silent page's socket stayed open");
        // It says why, as engine.io's "ping timeout". The close frame may
        // never be read: answering the pings queued while it read nothing,
        // the client writes to a socket the server already closed, and on
        // Linux the reset discards the unread close (macOS delivers it).
        if let Some(frame) = frame {
            assert_eq!(frame.reason.as_str(), PING_TIMEOUT_REASON);
        }
        assert!(
            started.elapsed() >= silent_deadline(ping),
            "closed before the deadline: {:?}",
            started.elapsed()
        );
        server.wait_for_no_subscribers().await;
    }

    /// One that answers stays, however long it is idle, with no word from
    /// its scripts: the protocol's pong, which a browser sends by itself
    /// (as a page paused at a breakpoint still does), is answer enough.
    #[tokio::test]
    async fn a_socket_whose_page_answers_stays_open() {
        let ping = Duration::from_millis(100);
        let server = HmrTestServer::start_with_ping(ping).await;
        let (mut client, _) = tokio_tungstenite::connect_async(&server.url).await.unwrap();
        let until = std::time::Instant::now() + silent_deadline(ping) * 4;
        let mut protocol_pings = 0;
        while std::time::Instant::now() < until {
            match tokio::time::timeout(Duration::from_secs(1), client.next()).await {
                Ok(Some(Ok(ClientMessage::Ping(_)))) => protocol_pings += 1,
                Ok(Some(Ok(ClientMessage::Text(t)))) => assert_eq!(t.as_str(), PING_FRAME),
                other => panic!("the answering page's socket ended: {other:?}"),
            }
        }
        assert!(protocol_pings >= 3, "{protocol_pings} protocol pings");
        assert_eq!(
            server.reloads.receivers(),
            1,
            "the answering page was dropped"
        );
    }

    /// A page whose socket died without a close opens a new one under the
    /// same runtime id, and the dead one's server end closes later, at its
    /// ping deadline. That close must leave the page registered: taken off,
    /// every later edit would leave it out and reload it, instead of
    /// patching it in place.
    #[tokio::test]
    async fn a_dead_sockets_late_close_leaves_its_page_on_the_engine() {
        let ping = Duration::from_millis(100);
        let bundler = Arc::new(ClientBundler::for_tests(Path::new("/app")));
        let server = HmrTestServer::start_hot(ping, Arc::clone(&bundler)).await;
        let hello = || ClientMessage::Text(r#"{"type":"oj:client","id":"c1"}"#.into());
        // The first socket announces the page, then goes silent (reads
        // nothing, so answers no ping).
        let (mut dead, _) = tokio_tungstenite::connect_async(&server.url).await.unwrap();
        dead.send(hello()).await.unwrap();
        // Its replacement announces the same page and keeps answering.
        let (mut live, _) = tokio_tungstenite::connect_async(&server.url).await.unwrap();
        live.send(hello()).await.unwrap();
        let until = std::time::Instant::now() + silent_deadline(ping) * 3;
        while std::time::Instant::now() < until {
            assert_eq!(next_text(&mut live).await, PING_FRAME);
        }
        // By now the server closed the silent one.
        let closed = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match dead.next().await {
                    Some(Ok(ClientMessage::Close(_))) | None | Some(Err(_)) => return,
                    Some(Ok(_)) => {}
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "the silent socket was never closed");
        // The bundler's own list (this test bundler runs no engine; the
        // engine hears of pages through the same count, in order).
        assert_eq!(
            bundler.pages(),
            vec!["c1".to_string()],
            "the dead socket's close took the page off with it"
        );
        // Its last socket closing takes it off.
        live.close(None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !bundler.pages().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the page stayed on after its last socket closed");
    }

    #[tokio::test]
    async fn a_socket_without_an_interval_sends_no_pings() {
        let server = HmrTestServer::start().await;
        let (mut client, _) = tokio_tungstenite::connect_async(&server.url).await.unwrap();
        let quiet = tokio::time::timeout(Duration::from_millis(300), client.next()).await;
        assert!(quiet.is_err(), "a frame arrived: {quiet:?}");
    }

    /// Vite's bundled dev error path: a page connecting while the client
    /// bundle is broken gets the stored failure first (lastBuildError replay),
    /// a later failure arrives as its own frame, and a reload still follows.
    #[tokio::test]
    async fn start_hmr_replays_the_build_error_then_forwards_new_ones() {
        let stored = r#"{"type":"error","err":{"message":"first"}}"#.to_string();
        let server = HmrTestServer::start_with(None, Some(stored.clone()), None, None).await;
        let (mut client, _) = connect_async(&server.url).await.unwrap();
        assert_eq!(
            next_text(&mut client).await,
            stored,
            "the stored error replays on connect"
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while server.error_tx.receiver_count() != 1 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        let later = r#"{"type":"error","err":{"message":"second"}}"#.to_string();
        server.error_tx.send(later.clone()).unwrap();
        assert_eq!(next_text(&mut client).await, later);
        server.reloads.bump();
        assert_eq!(next_text(&mut client).await, "reload");
    }

    /// Vite's ws server carries custom events both ways: a plugin's
    /// `server.ws.send` reaches the page (only custom frames: the editor
    /// channel also carries the plain dev path's own HMR frames), and the
    /// page's `import.meta.hot.send` reaches `server.ws.on`. The HMR gate
    /// (no hot page here) leaves both on, as Vite's send never depends on it.
    #[tokio::test]
    async fn start_hmr_relays_custom_events_between_the_page_and_the_plugins() {
        let server = HmrTestServer::start().await;
        let (mut client, _) = connect_async(&server.url).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while server.ws_tx.receiver_count() != 1 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        server
            .ws_tx
            .send(r#"{"type":"full-reload","path":"*"}"#.to_string())
            .unwrap();
        let custom = r#"{"type":"custom","event":"app:pong","data":{"n":2}}"#.to_string();
        server.ws_tx.send(custom.clone()).unwrap();
        assert_eq!(
            next_text(&mut client).await,
            custom,
            "the custom frame arrives, the full-reload frame before it never does"
        );

        client
            .send(ClientMessage::Text(
                r#"{"type":"custom","event":"app:ping","data":{"n":1}}"#.into(),
            ))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while server.to_plugins.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the page's custom event reaches the plugins");
        assert_eq!(
            *server.to_plugins.lock().unwrap(),
            vec![("app:ping".to_string(), r#"{"n":1}"#.to_string())]
        );
    }

    #[test]
    fn live_reload_client_takes_the_hmr_overlay_setting_like_vites_client() {
        let dir = std::env::temp_dir().join(format!("oj-live-reload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        oj_server::write_start_assets(&dir).unwrap();
        let js = std::fs::read_to_string(dir.join("live-reload.js")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let on = render_live_reload(
            &js,
            true,
            "/app",
            Some("1f-3".into()),
            Some(7),
            Some(Duration::from_millis(1500)),
        );
        let off = render_live_reload(&js, false, "", None, None, None);
        assert!(on.contains("const enableOverlay = true;"), "{on}");
        // The dev urls' prefix under `base`, filled in as a string.
        assert!(on.contains("const base = \"/app\";"), "{on}");
        assert!(off.contains("const base = \"\";"), "{off}");
        // The document's stamp, from the script's url.
        assert!(on.contains("const stamp = \"1f-3\";"), "{on}");
        assert!(off.contains("const stamp = null;"), "{off}");
        // The hot changes the document has, from the script's url too.
        assert!(on.contains("const docHas = 7;"), "{on}");
        assert!(off.contains("const docHas = null;"), "{off}");
        // The keepalive interval the watchdog counts on; none turns it off.
        assert!(on.contains("const pingMs = 1500;"), "{on}");
        assert!(off.contains("const pingMs = 0;"), "{off}");
        assert!(!on.contains("__OJ_PING_MS__"));
        assert!(!on.contains("__OJ_DEV_BASE__"));
        assert!(off.contains("const enableOverlay = false;"), "{off}");
        assert!(!off.contains("__HMR_ENABLE_OVERLAY__"));
        // Off, an error frame is logged and the overlay never mounts.
        let show = &off[off.find("function showError").unwrap()..];
        let guard = show.find("if (!enableOverlay) return;").unwrap();
        assert!(guard < show.find("error-overlay.js").unwrap());
    }

    #[test]
    fn client_error_frame_wraps_the_recorded_failure_as_a_vite_error_payload() {
        let dir = std::env::temp_dir().join(format!("oj-client-error-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(client_error_frame(&dir), None, "no record, no frame");
        std::fs::write(
            dir.join(CLIENT_ERROR_FILE),
            r#"{"message":"boom","id":"/app/src/a.jsx","loc":{"line":1,"column":2}}"#,
        )
        .unwrap();
        let frame: serde_json::Value =
            serde_json::from_str(&client_error_frame(&dir).unwrap()).unwrap();
        assert_eq!(frame["type"], "error");
        assert_eq!(frame["err"]["message"], "boom");
        assert_eq!(frame["err"]["id"], "/app/src/a.jsx");
        assert_eq!(frame["err"]["loc"]["line"], 1);
        std::fs::write(dir.join(CLIENT_ERROR_FILE), "not json").unwrap();
        assert_eq!(client_error_frame(&dir), None, "a torn record is no frame");
    }

    #[test]
    fn a_bundler_that_fails_before_the_build_names_its_error_in_the_overlay() {
        let reason = "client entry bundling failed: Error: oj: cannot resolve 'rolldown' from /app     at resolveOjRolldown (file:///app/resolve-pkg.mjs:127:11)";
        let frame: serde_json::Value =
            serde_json::from_str(&bundler_failure_frame(reason)).unwrap();
        assert_eq!(frame["type"], "error");
        assert_eq!(
            frame["err"]["message"],
            "client entry bundling failed: Error: oj: cannot resolve 'rolldown' from /app"
        );
        assert_eq!(frame["err"]["stack"], reason);
    }

    #[tokio::test]
    async fn start_hmr_releases_closed_clients_without_a_reload() {
        let server = HmrTestServer::start().await;
        for _ in 0..5 {
            let (mut client, _) = connect_async(&server.url).await.unwrap();
            assert_eq!(server.reloads.receivers(), 1);
            client.close(None).await.unwrap();
            server.wait_for_no_subscribers().await;
            let response = tokio::time::timeout(std::time::Duration::from_secs(2), client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(matches!(response, ClientMessage::Close(_)));
        }
    }

    #[tokio::test]
    async fn start_hmr_completes_close_handshakes_while_reloads_arrive() {
        use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};

        let gate = Arc::new(tokio::sync::Notify::new());
        let server = HmrTestServer::start_with_gate(Some(gate.clone())).await;
        let close = CloseFrame {
            code: CloseCode::Normal,
            reason: "leaving the preview".into(),
        };
        for attempt in 0..64 {
            let (mut client, _) = connect_async(&server.url).await.unwrap();
            client.close(Some(close.clone())).await.unwrap();
            // The closing client is still subscribed when the change goes out.
            assert_eq!(server.reloads.receivers(), 1);
            server.reloads.bump();
            // Let the I/O driver observe the close frame before releasing the handler.
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            gate.notify_one();
            let reply = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    match client.next().await {
                        Some(Ok(ClientMessage::Close(frame))) => break frame,
                        Some(Ok(ClientMessage::Text(text))) => {
                            assert!(text == "reload" || text == BEHIND_FRAME, "{text}")
                        }
                        other => panic!("close handshake failed on attempt {attempt}: {other:?}"),
                    }
                }
            })
            .await
            .expect("close handshake did not finish while a reload was pending");
            assert_eq!(reply, Some(close.clone()));
            server.wait_for_no_subscribers().await;
        }
    }

    #[tokio::test]
    async fn start_hmr_releases_dropped_clients_without_a_reload() {
        let server = HmrTestServer::start().await;
        for _ in 0..5 {
            let (client, _) = connect_async(&server.url).await.unwrap();
            assert_eq!(server.reloads.receivers(), 1);
            drop(client);
            server.wait_for_no_subscribers().await;
        }
    }

    #[tokio::test]
    async fn start_hmr_reloads_a_busy_page_once_for_many_changes() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let server = HmrTestServer::start_with_gate(Some(gate.clone())).await;
        let (mut client, _) = connect_async(&server.url).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while server.reloads.receivers() != 1 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("client subscription never registered");
        // The handler is held while the changes go out: a count, not a queue,
        // so none is lost and the page reloads once onto the newest (found
        // behind when the handler starts).
        for _ in 0..32 {
            assert!(server.reloads.bump());
        }
        gate.notify_one();
        assert_eq!(next_text(&mut client).await, BEHIND_FRAME);
        let more = tokio::time::timeout(std::time::Duration::from_millis(200), client.next()).await;
        assert!(more.is_err(), "the page reloaded more than once: {more:?}");
        client.close(None).await.unwrap();
        server.wait_for_no_subscribers().await;
    }

    /// A page still loading when a change went out had no socket to take it:
    /// its document's stamp says it is behind, and it reloads on connect. A
    /// page rendered after the change stays.
    #[tokio::test]
    async fn start_hmr_reloads_a_page_that_connects_behind() {
        let server = HmrTestServer::start().await;
        let rendered = server.reloads.stamp();
        server.reloads.bump();
        let (mut behind, _) = connect_async(format!("{}?g={rendered}", server.url))
            .await
            .unwrap();
        assert_eq!(next_text(&mut behind).await, BEHIND_FRAME);
        let current = server.reloads.stamp();
        let (mut fresh, _) = connect_async(format!("{}?g={current}", server.url))
            .await
            .unwrap();
        let quiet = tokio::time::timeout(std::time::Duration::from_millis(200), fresh.next()).await;
        assert!(
            quiet.is_err(),
            "a current page reloaded on connect: {quiet:?}"
        );
        server.reloads.bump();
        assert_eq!(next_text(&mut fresh).await, "reload");
    }

    #[tokio::test]
    async fn start_hmr_keeps_live_clients_subscribed_after_incoming_messages() {
        let server = HmrTestServer::start().await;
        let (mut client, _) = connect_async(&server.url).await.unwrap();
        client
            .send(ClientMessage::Text("ignored".into()))
            .await
            .unwrap();
        client
            .send(ClientMessage::Ping(vec![1, 2, 3].into()))
            .await
            .unwrap();
        let pong = tokio::time::timeout(std::time::Duration::from_secs(2), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(pong, ClientMessage::Pong(vec![1, 2, 3].into()));
        for _ in 0..2 {
            assert!(server.reloads.bump());
            let reload = tokio::time::timeout(std::time::Duration::from_secs(2), client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(reload, ClientMessage::Text("reload".into()));
        }
        client.close(None).await.unwrap();
        server.wait_for_no_subscribers().await;
    }

    fn tmp(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("oj-startdev-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn req(method: &str, path: &str) -> Request {
        axum::http::Request::builder()
            .method(method)
            .uri(path)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    fn prewarm_channels() -> (
        tokio::sync::watch::Sender<Option<oj_server::plugins::ServeInfo>>,
        tokio::sync::watch::Sender<bool>,
        tokio::sync::watch::Sender<bool>,
        PrewarmHold,
    ) {
        let (info_tx, updates) = tokio::sync::watch::channel(None);
        let (gone_tx, host_gone) = tokio::sync::watch::channel(false);
        let (fail_tx, init_failed) = tokio::sync::watch::channel(false);
        let hold = PrewarmHold {
            updates,
            host_gone,
            init_failed,
            init_deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(300),
            confirm: std::time::Duration::from_secs(20),
        };
        (info_tx, gone_tx, fail_tx, hold)
    }

    // (a) The hold outlives any flat RPC-scale timer while the boot is merely
    // slow and healthy: the serve info arriving is what decides, even minutes
    // in — never a 20 s timer prewarming against a still-booting host.
    #[tokio::test(start_paused = true)]
    async fn prewarm_hold_waits_out_a_healthy_slow_boot_for_the_serve_info() {
        let (info_tx, _gone_tx, _fail_tx, mut hold) = prewarm_channels();
        let start = tokio::time::Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(120)).await;
            let _ = info_tx.send(Some(oj_server::plugins::ServeInfo::default()));
        });
        let known = hold_prewarm_for_serve_info(&mut hold).await;
        assert!(known.is_some(), "the arriving serve info decides");
        let held = start.elapsed();
        assert!(
            held >= std::time::Duration::from_secs(120),
            "held past the old RPC-scale bound on a healthy slow boot: {held:?}"
        );
        assert!(
            held < std::time::Duration::from_secs(300),
            "released by the info, not the deadline: {held:?}"
        );
    }

    // (c) With nothing deciding and no wedge evidence, the hold's outer bound
    // is the host's OWN init deadline — the prewarm then proceeds anyway.
    #[tokio::test(start_paused = true)]
    async fn prewarm_hold_releases_at_the_init_deadline_when_nothing_decides() {
        let (_info_tx, _gone_tx, _fail_tx, mut hold) = prewarm_channels();
        let start = tokio::time::Instant::now();
        let known = hold_prewarm_for_serve_info(&mut hold).await;
        assert!(known.is_none(), "not known: the caller prewarms");
        assert!(
            start.elapsed() >= std::time::Duration::from_secs(300),
            "the outer bound is the init deadline, got {:?}",
            start.elapsed()
        );
    }

    // (b) Wedge evidence releases the hold: the host dying immediately, and
    // standing init-failure evidence after its pending-release confirmation
    // window (the evidence is clearable now, so the release is not one-shot).
    #[tokio::test(start_paused = true)]
    async fn prewarm_hold_releases_on_wedge_evidence() {
        let (_info_tx, _gone_tx, fail_tx, mut hold) = prewarm_channels();
        let start = tokio::time::Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(40)).await;
            let _ = fail_tx.send(true);
            // The real sender lives in the PluginHost for the whole session:
            // dropping it here would read as the host vanishing.
            std::mem::forget(fail_tx);
        });
        assert!(hold_prewarm_for_serve_info(&mut hold).await.is_none());
        let held = start.elapsed();
        assert!(
            held >= std::time::Duration::from_secs(60)
                && held < std::time::Duration::from_secs(300),
            "standing evidence released the hold after its confirmation window: {held:?}"
        );

        let (_info_tx, gone_tx, _fail_tx, mut hold) = prewarm_channels();
        let start = tokio::time::Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            let _ = gone_tx.send(true);
        });
        assert!(hold_prewarm_for_serve_info(&mut hold).await.is_none());
        assert!(
            start.elapsed() < std::time::Duration::from_secs(300),
            "the host dying released the hold: {:?}",
            start.elapsed()
        );
    }

    // (b') The evidence release is NOT one-shot: the stall monitor's evidence
    // clears on the next milestone, so a healthy boot with ONE silent step
    // longer than the stall window flips it and then clears it — the pending
    // release re-arms and the hold keeps holding for the serve info instead
    // of launching a wasted prewarm. Standing evidence still releases (the
    // test above); a second, later wedge still gets its own pending release.
    #[tokio::test(start_paused = true)]
    async fn prewarm_hold_re_arms_when_evidence_clears_before_the_confirm_window() {
        let (info_tx, _gone_tx, fail_tx, mut hold) = prewarm_channels();
        let start = tokio::time::Instant::now();
        tokio::spawn(async move {
            // One silent >window step: evidence at 30s, milestone clears it
            // at 35s (inside the 20s confirmation window).
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            let _ = fail_tx.send(true);
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let _ = fail_tx.send(false);
            // The boot finishes much later: the serve info decides.
            tokio::time::sleep(std::time::Duration::from_secs(85)).await;
            let _ = info_tx.send(Some(oj_server::plugins::ServeInfo::default()));
            // As above: the real senders outlive the hold.
            std::mem::forget(fail_tx);
            std::mem::forget(info_tx);
        });
        let known = hold_prewarm_for_serve_info(&mut hold).await;
        assert!(
            known.is_some(),
            "the cleared evidence re-armed the hold; the info decided"
        );
        let held = start.elapsed();
        assert!(
            held >= std::time::Duration::from_secs(120),
            "held through the false positive to the serve info: {held:?}"
        );
        assert!(
            held < std::time::Duration::from_secs(300),
            "released by the info, not the deadline: {held:?}"
        );
    }

    // The rebundle gate's input set: closure.json parses to the file set, and
    // anything unreadable reads as empty, which the gate treats as unknown
    // (always rebundle) — a torn or missing closure must never suppress one.
    #[test]
    fn client_closure_parses_and_defaults_to_empty() {
        let dir = tmp("closure-load");
        assert!(
            load_client_closure(&dir).is_empty(),
            "missing file is empty"
        );
        std::fs::write(dir.join("closure.json"), "{ not json").unwrap();
        assert!(load_client_closure(&dir).is_empty(), "torn file is empty");
        std::fs::write(
            dir.join("closure.json"),
            r#"["/app/src/a.tsx","/app/styles/app.css"]"#,
        )
        .unwrap();
        let set = load_client_closure(&dir);
        assert!(set.contains(Path::new("/app/src/a.tsx")));
        assert!(set.contains(Path::new("/app/styles/app.css")));
        assert_eq!(set.len(), 2);
    }

    // Vite's import-glob hotUpdate: an added file re-expands the importer of
    // each glob whose patterns match it (picomatch with `dot: !!exhaustive`,
    // node_modules ignored unless exhaustive) and changes nothing else. That
    // is the one way a NEW file changes a bundle whose inputs all resolved.
    // New is what the bundle never read, however the watcher reported it (a
    // file renamed into place is a rename event). The calls are
    // the glob expansion's output (glob-scopes.json), verbatim.
    #[test]
    fn new_files_rebundle_only_when_a_glob_matches_them() {
        let dir = tmp("glob-scopes-load");
        assert!(
            load_client_glob_scopes(&dir).is_empty(),
            "missing file is empty"
        );
        std::fs::write(dir.join("glob-scopes.json"), "{ not json").unwrap();
        assert!(
            load_client_glob_scopes(&dir).is_empty(),
            "torn file is empty"
        );
        // The app as the watcher spells it; the closure holds real paths.
        let app = dir.join("app");
        let a = app.to_string_lossy().replace('\\', "/");
        std::fs::write(
            dir.join("glob-scopes.json"),
            serde_json::json!([
                {"patterns": [format!("{a}/src/icons/**/*.{{svg,png}}"), format!("!{a}/src/icons/skip/**")], "exhaustive": false, "caseSensitive": false},
                {"patterns": [format!("{a}/src/modules/*/messages/*.json")], "exhaustive": false, "caseSensitive": true},
                {"patterns": [format!("{a}/src/routes/\\[id\\]/*.ts")], "exhaustive": false, "caseSensitive": true},
            ])
            .to_string(),
        )
        .unwrap();
        let scopes = load_client_glob_scopes(&dir);
        assert_eq!(scopes.len(), 3);

        let file = |rel: &str| {
            let p = app.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x").unwrap();
            p
        };
        let bundled = file("src/modules/home/messages/en.json");
        let closure: std::collections::HashSet<PathBuf> =
            [std::fs::canonicalize(&bundled).unwrap()].into();
        for (rel, rebundles) in [
            ("src/modules/new/messages/fr.json", true),
            ("src/icons/deep/new.svg", true),
            ("src/icons/Deep/Logo.SVG", true),
            ("src/routes/[id]/edit.ts", true),
            // A member the bundle already read: an edit, not an add.
            ("src/modules/home/messages/en.json", false),
            // Under a glob's scan base, matched by none of its patterns.
            ("src/modules/dashboard/components/sedf1aa6r", false),
            ("src/modules/x/New.tsx", false),
            ("src/icons/skip/a.svg", false),
            ("src/icons/.cache/a.svg", false),
            ("src/icons/node_modules/a.svg", false),
            ("src/routes/i/edit.ts", false),
            (".wrangler/state/v3/trace-store/a.sqlite-wal", false),
        ] {
            assert_eq!(
                added_to_glob(&scopes, &closure, &file(rel)),
                rebundles,
                "{rel}"
            );
        }
        let gone = app.join("src/modules/gone/messages/de.json");
        assert!(
            !added_to_glob(&scopes, &closure, &gone),
            "a path no longer on disk was nothing a glob expands to"
        );
        assert!(!added_to_glob(
            &[],
            &closure,
            &file("src/modules/new/messages/fr.json")
        ));

        // A directory moved into place is one event, no add itself; the
        // shared watcher follows it with a create for each file inside.
        let mut known = KnownFiles(Default::default());
        let staged = dir.join("staged");
        std::fs::create_dir_all(staged.join("messages")).unwrap();
        std::fs::write(staged.join("messages/en.json"), "{}").unwrap();
        let moved = app.join("src/modules/moved");
        std::fs::rename(&staged, &moved).unwrap();
        let renamed = notify::Event::new(notify::EventKind::Modify(
            notify::event::ModifyKind::Name(notify::event::RenameMode::Any),
        ))
        .add_path(moved.clone());
        assert!(
            known.adds(&renamed).is_empty(),
            "a directory is no add itself"
        );
        let inside = moved.join("messages/en.json");
        let synth = notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::Any))
            .add_path(inside.clone());
        assert_eq!(known.adds(&synth), std::slice::from_ref(&inside));
        assert!(added_to_glob(&scopes, &closure, &inside));
        // A file renamed into place is an add; its vanished source is not.
        let target = file("src/modules/renamed/messages/it.json");
        let rename = notify::Event::new(notify::EventKind::Modify(
            notify::event::ModifyKind::Name(notify::event::RenameMode::Both),
        ))
        .add_path(app.join("src/.it.json.tmp"))
        .add_path(target.clone());
        let adds = known.adds(&rename);
        assert_eq!(adds, std::slice::from_ref(&target));
        assert_eq!(change_type(&target, &adds.into_iter().collect()), "create");

        // A cache an older oj wrote: scan bases, matched as before.
        std::fs::write(
            dir.join("glob-scopes.json"),
            format!(r#"["{a}/src/content"]"#),
        )
        .unwrap();
        let legacy = load_client_glob_scopes(&dir);
        assert!(added_to_glob(
            &legacy,
            &closure,
            &file("src/content/a/b.txt")
        ));
        assert!(!added_to_glob(&legacy, &closure, &file("src/other.json")));
    }

    // Chokidar calls an event for a path in its watched set a change, and one
    // for a path it did not know an add, whatever the OS reported: an atomic
    // save renamed onto a live file is an update (a lazy glob member no
    // worker loaded must not re-expand its importer), a file renamed into
    // place is a create, and so is one recreated after its delete settled.
    // Vite's import-glob hotUpdate, the other way round and for the server
    // graphs: a file created or deleted where a module's glob looks changes
    // that module's expansion, so the module counts as changed although its
    // own file was not written (the client engine finds it through a watch
    // on the glob's directory, the server graphs through this list). A
    // member that exists and the bundle already read is an edit: nothing
    // re-expands for it. A deleted member the bundler has no module for by
    // its bare path (a `?raw` one) still gates the rebundle through its glob.
    #[test]
    fn a_glob_member_created_or_deleted_re_expands_its_importer() {
        let dir = tmp("glob-importers");
        let app = dir.join("app");
        let a = app.to_string_lossy().replace('\\', "/");
        let posts = app.join("src/posts.tsx");
        let icons = app.join("src/icons.tsx");
        std::fs::write(
            dir.join("glob-scopes.json"),
            serde_json::json!([
                {"importer": posts, "patterns": [format!("{a}/src/content/*.md")], "exhaustive": false, "caseSensitive": true},
                {"importer": icons, "patterns": [format!("{a}/src/icons/**/*.svg")], "exhaustive": false, "caseSensitive": true},
                // A cache an older oj wrote names no importer: it still gates.
                {"patterns": [format!("{a}/src/data/*.json")], "exhaustive": false, "caseSensitive": true},
            ])
            .to_string(),
        )
        .unwrap();
        let importers = load_client_glob_importers(&dir);
        assert_eq!(importers.len(), 2, "the entries naming an importer");
        let scopes = load_client_glob_scopes(&dir);
        assert_eq!(scopes.len(), 3, "every entry gates the rebundle");

        let file = |rel: &str| {
            let p = app.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x").unwrap();
            p
        };
        let read = file("src/content/read.md");
        let closure: std::collections::HashSet<PathBuf> =
            [std::fs::canonicalize(&read).unwrap()].into();
        let gone = app.join("src/content/gone.md");
        let created = file("src/content/new.md");
        let elsewhere = file("src/other/new.md");
        let data_gone = app.join("src/data/old.json");

        assert!(gone_from_glob(&scopes, &gone), "a deleted member");
        assert!(
            gone_from_glob(&scopes, &data_gone),
            "under a legacy entry too"
        );
        assert!(
            !gone_from_glob(&scopes, &read),
            "a member on disk is an edit"
        );
        assert!(!gone_from_glob(&scopes, &created));
        assert!(
            !gone_from_glob(&scopes, &app.join("src/other/gone.md")),
            "a deleted file no glob matches"
        );
        assert!(!gone_from_glob(&[], &gone));

        let hit = |paths: &[&PathBuf]| {
            glob_importers_hit(
                &importers,
                &closure,
                &paths.iter().map(|p| (*p).clone()).collect(),
            )
        };
        assert_eq!(
            hit(&[&created]),
            std::slice::from_ref(&posts),
            "a create re-expands"
        );
        assert_eq!(
            hit(&[&gone]),
            std::slice::from_ref(&posts),
            "a delete re-expands"
        );
        assert!(
            hit(&[&read]).is_empty(),
            "an edit of a member re-expands nothing"
        );
        assert!(hit(&[&elsewhere]).is_empty(), "a file no glob matches");
        assert_eq!(
            hit(&[&created, &gone, &app.join("src/icons/a.svg")]),
            [icons.clone(), posts.clone()],
            "each importer once, in order"
        );
        assert!(
            glob_importers_hit(&[], &closure, &[created.clone()].into()).is_empty(),
            "no importers recorded"
        );
    }

    #[test]
    fn renames_onto_known_files_are_changes_as_in_chokidar() {
        use notify::event::{CreateKind, DataChange, ModifyKind, RemoveKind, RenameMode};
        use notify::{Event, EventKind};
        let app = tmp("known-files");
        let file = |rel: &str| {
            let p = app.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x").unwrap();
            p
        };
        let live = file("src/pages/live.tsx");
        file("node_modules/dep/index.js");
        let mut known = KnownFiles(oj_server::watched_files(&app));
        assert!(known.0.contains(&std::fs::canonicalize(&live).unwrap()));
        assert!(
            !known
                .0
                .iter()
                .any(|p| p.components().any(|c| c.as_os_str() == "node_modules")),
            "node_modules is never watched"
        );
        let ev = |kind, paths: &[&PathBuf]| {
            let mut ev = Event::new(kind);
            ev.paths = paths.iter().map(|p| (*p).clone()).collect();
            ev
        };
        let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Both));
        let create = EventKind::Create(CreateKind::File);

        // An editor's atomic save onto a file the scan saw.
        let staged = file("src/pages/.live.tsx.tmp");
        std::fs::rename(&staged, &live).unwrap();
        let adds = known.adds(&ev(rename, &[&staged, &live]));
        assert!(adds.is_empty(), "{adds:?}");
        assert_eq!(change_type(&live, &adds.into_iter().collect()), "update");
        // FSEvents' sticky created flag on a later write of the same file.
        assert!(known.adds(&ev(create, &[&live])).is_empty());
        // Unlinked and recreated inside one batch: chokidar's atomic change.
        std::fs::remove_file(&live).unwrap();
        assert!(known
            .adds(&ev(EventKind::Remove(RemoveKind::File), &[&live]))
            .is_empty());
        file("src/pages/live.tsx");
        assert!(known.adds(&ev(create, &[&live])).is_empty());
        known.forget_gone(&[live.clone()].into());
        assert!(
            known.adds(&ev(create, &[&live])).is_empty(),
            "still on disk"
        );

        // A new file renamed into place is an add, once.
        let fresh = app.join("src/pages/fresh.tsx");
        let staged = file("src/pages/.fresh.tsx.tmp");
        std::fs::rename(&staged, &fresh).unwrap();
        assert_eq!(
            known.adds(&ev(rename, &[&staged, &fresh])),
            std::slice::from_ref(&fresh)
        );
        let write = EventKind::Modify(ModifyKind::Data(DataChange::Content));
        assert!(known.adds(&ev(write, &[&fresh])).is_empty());
        // Deleted in a settled batch, then created again: an add.
        std::fs::remove_file(&fresh).unwrap();
        known.forget_gone(&[fresh.clone()].into());
        file("src/pages/fresh.tsx");
        assert_eq!(
            known.adds(&ev(create, &[&fresh])),
            std::slice::from_ref(&fresh)
        );
        // A file a write event named first is known: its later rename is a change.
        let edited = file("src/pages/edited.tsx");
        assert!(known.adds(&ev(write, &[&edited])).is_empty());
        assert!(known.adds(&ev(rename, &[&edited])).is_empty());
    }

    // The client bundle leaves the generated route tree and its own dir out
    // of closure.json: a glob reaching either has not grown, or a restore of
    // such an app would miss on every boot.
    #[test]
    fn restore_glob_members_skip_what_the_closure_leaves_out() {
        let app = tmp("restore-glob-members");
        let file = |rel: &str| {
            let p = app.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x").unwrap();
            p
        };
        let member = file("src/lib/a.ts");
        file("src/routeTree.gen.ts");
        file("src/.oj/start/manifest.ts");
        let kept = file("src/routeTree.generated.ts");
        let cache = app.join("src/.oj/start");
        let scopes = app.join("glob-scopes.json");
        let a = app.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &scopes,
            serde_json::json!([{"patterns": [format!("{a}/src/**/*.ts")], "exhaustive": true, "caseSensitive": true}])
                .to_string(),
        )
        .unwrap();
        let mut got = restorable_glob_members(&scopes, &cache);
        got.sort();
        assert_eq!(got, [member, kept]);
        for (name, generated) in [
            ("routeTree.gen.ts", true),
            ("routeTree.gen.jsx", true),
            ("routeTree.gen.d.ts", false),
            ("routeTree.ts", false),
        ] {
            assert_eq!(
                crate::start_bundle::dev::is_route_tree_gen(Path::new(name)),
                generated,
                "{name}"
            );
        }
    }

    // A cache dir reached through a symlink: the closure leaves its files out
    // by realpath, so a glob reaching that realpath has not grown either.
    #[cfg(unix)]
    #[test]
    fn restore_glob_members_skip_a_symlinked_cache_by_its_realpath() {
        let app = std::fs::canonicalize(tmp("restore-glob-link")).unwrap();
        std::fs::create_dir_all(app.join("src/lib")).unwrap();
        std::fs::create_dir_all(app.join("src/out/start")).unwrap();
        std::fs::create_dir_all(app.join(".oj")).unwrap();
        let member = app.join("src/lib/a.ts");
        std::fs::write(&member, "x").unwrap();
        std::fs::write(app.join("src/out/start/manifest.ts"), "x").unwrap();
        let cache = app.join(".oj/start");
        std::os::unix::fs::symlink(app.join("src/out/start"), &cache).unwrap();
        let scopes = app.join("glob-scopes.json");
        let a = app.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &scopes,
            serde_json::json!([{"patterns": [format!("{a}/src/**/*.ts")], "exhaustive": true, "caseSensitive": true}])
                .to_string(),
        )
        .unwrap();
        assert_eq!(restorable_glob_members(&scopes, &cache), [member]);
        let _ = std::fs::remove_dir_all(&app);
    }

    // The rebundle worker tracks the regen outputs' content against what the
    // worker environments last saw and pushes only real moves: rewritten
    // content and a newly created file count, an untouched file (or one
    // missing throughout) does not — regardless of WHO rewrote the file (this
    // run's regen or the framework plugin's own generator racing it).
    #[test]
    fn changed_regen_outputs_detects_rewrites_and_creations() {
        let dir = tmp("regen-outputs");
        let tree = dir.join("routeTree.gen.ts");
        let resolver = dir.join("server-fn-resolver.mjs");
        let missing = dir.join("never-written.mjs");
        std::fs::write(&tree, "tree v1").unwrap();
        let files = [tree.clone(), resolver.clone(), missing.clone()];
        let seen = oj_server::ContentIndex::default();
        for p in &files {
            seen.settle(p, oj_server::Baseline::Pushed);
        }

        // Nothing rewritten: no changes, even for the still-missing files.
        assert!(changed_regen_outputs(&files, &seen).is_empty());

        // A rewrite and a creation both count; the untouched missing file not.
        std::fs::write(&tree, "tree v2").unwrap();
        std::fs::write(&resolver, "resolver v1").unwrap();
        let changed = changed_regen_outputs(&files, &seen);
        let paths: Vec<&str> = changed.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec![tree.to_str().unwrap(), resolver.to_str().unwrap()]
        );
        assert!(changed.iter().all(|(_, t)| *t == "update"));

        // Same content written again: hashes match, no change detected.
        std::fs::write(&tree, "tree v2").unwrap();
        assert!(changed_regen_outputs(&files, &seen).is_empty());

        // A change the worker HAS seen (recorded above) never re-pushes, and a
        // change landing between runs (someone else's write) is caught on the
        // next pass.
        std::fs::write(&tree, "tree v3").unwrap();
        let changed = changed_regen_outputs(&files, &seen);
        assert_eq!(changed.len(), 1);
        assert!(changed[0].0.ends_with("routeTree.gen.ts"));
    }

    // Vite's loadEnv rule for the Start scripts: `.env.<mode>` vars with any
    // configured envPrefix (not just VITE_) pass, unprefixed ones never do.
    #[test]
    fn start_script_env_carries_every_dotenv_var() {
        let root = tmp("script-env");
        std::fs::write(
            root.join("oj.config.json"),
            r#"{ "envPrefix": ["VITE_", "APP_"] }"#,
        )
        .unwrap();
        std::fs::write(root.join(".env.staging"), "VITE_X=1\nAPP_Y=2\nSECRET_Z=3\n").unwrap();
        let vars = start_script_env(&root, None, "serve", "staging").unwrap();
        let get = |k: &str| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("VITE_X").as_deref(), Some("1"));
        assert_eq!(get("APP_Y").as_deref(), Some("2"));
        // Server code reads unprefixed secrets: envPrefix only gates what
        // reaches `import.meta.env` on the client.
        assert_eq!(get("SECRET_Z").as_deref(), Some("3"));

        let plain = tmp("script-env-plain");
        std::fs::write(plain.join(".env"), "VITE_X=1\nDATABASE_URL=postgres://x\n").unwrap();
        let vars = start_script_env(&plain, None, "serve", "development").unwrap();
        let names: Vec<&str> = vars.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["DATABASE_URL", "VITE_X"]);
    }

    // The static Cloudflare hint gates skipping the boot prewarm: true only
    // when the config file names @cloudflare/vite-plugin, so every other app
    // keeps the current boot path.
    #[test]
    fn cloudflare_hint_reads_the_config_file() {
        let root = tmp("cf-hint");
        assert!(!config_mentions_cloudflare_plugin(&root, &None));
        std::fs::write(
            root.join("vite.config.ts"),
            "import { cloudflare } from \"@cloudflare/vite-plugin\";\nexport default {};\n",
        )
        .unwrap();
        assert!(config_mentions_cloudflare_plugin(&root, &None));
        std::fs::write(root.join("other.config.ts"), "export default {};\n").unwrap();
        assert!(!config_mentions_cloudflare_plugin(
            &root,
            &Some(root.join("other.config.ts"))
        ));
    }

    // The live-reload tail goes onto html responses only, and never onto a
    // compressed body (appending plain text would corrupt the encoding).
    #[test]
    fn reload_client_injection_gates_on_html_and_encoding() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let body_of = |resp: Response| {
            rt.block_on(async {
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                String::from_utf8_lossy(&bytes).into_owned()
            })
        };
        let resp = |ct: &str, enc: Option<&str>| {
            let mut b = Response::builder().header(header::CONTENT_TYPE, ct);
            if let Some(e) = enc {
                b = b.header(header::CONTENT_ENCODING, e);
            }
            b.body(axum::body::Body::from("<html></html>")).unwrap()
        };
        // Under the dev `base`, as Vite's urls are.
        let tag = reload_client("/app", "1f-3", None, false);
        assert!(
            tag.contains("src=\"/app/@oj-start/live-reload.js?g=1f-3\""),
            "{tag}"
        );
        assert!(!tag.contains("nonce"), "{tag}");
        // With the hot changes it has: the query's `&` escaped in the attribute.
        let hot = reload_client("/app", "1f-3&h=7", None, false);
        assert!(
            hot.contains("src=\"/app/@oj-start/live-reload.js?g=1f-3&amp;h=7\""),
            "{hot}"
        );
        // A worker-rendered document: marked, so the page's own dev client
        // keeps its socket (page-client.js, client.js and live-reload.js read it).
        let page = reload_client("/app", "1f-3", None, true);
        assert!(
            page.contains("live-reload.js?g=1f-3\" data-oj-hmr=\"page\"></script>"),
            "{page}"
        );
        assert!(!tag.contains("data-oj-hmr"), "{tag}");
        let inject = |r| body_of(inject_reload_client(r, "/app", "1f-3", None, false));
        assert!(inject(resp("text/html", None)).contains(&tag));
        assert!(!inject(resp("text/html", Some("gzip"))).contains(&tag));
        assert!(inject(resp("text/html", Some("identity"))).contains(&tag));
        assert!(!inject(resp("text/javascript", None)).contains(&tag));
    }

    // The live-reload tag takes the document's CSP nonce: the one the
    // document's own script tags carry, found while the body streams (a tag
    // split across chunks included), else `html.cspNonce`; a document whose
    // tags have none gets a tag without one.
    #[test]
    fn reload_client_tag_carries_the_documents_nonce() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let body_of = |resp: Response| {
            rt.block_on(async {
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                String::from_utf8_lossy(&bytes).into_owned()
            })
        };
        let streamed = |chunks: &[&str]| {
            let chunks: Vec<Result<axum::body::Bytes, axum::Error>> = chunks
                .iter()
                .map(|c| Ok(axum::body::Bytes::from(c.to_string())))
                .collect();
            Response::builder()
                .header(header::CONTENT_TYPE, "text/html")
                .body(axum::body::Body::from_stream(tokio_stream::iter(chunks)))
                .unwrap()
        };
        let tail = |html: &str| html[html.rfind("<script").unwrap()..].to_string();
        let inject = |chunks: &[&str], config: Option<&str>| {
            tail(&body_of(inject_reload_client(
                streamed(chunks),
                "",
                "1f-3",
                config,
                false,
            )))
        };
        // Start's `<Scripts>` writes the router's nonce double-quoted; its
        // `injectScript` writes it single-quoted.
        let page = [
            "<html><head><link rel=\"modulepreload\" href=\"/a.js\" nonce=\"n1\"></head>",
            "<body><script nonce=\"n1\" type=\"module\" src=\"/a.js\"></script></body></html>",
        ];
        assert!(inject(&page, None).contains(" nonce=\"n1\""));
        let single = ["<html><body><script nonce='n2'>x()</script></body></html>"];
        assert!(inject(&single, None).contains(" nonce=\"n2\""));
        // A tag the stream splits inside its name, and one split inside its
        // attributes, each as the chunks come.
        let split_name = [
            "<html><body><scr",
            "ipt nonce=\"n3\">x()</script></body></html>",
        ];
        assert!(
            inject(&split_name, None).contains(" nonce=\"n3\""),
            "{split_name:?}"
        );
        let split_attrs = [
            "<html><body><script type=\"module\" non",
            "ce=\"n4\" src=\"/a.js\"></script></body></html>",
        ];
        assert!(
            inject(&split_attrs, None).contains(" nonce=\"n4\""),
            "{split_attrs:?}"
        );
        // A `<script` inside text, with no `>` for a while, is no tag; a
        // document whose scripts carry no nonce gets a tag without one.
        let none = [
            "<html><body><script src=\"/a.js\"></script><p>a < b</p>",
            "</body></html>",
        ];
        assert!(!inject(&none, None).contains("nonce"), "{none:?}");
        // The document's nonce wins over the config's: the document's tags
        // name the nonce this request's policy accepts, the config's is a
        // static value for the tags Vite injects into a page. The config's
        // stands in when the document's tags carry none.
        let both = inject(&page, Some("cfg"));
        assert!(both.contains(" nonce=\"n1\""), "{both}");
        assert!(!both.contains("cfg"), "{both}");
        let configured = inject(&none, Some("cfg"));
        assert!(configured.contains(" nonce=\"cfg\""), "{configured}");
        // A `>` inside a quoted attribute value is the value's, not the
        // tag's end: the nonce after it is still read, whichever quote, and
        // when the stream splits the tag inside that value.
        let quoted =
            ["<html><body><script data-when=\"a>b\" nonce=\"n5\">x()</script></body></html>"];
        assert!(
            inject(&quoted, None).contains(" nonce=\"n5\""),
            "{quoted:?}"
        );
        let single_quoted =
            ["<html><body><script data-when='a>\"b' nonce='n6'>x()</script></body></html>"];
        assert!(
            inject(&single_quoted, None).contains(" nonce=\"n6\""),
            "{single_quoted:?}"
        );
        let split_value = [
            "<html><body><script data-when=\"a>",
            "b\" nonce=\"n7\">x()</script></body></html>",
        ];
        assert!(
            inject(&split_value, None).contains(" nonce=\"n7\""),
            "{split_value:?}"
        );
        // Tags and stray `<` before the script, and a chunk that ends on a
        // bare `<`, are passed over.
        let busy = [
            "<html><head><style>a<b{}</style><scripts></scripts></head><body><p>1 < 2 <",
            "b>x</b></p><script nonce=\"n8\">x()</script></body></html>",
        ];
        assert!(inject(&busy, None).contains(" nonce=\"n8\""), "{busy:?}");
        assert_eq!(script_open(b"<p><a><script>", 0), Some(6));
        assert_eq!(script_open(b"<p><a><script>", 7), None);
        assert_eq!(script_open(b"<scripts><ScRiPt ", 0), Some(9));
        assert_eq!(script_open(b"text <scr", 0), None);
        assert_eq!(tag_end(b"<script a=\"x>y\" b='z>'>rest>"), Some(22));
        assert_eq!(tag_end(b"<script a=\"x>y"), None);
        // The tag's name in any case; another tag starting with the name is
        // no script.
        let mut scan = ScriptNonceScan::default();
        scan.feed(b"<SCRIPT NONCE=\"up\">");
        assert_eq!(scan.nonce(), Some("up"));
        let mut scan = ScriptNonceScan::default();
        scan.feed(b"<scripts nonce=\"no\">");
        assert_eq!(scan.nonce(), None);
        // A tag split across chunks is read whole once the next chunk closes
        // it, after chunks that left nothing open.
        let mut scan = ScriptNonceScan::default();
        scan.feed(b"<html><body><p>x</p>");
        scan.feed(b"<script type=\"module\" non");
        assert_eq!(scan.nonce(), None);
        scan.feed(b"ce=\"split\" src=\"/a.js\"></script>");
        assert_eq!(scan.nonce(), Some("split"));
        let mut scan = ScriptNonceScan::default();
        scan.feed(b"<p>1</p>");
        scan.feed(b"<script nonce='later'></script>");
        assert_eq!(scan.nonce(), Some("later"));
    }

    // Vite's NODE_ENV rule for the dev server: the shell wins (so
    // `NODE_ENV=production oj dev` is PROD), else `.env[.mode]` from `envDir`
    // may only pick development, else development.
    #[test]
    fn script_env_node_env_shell_wins_then_env_files() {
        let node_env = |env: &oj_env::Env, root: &Path, mode: &str| -> String {
            let inputs = script_inputs(env, root, None, "serve", mode).unwrap();
            let vars = script_vars(env, root, &inputs.app_env);
            vars.into_iter()
                .find(|(k, _)| k == "NODE_ENV")
                .map(|(_, v)| v)
                .unwrap()
        };
        let silent = oj_env::Env::from_vars([("NODE_ENV", "")]);
        let root = tmp("node-env");
        assert_eq!(node_env(&silent, &root, "development"), "development");
        std::fs::write(root.join(".env.staging"), "NODE_ENV=development\n").unwrap();
        assert_eq!(node_env(&silent, &root, "staging"), "development");
        std::fs::write(root.join(".env.prodlike"), "NODE_ENV=production\n").unwrap();
        // Only development is honored from a .env file (Vite warns and ignores).
        assert_eq!(node_env(&silent, &root, "prodlike"), "development");
        let shell = oj_env::Env::from_vars([("NODE_ENV", "production")]);
        assert_eq!(node_env(&shell, &root, "staging"), "production");
        // The files come from `envDir`, like every other `.env` read.
        let with_dir = tmp("node-env-dir");
        std::fs::create_dir_all(with_dir.join("env")).unwrap();
        std::fs::write(with_dir.join("oj.config.json"), r#"{"envDir":"env"}"#).unwrap();
        std::fs::write(with_dir.join("env/.env.staging"), "NODE_ENV=development\n").unwrap();
        let prod_default = oj_env::Env::from_vars([("NODE_ENV", "")]);
        assert_eq!(node_env(&prod_default, &with_dir, "staging"), "development");
    }

    // A `.env` value reaches the scripts only when the shell lacks the key.
    #[test]
    fn dotenv_process_vars_skip_keys_the_shell_sets() {
        let root = tmp("dotenv-shell");
        std::fs::write(root.join(".env"), "VITE_A=file\nVITE_B=file\nOTHER=x\n").unwrap();
        let env = oj_env::Env::from_vars([("VITE_B", "shell")]);
        let app_env = oj_env::AppEnv::resolve(
            &env,
            &root,
            "development",
            vec!["VITE_".into()],
            "development",
        );
        let vars = crate::start_bundle::dotenv_process_vars(&env, &app_env);
        assert_eq!(
            vars,
            vec![
                ("OTHER".to_string(), "x".to_string()),
                ("VITE_A".to_string(), "file".to_string()),
            ]
        );
    }

    #[test]
    fn app_uses_tailwind_detects_postcss_vite_and_bare() {
        let base = tmp("tw");
        let cases = [
            (r#"{"devDependencies":{"@tailwindcss/postcss":"4"}}"#, true),
            (r#"{"devDependencies":{"@tailwindcss/vite":"4"}}"#, true),
            (r#"{"dependencies":{"tailwindcss":"3"}}"#, true),
            (r#"{"dependencies":{"react":"19"}}"#, false),
        ];
        for (i, (pkg, expected)) in cases.iter().enumerate() {
            let app = base.join(format!("app{i}"));
            std::fs::create_dir_all(&app).unwrap();
            std::fs::write(app.join("package.json"), pkg).unwrap();
            assert_eq!(app_uses_tailwind(&app), *expected, "case {i}: {pkg}");
        }
    }

    // Buffered request bodies are bounded, and a read failure surfaces as a
    // request failure: an aborted upload can never reach an action handler as
    // an EMPTY body, and a body past the cap is refused naming the knob.
    #[tokio::test]
    async fn body_reads_cap_at_the_knob_and_fail_on_stream_errors() {
        // Under the cap: buffered whole; empty stays None (the engine's shape).
        let body = axum::body::Body::from(vec![7u8; 1024]);
        assert_eq!(
            read_body_capped(body, 4096).await.unwrap().unwrap().len(),
            1024
        );
        assert!(read_body_capped(axum::body::Body::empty(), 4096)
            .await
            .unwrap()
            .is_none());

        // Past the cap: 413, and the message names OJ_START_MAX_BODY.
        let resp = read_body_capped(axum::body::Body::from(vec![7u8; 5000]), 4096)
            .await
            .expect_err("an oversized body is refused");
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&bytes).contains("OJ_START_MAX_BODY"),
            "the 413 names the knob"
        );

        // A mid-stream error (client abort) is a 400, never an empty body.
        let broken = axum::body::Body::from_stream(tokio_stream::iter(vec![
            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"partial")),
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "client went away",
            )),
        ]));
        let resp = read_body_capped(broken, 4096)
            .await
            .expect_err("a read failure is a response, not an empty body");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn document_url_rewrites_index_html_to_directory() {
        assert_eq!(document_url("/"), "/");
        assert_eq!(document_url("/index.html"), "/");
        assert_eq!(document_url("/guides/index.html"), "/guides/");
        assert_eq!(document_url("/a/b/index.html"), "/a/b/");
        assert_eq!(document_url("/index.html?tab=1"), "/?tab=1");
        assert_eq!(document_url("/a/index.html?x=y&z=1"), "/a/?x=y&z=1");
        assert_eq!(document_url("/about"), "/about");
        assert_eq!(document_url("/guides/foo"), "/guides/foo");
        assert_eq!(document_url("/notindex.html"), "/notindex.html");
    }

    /// The id route serves only what a plugin serves: a `\0` id or a path
    /// with no file behind it, never a file on disk (inside the workspace or
    /// not) nor a relative id.
    #[test]
    fn the_id_route_serves_only_plugin_served_sheets() {
        let dir = std::env::temp_dir().join(format!("oj-id-route-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("secret.css");
        std::fs::write(&file, ".x{}").unwrap();
        assert_eq!(
            served_sheet_id("__x00__virtual:theme.css").as_deref(),
            Some("\0virtual:theme.css")
        );
        assert_eq!(served_sheet_id("/__uno.css").as_deref(), Some("/__uno.css"));
        assert_eq!(served_sheet_id(&file.display().to_string()[1..]), None);
        assert_eq!(served_sheet_id(&file.display().to_string()), None);
        assert_eq!(served_sheet_id("..%2Fsecret.css"), None);
        assert_eq!(served_sheet_id("__x00__virtual:data.js"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // While the bundle does not build, an import of the module the error is
    // about rejects with it; one of another module does not.
    #[test]
    fn a_build_error_is_told_to_be_about_the_module_asked_for() {
        let err = serde_json::json!({
            "message": "Unterminated string",
            "id": "/app/src/lib/note.ts",
            "loc": { "file": "/app/src/lib/note.ts", "line": 1, "column": 21 },
        });
        assert!(names_module(&err, "/app/src/lib/note.ts?rolldown-lazy=1"));
        assert!(!names_module(
            &err,
            "/app/src/routes/about.tsx?tsr-split=component?rolldown-lazy=1"
        ));
        assert!(!names_module(&err, "/app/src/lib/note.ts"));
        // By its file alone, and through a query on either side.
        let by_loc =
            serde_json::json!({ "message": "x", "loc": { "file": "/app/src/routes/about.tsx" } });
        assert!(names_module(
            &by_loc,
            "/app/src/routes/about.tsx?tsr-split=component?rolldown-lazy=1"
        ));
        assert!(!names_module(
            &serde_json::json!({ "message": "x" }),
            "/app/a.ts?rolldown-lazy=1"
        ));
    }

    #[test]
    fn a_build_error_names_its_module_in_its_message_when_nowhere_else() {
        let err = serde_json::json!({
            "message": "plugin transform failed for /app/src/lib/note.ts:\n Unterminated string"
        });
        assert!(names_module(&err, "/app/src/lib/note.ts?rolldown-lazy=1"));
        assert!(!names_module(&err, "/app/src/lib/other.ts?rolldown-lazy=1"));
        // A file whose path only starts with the module's is another file.
        let longer = serde_json::json!({
            "message": "plugin transform failed for /app/src/lib/note.tsx:\nError: Unterminated string",
        });
        assert!(!names_module(
            &longer,
            "/app/src/lib/note.ts?rolldown-lazy=1"
        ));
        assert!(names_module(
            &longer,
            "/app/src/lib/note.tsx?rolldown-lazy=1"
        ));
    }

    #[test]
    fn the_bundles_own_error_frame_says_so() {
        let frame: serde_json::Value = serde_json::from_str(&build_error_frame(
            r#"{"type":"error","err":{"message":"boom"}}"#.to_string(),
        ))
        .unwrap();
        assert_eq!(frame["build"], true);
        assert_eq!(frame["type"], "error");
        assert_eq!(frame["err"]["message"], "boom");
    }

    #[test]
    fn only_files_among_the_engines_changed_ids_are_held() {
        let reported: Vec<String> = [
            "/app/src/a.tsx",
            "*",
            "/app/src/b.ts?rolldown-lazy=1",
            "/app/src/routes/c.tsx?tsr-split=component",
            "\0virtual:x",
            "src/relative.ts",
            "/app/src/routeTree.gen.ts",
        ]
        .map(String::from)
        .to_vec();
        let tree = Path::new("/app/src/routeTree.gen.ts");
        assert_eq!(
            changed_files(&reported, tree),
            [PathBuf::from("/app/src/a.tsx")]
        );
        // The tree under the name the app gave it: filtered by its path.
        let tree = Path::new("/app/src/tree.gen.ts");
        let reported = ["/app/src/a.tsx", "/app/src/tree.gen.ts"].map(String::from);
        assert_eq!(
            changed_files(&reported, tree),
            [PathBuf::from("/app/src/a.tsx")]
        );
    }

    // The modules a lazy chunk carries are the first `localCount` ids of its
    // `registerGraph` prelude; the rest are modules it only refers to.
    #[test]
    fn the_held_modules_a_lazy_chunk_carries_are_told_from_those_it_refers_to() {
        let root = Path::new("/app");
        let chunk = |local: usize| {
            format!(
                "__rolldown_runtime__.registerGraph({{ids:[\"src/routes/about.tsx?tsr-split=component\",\"src/lib/event.ts\"],localCount:{local},edges:[[1],[]],stamps:{{}}}});\n//#region src/routes/about.tsx"
            )
        };
        let about = [PathBuf::from("/app/src/routes/about.tsx")];
        let event = [PathBuf::from("/app/src/lib/event.ts")];
        let both = [about[0].clone(), event[0].clone()];
        let held = |code: &str, pending: &[PathBuf]| held_modules(code, root, pending);
        assert_eq!(
            held(&chunk(1), &about).unwrap(),
            ["src/routes/about.tsx?tsr-split=component"]
        );
        assert!(held(&chunk(1), &event).unwrap().is_empty());
        assert_eq!(held(&chunk(2), &event).unwrap(), ["src/lib/event.ts"]);
        assert_eq!(held(&chunk(2), &both).unwrap().len(), 2);
        assert!(held(&chunk(2), &[]).unwrap().is_empty());
        // Factories without the list: held, not let through.
        assert!(held(
            "__rolldown_runtime__.registerFactory(\"src/routes/about.tsx\", () => {});",
            &event
        )
        .is_none());
        // A restored chunk imported by name carries nothing compiled now.
        assert!(held("import \"../about-abc.js\";\nexport {};\n", &about)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn percent_decode_handles_escapes_and_partials() {
        assert_eq!(percent_decode("/plain/path.css"), "/plain/path.css");
        assert_eq!(percent_decode("/a%20b"), "/a b");
        assert_eq!(percent_decode("%2Fx"), "/x");
        assert_eq!(percent_decode("%41%42"), "AB");
        assert_eq!(percent_decode("a%"), "a%");
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("a%zz"), "a%zz");
    }

    #[test]
    fn public_file_path_is_the_exact_decoded_path_in_the_dir() {
        let public = Path::new("/app/public");
        let at =
            |path: &str, query: Option<&str>| public_file_path(public, path, query, &Method::GET);
        assert_eq!(
            at("/hub/index.html", None),
            Some(PathBuf::from("/app/public/hub/index.html"))
        );
        assert_eq!(
            at("/with%20space.txt", None),
            Some(PathBuf::from("/app/public/with space.txt"))
        );
        assert_eq!(
            at("/noext", Some("v=1")),
            Some(PathBuf::from("/app/public/noext"))
        );
        // No directory index and nothing for the root: Vite's public
        // middleware serves files only.
        assert_eq!(at("/hub/", None), None);
        assert_eq!(at("/", None), None);
        // The module requests the transform pipeline owns.
        assert_eq!(at("/logo.svg", Some("url")), None);
        assert_eq!(at("/logo.svg", Some("import")), None);
        assert_eq!(at("/logo.svg", Some("v=1&url")), None);
        // oj's own urls and a path that tries to leave the dir.
        assert_eq!(at("/@oj-start/x.js", None), None);
        assert_eq!(at("/@fs/etc/passwd", None), None);
        // Any other `/@` path is a file name like another (Vite's
        // isInternalRequest names only its own prefixes).
        assert_eq!(
            at("/@someone.png", None),
            Some(PathBuf::from("/app/public/@someone.png"))
        );
        assert_eq!(at("/../package.json", None), None);
        assert_eq!(at("/a/%2e%2e/package.json", None), None);
        assert_eq!(at("//etc/passwd", None), None);
        assert_eq!(at("/a/./b.txt", None), None);
        assert_eq!(at("/a\\..\\b.txt", None), None);
        // Vite's importQueryRE takes `import=` too; `urlRE` only the bare flag.
        assert_eq!(at("/logo.svg", Some("import=")), None);
        assert_eq!(
            at("/logo.svg", Some("url=1")),
            Some(PathBuf::from("/app/public/logo.svg"))
        );
        // decodeURI leaves the reserved characters' escapes as written: an
        // encoded separator is part of a name, never a separator.
        assert_eq!(
            at("/a%2Fb.txt", None),
            Some(PathBuf::from("/app/public/a%2Fb.txt"))
        );
        assert_eq!(
            at("/caf%C3%A9.txt", None),
            Some(PathBuf::from("/app/public/café.txt"))
        );
        // What decodeURI throws on stays as written.
        assert_eq!(
            at("/100%.txt", None),
            Some(PathBuf::from("/app/public/100%.txt"))
        );
        assert_eq!(
            at("/bad%FFutf8.txt", None),
            Some(PathBuf::from("/app/public/bad%FFutf8.txt"))
        );
        assert_eq!(
            public_file_path(public, "/a.txt", None, &Method::POST),
            None
        );
        assert_eq!(
            public_file_path(public, "/a.txt", None, &Method::HEAD),
            Some(PathBuf::from("/app/public/a.txt"))
        );
    }

    #[test]
    fn decode_uri_is_javascripts() {
        assert_eq!(
            decode_uri("/with%20space.txt").as_deref(),
            Some("/with space.txt")
        );
        assert_eq!(decode_uri("/%E2%9C%93").as_deref(), Some("/✓"));
        // decodeURI("%2F%3F%23%26%3D%2B%24%2C%3B%3A%40") is its input.
        let reserved = "%2F%3F%23%26%3D%2B%24%2C%3B%3A%40";
        assert_eq!(decode_uri(reserved).as_deref(), Some(reserved));
        // URIError: malformed escapes and bytes that are not UTF-8.
        assert_eq!(decode_uri("%"), None);
        assert_eq!(decode_uri("a%2"), None);
        assert_eq!(decode_uri("a%zz"), None);
        assert_eq!(decode_uri("%FF"), None);
        assert_eq!(decode_uri("%C3"), None);
    }

    // Vite matches a url against the names in the public dir, so one that
    // differs only in case is no public file, whatever the file system opens.
    #[tokio::test]
    async fn a_public_file_is_named_as_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let public = dir.path().join("public");
        std::fs::create_dir_all(public.join("Hub")).unwrap();
        std::fs::write(public.join("Hub/Index.html"), "x").unwrap();
        assert!(named_as_written(&public, &public.join("Hub/Index.html")).await);
        // Only where the file system is case-insensitive does the other
        // spelling exist at all; there it is refused.
        let other = public.join("hub/index.html");
        if other.exists() {
            assert!(!named_as_written(&public, &other).await);
        }
        // A symlink names another file: the one asked for.
        #[cfg(unix)]
        {
            std::fs::write(dir.path().join("outside.txt"), "y").unwrap();
            std::os::unix::fs::symlink(dir.path().join("outside.txt"), public.join("link.txt"))
                .unwrap();
            std::os::unix::fs::symlink(public.join("Hub/Index.html"), public.join("alias.html"))
                .unwrap();
            assert!(named_as_written(&public, &public.join("link.txt")).await);
            assert!(named_as_written(&public, &public.join("alias.html")).await);
        }
    }

    #[test]
    fn asset_mime_maps_types() {
        assert_eq!(asset_mime("css"), "text/css; charset=utf-8");
        assert_eq!(asset_mime("js"), "text/javascript");
        assert_eq!(asset_mime("svg"), "image/svg+xml");
        assert_eq!(asset_mime("webp"), "image/webp");
        assert_eq!(asset_mime("woff2"), "font/woff2");
        assert_eq!(asset_mime("json"), "application/json");
        // The shared table answers for the other known asset types.
        assert_eq!(asset_mime("mp3"), "audio/mpeg");
        assert_eq!(asset_mime("pdf"), "application/pdf");
        assert_eq!(asset_mime("weirdext"), "application/octet-stream");
    }

    #[test]
    fn workspace_root_finds_farthest_node_modules() {
        let base = tmp("ws");
        std::fs::create_dir_all(base.join("node_modules")).unwrap();
        std::fs::create_dir_all(base.join("web").join("src")).unwrap();
        std::fs::create_dir_all(base.join("web").join("node_modules")).unwrap();
        assert_eq!(workspace_root(&base.join("web")), base);
    }

    #[test]
    fn workspace_root_defaults_to_app_without_ancestor_modules() {
        let base = tmp("ws2");
        let app = base.join("solo");
        std::fs::create_dir_all(&app).unwrap();
        assert_eq!(workspace_root(&app), app);
    }

    #[test]
    fn app_uses_tailwind_reads_package_json() {
        let base = tmp("tw-pkg");
        std::fs::write(
            base.join("package.json"),
            r#"{"devDependencies":{"@tailwindcss/postcss":"4"}}"#,
        )
        .unwrap();
        assert!(app_uses_tailwind(&base));
        std::fs::write(
            base.join("package.json"),
            r#"{"dependencies":{"react":"19"}}"#,
        )
        .unwrap();
        assert!(!app_uses_tailwind(&base));
        let none = tmp("tw-none");
        assert!(!app_uses_tailwind(&none));
    }

    #[test]
    fn oj_routes_classify_past_the_base_and_proxies_on_the_raw_path() {
        assert_eq!(strip_base("/app", "/app/@oj-start/hmr"), "/@oj-start/hmr");
        assert_eq!(strip_base("/app", "/application"), "/application");
        assert_eq!(strip_base("", "/@oj-start/hmr"), "/@oj-start/hmr");
        let get = Method::GET;
        let no_proxy: Vec<String> = vec![];
        let h = header::HeaderMap::new();
        assert!(matches!(
            classify_path("/@id/x", "/app/@id/x", &get, &h, &no_proxy),
            Route::Pass
        ));
        assert!(matches!(
            classify_path("/about", "/app/about", &get, &h, &no_proxy),
            Route::Document
        ));
        // Vite's proxy matches the url as sent, ahead of the base middleware.
        let proxy = vec!["/api".to_string()];
        assert!(matches!(
            classify_path("/api/x", "/app/api/x", &get, &h, &proxy),
            Route::Document
        ));
        assert!(matches!(
            classify_path("/api/x", "/api/x", &get, &h, &proxy),
            Route::Pass
        ));
    }

    #[test]
    fn classify_documents_vs_passes() {
        let no_proxy: Vec<String> = vec![];
        assert!(matches!(
            classify(&req("GET", "/"), &no_proxy),
            Route::Document
        ));
        assert!(matches!(
            classify(&req("GET", "/about"), &no_proxy),
            Route::Document
        ));
        assert!(matches!(
            classify(&req("GET", "/index.html"), &no_proxy),
            Route::Document
        ));
        assert!(matches!(
            classify(&req("GET", "/guides/index.html"), &no_proxy),
            Route::Document
        ));
        // A dotted GET is served statically when a file/module owns it and
        // otherwise reaches the SSR handler (server routes, dotted params).
        assert!(matches!(
            classify(&req("GET", "/main.js"), &no_proxy),
            Route::StaticOrDocument
        ));
        assert!(matches!(
            classify(&req("GET", "/styles.css"), &no_proxy),
            Route::StaticOrDocument
        ));
        assert!(matches!(
            classify(&req("GET", "/robots.txt"), &no_proxy),
            Route::StaticOrDocument
        ));
        assert!(matches!(
            classify(&req("GET", "/users/john.doe"), &no_proxy),
            Route::StaticOrDocument
        ));
        assert!(matches!(
            classify(&req("GET", "/api/v1.2/x"), &["/api".to_string()]),
            Route::Pass
        ));
        assert!(matches!(
            classify(&req("GET", "/@oj-start/hmr"), &no_proxy),
            Route::Pass
        ));
        // `/__` is not reserved (Vite reserves no such prefix): an app route
        // or plugin page there is a document; only oj's own endpoints pass.
        assert!(matches!(
            classify(&req("GET", "/__health"), &no_proxy),
            Route::Document
        ));
        assert!(matches!(
            classify(&req("GET", "/__component/preview/Badge"), &no_proxy),
            Route::Document
        ));
        // Nor any `/@` path but oj's own urls: a route param (`/@someone`)
        // is a document, a dotted one may be a file first.
        for path in ["/@someone", "/@someone/posts", "/%40someone"] {
            assert_eq!(classify(&req("GET", path), &no_proxy), Route::Document);
        }
        assert_eq!(
            classify(&req("GET", "/@someone.png"), &no_proxy),
            Route::StaticOrDocument
        );
        assert_eq!(classify(&req("POST", "/@someone"), &no_proxy), Route::Api);
        // oj's own `/@` urls are tried first; a page request reaches SSR on a
        // miss (`/@id/posts`, `/@oj/posts`), a module request keeps oj's answer.
        let html = |path: &str| {
            let mut r = req("GET", path);
            r.headers_mut()
                .insert("accept", "text/html".parse().unwrap());
            classify(&r, &no_proxy)
        };
        for path in [
            "/@react-refresh",
            "/@fs/app/src/a.ts",
            "/@id/virtual:x",
            "/@id/posts",
            "/@oj/client.js",
            "/@oj/posts",
            crate::start_routes::PATH,
            crate::start_hot::PATCH_PREFIX,
            crate::start_bundle::assets::DEV_ID_BASE,
        ] {
            assert_eq!(html(path), Route::StaticOrDocument, "{path}");
            assert_eq!(
                classify(&req("GET", path), &no_proxy),
                Route::Pass,
                "{path}"
            );
        }
        assert_eq!(
            classify(&req("HEAD", "/@oj/client.js"), &no_proxy),
            Route::Pass
        );
        let mut head = req("HEAD", "/@id/posts");
        head.headers_mut()
            .insert("accept", "text/html".parse().unwrap());
        assert_eq!(classify(&head, &no_proxy), Route::StaticOrDocument);
        // A page navigation to one of Vite's urls is a document (Vite's
        // transform middleware skips `documentFetchDests`); oj's own
        // endpoints and `/@fs/` files are still tried first.
        let page = |path: &str| {
            let mut r = req("GET", path);
            r.headers_mut()
                .insert("sec-fetch-dest", "document".parse().unwrap());
            classify(&r, &no_proxy)
        };
        assert_eq!(page("/@id/posts"), Route::Document);
        assert_eq!(page("/@vite/client"), Route::Document);
        assert_eq!(page("/@react-refresh"), Route::Document);
        assert_eq!(page("/@oj/client.js"), Route::StaticOrDocument);
        assert_eq!(page("/@oj/diagnostics"), Route::StaticOrDocument);
        assert_eq!(page("/@fs/etc/passwd"), Route::StaticOrDocument);
        assert!(matches!(
            classify(&req("GET", "/__hmr_gate"), &no_proxy),
            Route::Pass
        ));
        assert!(matches!(
            classify(&req("POST", "/__hmr_flush"), &no_proxy),
            Route::Pass
        ));
        assert!(matches!(
            classify(&req("POST", "/api/auth/session-v2"), &no_proxy),
            Route::Api
        ));
        assert!(matches!(
            classify(&req("PUT", "/api/thing"), &no_proxy),
            Route::Api
        ));
        assert!(matches!(
            classify(&req("DELETE", "/api/thing"), &no_proxy),
            Route::Api
        ));
        // Dotted non-GETs are the app's (Vite hands every unowned request to
        // it): a POST to a dotted server route or a PUT to a dotted path.
        assert!(matches!(
            classify(&req("POST", "/main.js"), &no_proxy),
            Route::Api
        ));
        assert!(matches!(
            classify(&req("POST", "/api/export.csv"), &no_proxy),
            Route::Api
        ));
        assert!(matches!(
            classify(&req("PUT", "/files/a.b"), &no_proxy),
            Route::Api
        ));
        let proxy = vec!["/api".to_string()];
        assert!(matches!(
            classify(&req("GET", "/api/users"), &proxy),
            Route::Pass
        ));
        assert!(matches!(
            classify(&req("POST", "/api/users"), &proxy),
            Route::Pass
        ));
    }

    // The state a failed generation is compared against covers every file
    // under the routes directory, as the generator reruns for any of them:
    // a `.jsx` route, a file that is no route at all, one added, one gone.
    #[test]
    fn virtual_config_files_are_named_as_the_generator_names_them() {
        for name in [
            "__virtual.ts",
            "__virtual.js",
            "__virtual.mts",
            "__virtual.mjs",
            "__virtual.cts",
            "__virtual.cjs",
            "x__virtual.ts",
        ] {
            assert!(is_virtual_config_file(name), "{name}");
        }
        for name in [
            "__virtual.tsx",
            "__virtual.d.ts",
            "__virtual.ts.bak",
            "virtual.ts",
        ] {
            assert!(!is_virtual_config_file(name), "{name}");
        }
    }

    #[test]
    fn route_files_state_moves_with_any_file_under_the_routes_directory() {
        let root = tmp("routes-state");
        let routes = root.join("src").join("routes");
        std::fs::create_dir_all(routes.join("nested")).unwrap();
        std::fs::write(routes.join("index.tsx"), "one").unwrap();
        std::fs::write(routes.join("legacy.jsx"), "one").unwrap();
        std::fs::write(routes.join("nested").join("notes.md"), "one").unwrap();
        let before = route_files_state(&routes);
        assert_eq!(before.len(), 3);
        assert_eq!(route_files_state(&routes), before, "nothing changed");
        for (file, body) in [
            ("legacy.jsx", "longer"),
            ("nested/notes.md", "longer"),
            ("added.css", ""),
        ] {
            let path = routes.join(file);
            let was = std::fs::read(&path).ok();
            std::fs::write(&path, body).unwrap();
            assert_ne!(route_files_state(&routes), before, "{file} written");
            match was {
                Some(was) => std::fs::write(&path, was).unwrap(),
                None => std::fs::remove_file(&path).unwrap(),
            }
        }
        std::fs::remove_file(routes.join("index.tsx")).unwrap();
        assert_ne!(route_files_state(&routes), before, "index.tsx removed");
        assert!(route_files_state(&root.join("nowhere")).is_empty());
    }

    /// A dev tree whose last generation started from `routes` as it is now.
    fn tree_generated_from(routes: &Path, failed: bool) -> DevRouteTree {
        let dev = DevRouteTree::default();
        let mut status = dev.status.lock().unwrap();
        status.generated_from = Some((route_files_state(routes), failed));
        status.settled = true;
        drop(status);
        dev
    }

    fn save(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
        // A tick later than the last write, whatever the kernel's tick.
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(1))
            .unwrap();
    }

    // A tree made while a route file moved (a rebase took one away during the
    // crawl) is not cached and the worker knows: a route file moving since (the
    // file coming back) makes the tree again, a file of another kind does not,
    // and a settled tree is made again only for what always remade it.
    #[test]
    fn an_unsettled_route_tree_is_made_again_once_a_route_file_moves() {
        let root = tmp("routes-unsettled");
        let routes = root.join("src").join("routes");
        std::fs::create_dir_all(&routes).unwrap();
        std::fs::write(routes.join("__root.tsx"), "root").unwrap();
        std::fs::write(routes.join("index.tsx"), "index").unwrap();
        std::fs::write(routes.join("notes.md"), "notes").unwrap();
        let dev = tree_generated_from(&routes, false);
        dev.status.lock().unwrap().settled = false;
        assert!(
            !dev.check(&route_files_state(&routes)).stale,
            "nothing moved"
        );
        save(&routes.join("notes.md"), "notes, longer");
        assert!(
            !dev.check(&route_files_state(&routes)).stale,
            "no route file moved"
        );
        save(&routes.join("index.tsx"), "index");
        let check = dev.check(&route_files_state(&routes));
        assert!(check.stale, "a route file moved under an unsettled tree");
        assert!(!check.routes_changed, "the route files are the same");

        let dev = tree_generated_from(&routes, false);
        save(&routes.join("index.tsx"), "index");
        assert!(
            !dev.check(&route_files_state(&routes)).stale,
            "a settled tree stands through a save"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn names(paths: &[PathBuf]) -> Vec<String> {
        let mut names: Vec<String> = paths
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_route_tree_is_stale_once_a_route_file_is_created_or_removed_since_its_generation() {
        let root = tmp("routes-stale");
        let routes = root.join("src").join("routes");
        std::fs::create_dir_all(&routes).unwrap();
        std::fs::write(routes.join("__root.tsx"), "root").unwrap();
        std::fs::write(routes.join("index.tsx"), "index").unwrap();
        std::fs::write(routes.join("notes.md"), "notes").unwrap();
        let dev = tree_generated_from(&routes, false);
        let (then, _) = dev.generated_from().unwrap();

        let now = route_files_state(&routes);
        assert!(!dev.check(&now).stale, "nothing moved");
        assert!(!dev.check(&now).routes_changed);
        assert!(routes_moved_since(&then, false, &now).is_empty());

        // A route created since, as one made while the server booted.
        std::fs::write(routes.join("extra.tsx"), "extra").unwrap();
        let now = route_files_state(&routes);
        assert!(dev.check(&now).stale, "a route was created");
        assert!(dev.check(&now).routes_changed);
        assert_eq!(
            names(&routes_moved_since(&then, false, &now)),
            ["extra.tsx"]
        );

        std::fs::remove_file(routes.join("extra.tsx")).unwrap();

        // An edit to a route is the shape's to decide, and a file that is no
        // route changes no tree the generator made.
        std::fs::write(routes.join("__root.tsx"), "root, longer").unwrap();
        std::fs::write(routes.join("notes.md"), "notes, longer").unwrap();
        std::fs::write(routes.join("styles.css"), "").unwrap();
        let now = route_files_state(&routes);
        assert!(!dev.check(&now).stale, "no route was created or removed");
        assert!(!dev.check(&now).routes_changed);
        // The saved route is the boot batch's, for its shape; the files that
        // are no routes are nobody's.
        assert_eq!(
            names(&routes_moved_since(&then, false, &now)),
            ["__root.tsx"]
        );
        // The shapes seeded at the worker's start are of the routes the
        // generation read: the saved one is read again, at its first batch.
        assert_eq!(
            names(
                &routes_as_generated(&then, &now)
                    .into_iter()
                    .collect::<Vec<_>>()
            ),
            ["index.tsx"]
        );

        // A route removed since.
        std::fs::remove_file(routes.join("index.tsx")).unwrap();
        let now = route_files_state(&routes);
        assert!(dev.check(&now).stale, "a route was removed");
        assert_eq!(
            names(&routes_moved_since(&then, false, &now)),
            ["__root.tsx", "index.tsx"]
        );

        // Before any generation, the tree is stale whatever the directory holds.
        let fresh = DevRouteTree::default();
        assert!(fresh.check(&now).stale);
        assert!(fresh.check(&now).routes_changed);
    }

    #[test]
    fn a_route_tree_that_failed_is_stale_once_anything_under_the_routes_directory_moved() {
        let root = tmp("routes-stale-failed");
        let routes = root.join("src").join("routes");
        std::fs::create_dir_all(&routes).unwrap();
        std::fs::write(routes.join("__root.tsx"), "root").unwrap();
        std::fs::write(routes.join("index.tsx"), "index").unwrap();
        std::fs::write(routes.join("notes.md"), "notes").unwrap();
        let dev = tree_generated_from(&routes, true);
        let (then, _) = dev.generated_from().unwrap();

        let now = route_files_state(&routes);
        assert!(
            !dev.check(&now).stale,
            "nothing moved since the failed generation"
        );

        // The fix to a route that failed changes no route file's name.
        std::fs::write(routes.join("index.tsx"), "index, fixed").unwrap();
        let now = route_files_state(&routes);
        assert!(dev.check(&now).stale, "a route was saved");
        assert!(
            !dev.check(&now).routes_changed,
            "the route files are the same"
        );
        assert_eq!(names(&routes_moved_since(&then, true, &now)), ["index.tsx"]);

        // The generator runs again for a change to any path under the
        // directory (a save keeps counting: its time moved, whatever it wrote).
        std::fs::write(routes.join("notes.md"), "notes, longer").unwrap();
        let now = route_files_state(&routes);
        assert!(
            dev.check(&now).stale,
            "a file under the directory was saved"
        );
        assert_eq!(
            names(&routes_moved_since(&then, true, &now)),
            ["index.tsx", "notes.md"]
        );

        // Created and removed files both count, as after a tree that was made.
        std::fs::write(routes.join("extra.tsx"), "extra").unwrap();
        std::fs::remove_file(routes.join("__root.tsx")).unwrap();
        let now = route_files_state(&routes);
        assert_eq!(
            names(&routes_moved_since(&then, true, &now)),
            ["__root.tsx", "extra.tsx", "index.tsx", "notes.md"]
        );
    }

    #[test]
    fn list_route_files_collects_route_extensions_recursively() {
        let root = tmp("routes");
        let routes = root.join("src").join("routes");
        std::fs::create_dir_all(routes.join("nested")).unwrap();
        std::fs::write(routes.join("index.tsx"), "").unwrap();
        std::fs::write(routes.join("about.ts"), "").unwrap();
        std::fs::write(routes.join("legacy.jsx"), "").unwrap();
        std::fs::write(routes.join("plain.js"), "").unwrap();
        std::fs::write(routes.join("styles.css"), "").unwrap();
        std::fs::write(routes.join("data.json"), "").unwrap();
        std::fs::write(routes.join("nested").join("deep.tsx"), "").unwrap();
        let found = list_route_files(&routes);
        let names: Vec<String> = found
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        assert_eq!(
            found.len(),
            5,
            "the generator's route extensions: {names:?}"
        );
        assert!(names.contains(&"legacy.jsx".to_string()));
        assert!(names.contains(&"plain.js".to_string()));
        assert!(names.contains(&"index.tsx".to_string()));
        assert!(names.contains(&"about.ts".to_string()));
        assert!(
            names.contains(&"deep.tsx".to_string()),
            "recursion into subdirs: {names:?}"
        );
        assert!(!names
            .iter()
            .any(|n| n.ends_with(".css") || n.ends_with(".json")));
    }

    /// An app whose server functions are finished on a builder another
    /// module exports, imported through a tsconfig `paths` alias: the file
    /// declaring them never names `createServerFn`.
    fn aliased_builder_app(label: &str) -> (PathBuf, PathBuf) {
        let root = tmp(label);
        let cache = root.join(".oj-cache");
        std::fs::create_dir_all(&cache).unwrap();
        for (path, code) in [
            (
                "tsconfig.json",
                "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@app/*\": [\"./src/*\"] } } }\n",
            ),
            ("package.json", "{ \"name\": \"app\", \"type\": \"module\" }\n"),
            (
                "src/lib/authed.ts",
                "import { createServerFn } from \"@tanstack/react-start\";\nexport const authedFn = createServerFn({ method: \"POST\" });\n",
            ),
            ("src/lib/barrel.ts", "export * from \"@app/lib/authed\";\n"),
            (
                "src/lib/aliased.functions.ts",
                "import { authedFn } from \"@app/lib/barrel\";\nexport const first = authedFn.handler(async () => 1);\n",
            ),
            ("src/lib/plain.ts", "export const plain = 1;\n"),
        ] {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, code).unwrap();
        }
        (root, cache)
    }

    fn resolver_maps(cache: &Path, name: &str) -> bool {
        let id = oj_compiler::server_fns::server_fn_id("src/lib/aliased.functions.ts", name);
        std::fs::read_to_string(cache.join(crate::start_bundle::server_fn_resolver_file(true)))
            .unwrap()
            .contains(&id)
    }

    // A file that is away while the scan runs and back right after it, as a
    // `git rebase` leaves one: the resolver without its functions was cached
    // under the key of the sources with it, and every later start restored
    // it, so the functions answered 500 until some source file was edited.
    // Now it is served and not cached, and the next generation (the one the
    // file's return triggers) has the function and is cached.
    #[test]
    fn a_resolver_made_while_a_file_was_away_is_not_cached_and_the_next_one_is() {
        for there_before in [false, true] {
            let (root, cache) = aliased_builder_app(&format!("resolver-race-{there_before}"));
            let fns = root.join("src/lib/aliased.functions.ts");
            let code = std::fs::read(&fns).unwrap();
            if !there_before {
                std::fs::remove_file(&fns).unwrap();
            }
            let mut scans = 0;
            let restored = server_fn_resolver_with(&root, &cache, true, || {
                scans += 1;
                let _ = std::fs::remove_file(&fns);
                let count = crate::start_bundle::write_server_fn_resolver(&root, &cache, true);
                std::fs::write(&fns, &code).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&fns)
                    .unwrap()
                    .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(1))
                    .unwrap();
                count
            })
            .unwrap();
            assert!(!restored);
            assert_eq!(scans, 1);
            assert!(!resolver_maps(&cache, "first"), "{there_before}");
            assert!(!server_fn_resolver(&root, &cache, true).unwrap());
            assert!(resolver_maps(&cache, "first"), "{there_before}");
            assert!(server_fn_resolver(&root, &cache, true).unwrap());
            assert!(resolver_maps(&cache, "first"), "{there_before}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    // A source that moves under the scan leaves a resolver that is served and
    // not cached: the next generation scans again, and is cached.
    #[test]
    fn a_resolver_whose_sources_moved_under_the_scan_is_not_cached() {
        let (root, cache) = aliased_builder_app("resolver-restless");
        let plain = root.join("src/lib/plain.ts");
        let mut scans = 0;
        server_fn_resolver_with(&root, &cache, true, || {
            scans += 1;
            let count = crate::start_bundle::write_server_fn_resolver(&root, &cache, true);
            std::fs::write(&plain, format!("export const plain = {scans}00;\n")).unwrap();
            count
        })
        .unwrap();
        assert_eq!(scans, 1);
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(server_fn_resolver(&root, &cache, true).unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    // A source that cannot be read (a dangling symlink under `src/`) leaves
    // the resolver uncached, as it did before the guard; it serves all the
    // same.
    #[cfg(unix)]
    #[test]
    fn a_source_that_cannot_be_read_leaves_the_resolver_uncached() {
        let (root, cache) = aliased_builder_app("resolver-unreadable");
        std::os::unix::fs::symlink("nowhere.ts", root.join("src/lib/gone.ts")).unwrap();
        let mut scans = 0;
        let restored = server_fn_resolver_with(&root, &cache, true, || {
            scans += 1;
            crate::start_bundle::write_server_fn_resolver(&root, &cache, true)
        })
        .unwrap();
        assert!(!restored);
        assert_eq!(scans, 1);
        assert!(resolver_maps(&cache, "first"));
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    // A route file away while the generator ran and back after it, as a
    // rebase leaves one: the tree made without it is served and not cached.
    // One made over files that held still is, and a file that appeared
    // during the crawl keeps the tree out of the cache too.
    #[test]
    fn a_route_tree_made_while_a_route_file_moved_is_not_cached() {
        let root = tmp("route-tree-moved");
        let cache = root.join(".oj-cache");
        let routes_dir = root.join("src/routes");
        std::fs::create_dir_all(&routes_dir).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let about = routes_dir.join("about.tsx");
        std::fs::write(routes_dir.join("index.tsx"), "export const Route = 1;\n").unwrap();
        std::fs::write(&about, "export const Route = 2;\n").unwrap();
        let tree = root.join("src/routeTree.gen.ts");
        let outputs = [("routeTree.gen.ts", tree.as_path())];
        let store = codegen_store(&root, &cache, "route-tree", None, None, &[]);
        let inputs: Vec<PathBuf> = list_route_files(&routes_dir).into_iter().collect();
        let cached = |before: &Option<InputSnapshot>| {
            persist_route_tree(&store, before.as_ref(), &routes_dir, &outputs)
        };

        let before = store.snapshot(&inputs);
        let code = std::fs::read(&about).unwrap();
        std::fs::remove_file(&about).unwrap();
        std::fs::write(&tree, "// a tree without /about\n").unwrap();
        std::fs::write(&about, &code).unwrap();
        // As a rebase's write-back lands, a tick later than the first write:
        // a kernel without fine timestamps stamps two writes in one tick
        // alike, and the test is not about the tick.
        std::fs::File::options()
            .write(true)
            .open(&about)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(1))
            .unwrap();
        assert!(!cached(&before));
        assert!(store.restore(&inputs, &outputs).is_err());

        let before = store.snapshot(&inputs);
        std::fs::write(&tree, "// a tree with /about\n").unwrap();
        assert!(cached(&before));
        std::fs::write(&tree, "// edited by hand\n").unwrap();
        assert!(store.restore(&inputs, &outputs).is_ok());
        assert_eq!(
            std::fs::read_to_string(&tree).unwrap(),
            "// a tree with /about\n"
        );

        let before = store.snapshot(&inputs);
        std::fs::write(routes_dir.join("new.tsx"), "export const Route = 3;\n").unwrap();
        std::fs::write(&tree, "// a tree without /new\n").unwrap();
        assert!(!cached(&before));
        let now: Vec<PathBuf> = list_route_files(&routes_dir).into_iter().collect();
        assert!(store.restore(&now, &outputs).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    // The resolver cached for an app is not restored once a file that keys it
    // changed, whether or not the file names `createServerFn`: a second
    // function added to a file whose builder is imported, the module
    // re-exporting the builder, and the tsconfig whose `paths` the import is
    // spelled through. Keyed on the files naming the factory alone, the old
    // resolver came back and the client called an id the server did not map.
    #[test]
    fn the_server_fn_resolver_is_regenerated_when_a_file_it_depends_on_changes() {
        let (root, cache) = aliased_builder_app("resolver-stale");
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(resolver_maps(&cache, "first"));
        assert!(!resolver_maps(&cache, "second"));

        // Unchanged: restored, the same content.
        let before = std::fs::read(cache.join("server-fn-resolver.mjs")).unwrap();
        assert!(server_fn_resolver(&root, &cache, true).unwrap());
        assert_eq!(
            std::fs::read(cache.join("server-fn-resolver.mjs")).unwrap(),
            before
        );

        // A second function in the file that does not name the factory.
        let fns = root.join("src/lib/aliased.functions.ts");
        let code = std::fs::read_to_string(&fns).unwrap();
        std::fs::write(
            &fns,
            format!("{code}export const second = authedFn.handler(async () => 2);\n"),
        )
        .unwrap();
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(resolver_maps(&cache, "first") && resolver_maps(&cache, "second"));

        // The barrel stops re-exporting the builder: no function is left.
        std::fs::write(
            root.join("src/lib/barrel.ts"),
            "export const nothing = 1;\n",
        )
        .unwrap();
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(!resolver_maps(&cache, "first") && !resolver_maps(&cache, "second"));
        std::fs::write(
            root.join("src/lib/barrel.ts"),
            "export * from \"@app/lib/authed\";\n",
        )
        .unwrap();
        // The files are those of two steps back: that resolver is restored.
        assert!(server_fn_resolver(&root, &cache, true).unwrap());
        assert!(resolver_maps(&cache, "first") && resolver_maps(&cache, "second"));

        // The alias stops naming the app's module.
        std::fs::write(
            root.join("tsconfig.json"),
            "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@other/*\": [\"./src/*\"] } } }\n",
        )
        .unwrap();
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(!resolver_maps(&cache, "first") && !resolver_maps(&cache, "second"));
        // And once more unchanged: restored.
        assert!(server_fn_resolver(&root, &cache, true).unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn write_app(root: &Path, files: &[(&str, &str)]) {
        for (path, code) in files {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, code).unwrap();
        }
    }

    fn resolver_text(cache: &Path) -> String {
        std::fs::read_to_string(cache.join(crate::start_bundle::server_fn_resolver_file(true)))
            .unwrap()
    }

    // A builder in a module that is not a `.ts`/`.tsx` file under `src/` (a
    // `.js` file of a `shared/` directory an alias names), reached through
    // `paths` a tsconfig takes from a file it extends: the module and the
    // extended file key the resolver and regenerate it in dev, as a source
    // file and the root tsconfig do. Neither was an input, so an edit to
    // either restored the resolver of before.
    #[test]
    fn the_resolver_is_keyed_on_a_module_outside_src_and_on_an_extended_tsconfig() {
        let root = tmp("resolver-outside-src");
        let cache = root.join(".oj-cache");
        std::fs::create_dir_all(&cache).unwrap();
        let base = "{ \"compilerOptions\": { \"paths\": { \"@shared/*\": [\"../shared/*\"] } } }\n";
        let builder = "import { createServerFn } from \"@tanstack/react-start\";\nexport const authedFn = createServerFn({ method: \"POST\" });\n";
        write_app(
            &root,
            &[
                ("tsconfig.json", "{ \"extends\": \"./config/base\" }\n"),
                ("config/base.json", base),
                ("package.json", "{ \"name\": \"app\", \"type\": \"module\" }\n"),
                ("shared/authed.js", builder),
                (
                    "src/lib/fns.ts",
                    "import { authedFn } from \"@shared/authed\";\nexport const first = authedFn.handler(async () => 1);\n",
                ),
            ],
        );
        let id = oj_compiler::server_fns::server_fn_id("src/lib/fns.ts", "first");
        assert_eq!(
            resolution_configs(&root),
            [root.join("config/base.json"), root.join("tsconfig.json")]
        );
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(resolver_text(&cache).contains(&id));
        // The first scan read the builder's module and the extended tsconfig
        // for the first time, so the inputs grew under it and that resolver
        // was not cached; the next generation's is.
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(server_fn_resolver(&root, &cache, true).unwrap());
        let changed = |rel: &str| server_fn_inputs_changed(&root, &cache, &[root.join(rel)]);
        assert!(changed("shared/authed.js"));
        assert!(changed("config/base.json"));
        assert!(!changed("shared/other.js"));
        // An existing JSON file no tsconfig names.
        std::fs::write(root.join("config/other.json"), "{}\n").unwrap();
        assert!(!changed("config/other.json"));
        // A JSON file that came and went inside the batch (an editor's
        // safe-write temp, GNU sed's), gone once the batch settles: named by
        // no config, it is no input, wherever it was. It turned every edit
        // batched with such a temp into a resolver regeneration, and the hot
        // update into a rebuild.
        assert!(!changed("src/content/sedf1aa6r.json"));
        assert!(!changed("config/draft.json"));
        // The extended file deleted: an input still, the tsconfig names it.
        std::fs::remove_file(root.join("config/base.json")).unwrap();
        assert!(changed("config/base.json"));
        std::fs::write(root.join("config/base.json"), base).unwrap();

        // The module stops exporting a builder.
        std::fs::write(
            root.join("shared/authed.js"),
            "export const authedFn = 1;\n",
        )
        .unwrap();
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(!resolver_text(&cache).contains(&id));
        std::fs::write(root.join("shared/authed.js"), builder).unwrap();
        assert!(server_fn_resolver(&root, &cache, true).unwrap());
        assert!(resolver_text(&cache).contains(&id));

        // The extended file stops naming the directory.
        std::fs::write(
            root.join("config/base.json"),
            base.replace("@shared", "@other"),
        )
        .unwrap();
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(!resolver_text(&cache).contains(&id));
        let _ = std::fs::remove_dir_all(&root);
    }

    // A relative import no file answers is kept beside the resolver: the
    // file created there (here a `.js` barrel, not a source file the key
    // lists) regenerates the resolver in dev and at the next start. Only the
    // modules read were kept, so the handler on the builder the new barrel
    // exports stayed out of the resolver until a restart, or past one.
    #[test]
    fn a_file_created_where_an_import_found_none_regenerates_the_resolver() {
        let root = tmp("resolver-created");
        let cache = root.join(".oj-cache");
        std::fs::create_dir_all(&cache).unwrap();
        write_app(
            &root,
            &[
                ("package.json", "{ \"name\": \"app\", \"type\": \"module\" }\n"),
                (
                    "src/lib/authed.ts",
                    "import { createServerFn } from \"@tanstack/react-start\";\nexport const authedFn = createServerFn({ method: \"POST\" });\n",
                ),
                (
                    "src/lib/fns.ts",
                    "import { authedFn } from \"./barrel\";\nexport const first = authedFn.handler(async () => 1);\n",
                ),
            ],
        );
        let id = oj_compiler::server_fns::server_fn_id("src/lib/fns.ts", "first");
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(!resolver_text(&cache).contains(&id));
        let reads =
            std::fs::read_to_string(cache.join(crate::start_bundle::server_fn_reads_file(true)))
                .unwrap();
        assert_eq!(reads.lines().collect::<Vec<_>>(), ["?src/lib/barrel"]);
        let changed = |rel: &str| server_fn_inputs_changed(&root, &cache, &[root.join(rel)]);
        assert!(changed("src/lib/barrel.js"));
        assert!(changed("src/lib/barrel.tsx"));
        assert!(changed("src/lib/barrel/index.mts"));
        assert!(!changed("src/lib/barrels.js"));
        assert!(!changed("src/lib/barrel/other.js"));
        assert!(!changed("src/barrel.js"));
        assert!(server_fn_resolver(&root, &cache, true).unwrap());

        std::fs::write(
            root.join("src/lib/barrel.js"),
            "export * from \"./authed\";\n",
        )
        .unwrap();
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(resolver_text(&cache).contains(&id));
        assert!(server_fn_resolver(&root, &cache, true).unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    // The reads file on disk is the last resolver's, which may not be the
    // one the key finds: `fns.ts` imports a barrel that is not there, is
    // edited, then is put back while the barrel is created (a branch switch).
    // The key made with the second resolver's reads file, which asked for no
    // barrel, is the first one's, whose resolver has no function; its own
    // reads file names the barrel, so it is not restored.
    #[test]
    fn a_resolver_is_not_restored_when_its_own_reads_file_gives_other_inputs() {
        let root = tmp("resolver-other-state");
        let cache = root.join(".oj-cache");
        std::fs::create_dir_all(&cache).unwrap();
        let authed = "import { createServerFn } from \"@tanstack/react-start\";\nexport const authedFn = createServerFn({ method: \"POST\" });\n";
        let through_barrel = "import { authedFn } from \"./barrel\";\nexport const first = authedFn.handler(async () => 1);\n";
        write_app(
            &root,
            &[
                (
                    "package.json",
                    "{ \"name\": \"app\", \"type\": \"module\" }\n",
                ),
                ("src/lib/authed.ts", authed),
                ("src/lib/fns.ts", through_barrel),
            ],
        );
        let id = oj_compiler::server_fns::server_fn_id("src/lib/fns.ts", "first");
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(!resolver_text(&cache).contains(&id));

        std::fs::write(root.join("src/lib/fns.ts"), "export const nothing = 1;\n").unwrap();
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        let reads =
            std::fs::read_to_string(cache.join(crate::start_bundle::server_fn_reads_file(true)))
                .unwrap();
        assert_eq!(reads, "");

        std::fs::write(root.join("src/lib/fns.ts"), through_barrel).unwrap();
        std::fs::write(
            root.join("src/lib/barrel.js"),
            "export * from \"./authed\";\n",
        )
        .unwrap();
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(resolver_text(&cache).contains(&id));
        assert!(server_fn_resolver(&root, &cache, true).unwrap());
        assert!(resolver_text(&cache).contains(&id));
        let _ = std::fs::remove_dir_all(&root);
    }

    // An import through an alias that names no file yet, a file that takes
    // the place of the one read (`authed.js` is tried before `authed.ts`),
    // and a deleted file a tsconfig extends: each regenerates the resolver
    // in dev, and the first two key it at the next start. The alias's target
    // and the shadowing file are no `.ts` under `src/`, and neither was a
    // module the scan read.
    #[test]
    fn a_late_alias_target_a_shadowing_file_and_a_deleted_config_regenerate_the_resolver() {
        let root = tmp("resolver-late");
        let cache = root.join(".oj-cache");
        std::fs::create_dir_all(&cache).unwrap();
        let builder = "import { createServerFn } from \"@tanstack/react-start\";\nexport const authedFn = createServerFn({ method: \"POST\" });\n";
        write_app(
            &root,
            &[
                ("tsconfig.json", "{ \"extends\": \"./config/base.json\" }\n"),
                (
                    "config/base.json",
                    "{ \"compilerOptions\": { \"paths\": { \"@shared/*\": [\"../shared/*\"] } } }\n",
                ),
                ("package.json", "{ \"name\": \"app\", \"type\": \"module\" }\n"),
                ("src/lib/authed.ts", "export const authedFn = 1;\n"),
                (
                    "src/lib/fns.ts",
                    "import { authedFn } from \"@shared/authed\";\nimport { authedFn as local } from \"./authed\";\nexport const first = authedFn.handler(async () => 1);\nexport const second = local.handler(async () => 2);\n",
                ),
            ],
        );
        let id = |name: &str| oj_compiler::server_fns::server_fn_id("src/lib/fns.ts", name);
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(!resolver_text(&cache).contains(&id("first")));
        assert!(!resolver_text(&cache).contains(&id("second")));
        let reads =
            std::fs::read_to_string(cache.join(crate::start_bundle::server_fn_reads_file(true)))
                .unwrap();
        assert_eq!(
            reads.lines().collect::<Vec<_>>(),
            [
                "src/lib/authed.ts",
                "?src/lib/authed",
                "!src/lib/fns.ts\t@shared/authed"
            ]
        );
        let changed = |rel: &str| server_fn_inputs_changed(&root, &cache, &[root.join(rel)]);
        // Nothing answers the alias yet, whatever module changed.
        assert!(!changed("shared/authed.js"));
        assert!(!changed("shared/other.js"));
        assert!(changed("src/lib/authed.js"));
        // The extended file, deleted: the tsconfig names it. A deleted JSON
        // nothing names (a temp an editor wrote and removed) is no input.
        let extended = std::fs::read(root.join("config/base.json")).unwrap();
        std::fs::remove_file(root.join("config/base.json")).unwrap();
        assert!(changed("config/base.json"));
        std::fs::write(root.join("config/base.json"), extended).unwrap();
        assert!(!changed("config/gone.json"));
        assert!(!changed("src/content/sed1a2b3c.json"));
        assert!(!changed("config/base.json.bak"));

        // The alias's target is created.
        std::fs::create_dir_all(root.join("shared")).unwrap();
        std::fs::write(root.join("shared/authed.js"), builder).unwrap();
        assert!(changed("shared/authed.js"));
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(resolver_text(&cache).contains(&id("first")));
        assert!(server_fn_resolver(&root, &cache, true).unwrap());

        // A `.js` file takes the place of the `.ts` one read.
        std::fs::write(root.join("src/lib/authed.js"), builder).unwrap();
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(resolver_text(&cache).contains(&id("second")));
        assert!(server_fn_resolver(&root, &cache, true).unwrap());
        std::fs::remove_file(root.join("src/lib/authed.js")).unwrap();
        assert!(!resolver_text(&cache).is_empty());
        server_fn_resolver(&root, &cache, true).unwrap();
        assert!(!resolver_text(&cache).contains(&id("second")));
        let _ = std::fs::remove_dir_all(&root);
    }

    // What a batch is to the resolver. An edit of a file that may declare a
    // server function changes the server's copy whatever the resolver
    // holds; everything else only may have changed the resolver, and counts
    // when the resolver it leaves is another: a `.ts` temp that came and
    // went, a tsconfig-named temp, a tsconfig saved as it was. Counted on
    // the trigger alone, each reloaded the page an edit beside it would
    // have patched in place.
    #[test]
    fn a_batch_is_a_declaring_edit_a_scan_or_nothing_to_the_resolver() {
        use ServerFnTrigger::{Declares, None, Scan};
        let (root, cache) = aliased_builder_app("resolver-trigger-kinds");
        generate_server_fn_resolver(&root, &cache, true).unwrap();
        let trigger = |rels: &[&str]| {
            let paths: Vec<PathBuf> = rels.iter().map(|rel| root.join(rel)).collect();
            server_fn_trigger(&root, &cache, &paths)
        };
        // Declares `.handler(..)`.
        assert_eq!(trigger(&["src/lib/aliased.functions.ts"]), Declares);
        // Names the factory: declares too, and is a module the scan read.
        assert_eq!(trigger(&["src/lib/authed.ts"]), Declares);
        // The barrel the scan read declares nothing.
        assert_eq!(trigger(&["src/lib/barrel.ts"]), Scan);
        // Temps that came and went, and config files as they are.
        assert_eq!(trigger(&["src/content/tmp123.ts"]), Scan);
        assert_eq!(trigger(&["src/content/tsconfig.tmp.json"]), Scan);
        assert_eq!(trigger(&["tsconfig.json"]), Scan);
        assert_eq!(trigger(&["package.json"]), Scan);
        // None of the resolver's.
        assert_eq!(trigger(&["src/lib/plain.ts"]), None);
        assert_eq!(trigger(&["src/content/sed1a2b3c.json"]), None);
        assert_eq!(trigger(&["src/styles.css"]), None);
        assert_eq!(trigger(&[]), None);
        // The strongest of a batch's paths, wherever it is in it.
        assert_eq!(
            trigger(&["src/lib/plain.ts", "tsconfig.json", "src/styles.css"]),
            Scan
        );
        assert_eq!(
            trigger(&["tsconfig.json", "src/lib/aliased.functions.ts"]),
            Declares
        );
        assert_eq!(
            trigger(&["src/lib/aliased.functions.ts", "src/content/tmp123.ts"]),
            Declares
        );

        // A scan that leaves the resolver as it was is no change of it: the
        // temp, the tsconfig saved again.
        let resolver = cache.join(crate::start_bundle::server_fn_resolver_file(true));
        let before = std::fs::read(&resolver).unwrap();
        let tsconfig = std::fs::read(root.join("tsconfig.json")).unwrap();
        std::fs::write(root.join("tsconfig.json"), &tsconfig).unwrap();
        generate_server_fn_resolver(&root, &cache, true).unwrap();
        assert_eq!(std::fs::read(&resolver).unwrap(), before);
        // One that changes what an import resolves to is.
        std::fs::write(
            root.join("tsconfig.json"),
            "{ \"compilerOptions\": { \"paths\": { \"@other/*\": [\"./src/*\"] } } }\n",
        )
        .unwrap();
        generate_server_fn_resolver(&root, &cache, true).unwrap();
        assert_ne!(std::fs::read(&resolver).unwrap(), before);
        let _ = std::fs::remove_dir_all(&root);
    }

    // A file beside an import the scan asked for answers it only when it is
    // a module: `authed.json` or `authed.css` beside `./authed` is no
    // answer, and regenerated the resolver for an edit of a data file.
    #[test]
    fn only_a_module_answers_an_import_the_scan_asked_for() {
        for answer in [
            "src/lib/authed",
            "src/lib/authed.ts",
            "src/lib/authed.tsx",
            "src/lib/authed.js",
            "src/lib/authed.mjs",
            "src/lib/authed.mts",
            "src/lib/authed.jsx",
            "src/lib/authed/index.ts",
            "src/lib/authed/index.js",
        ] {
            assert!(answers_import("src/lib/authed", answer), "{answer}");
        }
        for other in [
            "src/lib/authed.json",
            "src/lib/authed.css",
            "src/lib/authed.bak",
            "src/lib/authed.ts.tmp",
            "src/lib/authed/index.json",
            "src/lib/authed/other.ts",
            "src/lib/authedx.ts",
            "src/authed.ts",
        ] {
            assert!(!answers_import("src/lib/authed", other), "{other}");
        }
        // An import written with its extension: the file itself, or its
        // TypeScript source.
        assert!(answers_import("src/lib/authed.js", "src/lib/authed.js"));
        assert!(answers_import("src/lib/authed.js", "src/lib/authed.ts"));
        assert!(answers_import("src/lib/data.json", "src/lib/data.json"));
        assert!(!answers_import("src/lib/authed.js", "src/lib/authed.json"));
    }

    // A changed path is matched with what the reads file lists however the
    // watcher spells it: the root reached through a symlink (macOS names a
    // temp dir `/var/..` and `/private/var/..`), either way round, and a
    // file that is gone, whose directory still has a real path. Matched as
    // written, an edit of a module the scan read, or the removal of an
    // extended tsconfig, was nothing to the resolver.
    #[cfg(unix)]
    #[test]
    fn a_changed_path_is_matched_however_the_root_is_spelled() {
        let dir = tmp("resolver-spelled");
        let real = dir.canonicalize().unwrap().join("app");
        let link = dir.join("link");
        std::fs::create_dir_all(real.join("src/lib")).unwrap();
        std::fs::create_dir_all(real.join("config")).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        for (root, other) in [(&real, &link), (&link, &real)] {
            let rel = |path: &str| app_relative(root, &other.join(path));
            assert_eq!(rel("src/lib/barrel.ts"), "src/lib/barrel.ts");
            assert_eq!(rel("src/lib/gone.ts"), "src/lib/gone.ts", "no such file");
            assert_eq!(rel("tsconfig.json"), "tsconfig.json");
            assert_eq!(
                app_relative(root, &root.join("src/lib/barrel.ts")),
                "src/lib/barrel.ts"
            );
        }
        // Not under the root at all: whole, however it is tried.
        let outside = dir.canonicalize().unwrap().join("elsewhere/x.ts");
        assert_eq!(
            app_relative(&real, &outside),
            outside.to_string_lossy().replace('\\', "/")
        );
        assert_eq!(
            app_relative(&real, Path::new("relative/x.ts")),
            "relative/x.ts"
        );

        // Through the trigger: the app at its real path, the watcher naming
        // files through the link.
        let cache = real.join(".oj-cache");
        std::fs::create_dir_all(&cache).unwrap();
        write_app(
            &real,
            &[
                ("tsconfig.json", "{ \"extends\": \"./config/base.json\" }\n"),
                (
                    "config/base.json",
                    "{ \"compilerOptions\": { \"baseUrl\": \"..\", \"paths\": { \"@app/*\": [\"./src/*\"] } } }\n",
                ),
                ("package.json", "{ \"name\": \"app\", \"type\": \"module\" }\n"),
                (
                    "src/lib/authed.ts",
                    "import { createServerFn } from \"@tanstack/react-start\";\nexport const authedFn = createServerFn({ method: \"POST\" });\n",
                ),
                ("src/lib/barrel.ts", "export * from \"./authed\";\n"),
                (
                    "src/lib/fns.ts",
                    "import { authedFn } from \"./barrel\";\nexport const first = authedFn.handler(async () => 1);\n",
                ),
                ("src/lib/plain.ts", "export const plain = 1;\n"),
            ],
        );
        generate_server_fn_resolver(&real, &cache, true).unwrap();
        let through_link = |path: &str| server_fn_trigger(&real, &cache, &[link.join(path)]);
        assert_eq!(through_link("src/lib/barrel.ts"), ServerFnTrigger::Scan);
        assert_eq!(through_link("src/lib/barrel.js"), ServerFnTrigger::Scan);
        assert_eq!(through_link("config/base.json"), ServerFnTrigger::Scan);
        assert_eq!(through_link("src/lib/plain.ts"), ServerFnTrigger::None);
        assert_eq!(through_link("config/other.json"), ServerFnTrigger::None);
        std::fs::remove_file(real.join("config/base.json")).unwrap();
        assert_eq!(
            through_link("config/base.json"),
            ServerFnTrigger::Scan,
            "removed, and named by the tsconfig"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    const BUILDER: &str = "import { createServerFn } from \"@tanstack/react-start\";\nexport const authedFn = createServerFn({ method: \"POST\" });\n";

    fn trigger_of(root: &Path, cache: &Path, rels: &[&str]) -> ServerFnTrigger {
        let paths: Vec<PathBuf> = rels.iter().map(|rel| root.join(rel)).collect();
        server_fn_trigger(root, cache, &paths)
    }

    // Vite reloads the page for a file named `tsconfig.json` and no other.
    #[test]
    fn only_a_file_named_tsconfig_json_reloads_the_page_by_its_name() {
        for yes in [
            "tsconfig.json",
            "/app/tsconfig.json",
            "/app/src/nested/tsconfig.json",
        ] {
            assert!(is_tsconfig_json(Path::new(yes)), "{yes}");
        }
        for no in [
            "/app/tsconfig.app.json",
            "/app/tsconfig.tmp.json",
            "/app/jsconfig.json",
            "/app/config/base.json",
            "/app/tsconfig.json.bak",
            "/app/tsconfig.json/x.ts",
            "/app/package.json",
            "/app/src/tsconfig.ts",
        ] {
            assert!(!is_tsconfig_json(Path::new(no)), "{no}");
        }
    }

    // What the rebuild worker takes from a batch: a declaring edit or a scan
    // changed the server functions when the resolver it leaves is another or
    // could not be made, and a route change alone regenerates without
    // counting.
    #[test]
    fn the_worker_counts_an_edit_when_the_resolver_it_leaves_is_another() {
        use ServerFnTrigger::{Declares, None, Scan};
        let (root, cache) = aliased_builder_app("resolver-worker");
        generate_server_fn_resolver(&root, &cache, true).unwrap();
        let resolver = cache.join(crate::start_bundle::server_fn_resolver_file(true));
        let before = std::fs::read(&resolver).unwrap();
        assert!(!refresh_server_fn_resolver(&root, &cache, None, false));
        assert!(!refresh_server_fn_resolver(&root, &cache, None, true));
        assert!(!refresh_server_fn_resolver(&root, &cache, Scan, false));
        assert!(!refresh_server_fn_resolver(&root, &cache, Scan, true));
        // An edit inside a declaring file that keeps its functions: the same
        // resolver, nothing for the page.
        std::fs::write(
            root.join("src/lib/aliased.functions.ts"),
            "import { authedFn } from \"@app/lib/barrel\";\nexport const first = authedFn.handler(async () => 2);\n",
        )
        .unwrap();
        assert!(!refresh_server_fn_resolver(&root, &cache, Declares, false));
        assert_eq!(std::fs::read(&resolver).unwrap(), before);

        // The resolver is regenerated for a route change alone, uncounted.
        std::fs::remove_file(&resolver).unwrap();
        assert!(!refresh_server_fn_resolver(&root, &cache, None, true));
        assert_eq!(std::fs::read(&resolver).unwrap(), before);
        // No trigger and no route change: left alone.
        std::fs::remove_file(&resolver).unwrap();
        assert!(!refresh_server_fn_resolver(&root, &cache, None, false));
        assert!(!resolver.exists());
        // A scan that finds no resolver where it makes one.
        assert!(refresh_server_fn_resolver(&root, &cache, Scan, false));

        // A scan that leaves another resolver.
        std::fs::remove_file(root.join("src/lib/aliased.functions.ts")).unwrap();
        assert!(refresh_server_fn_resolver(&root, &cache, Scan, false));
        assert!(!resolver_maps(&cache, "first"));
        assert!(!refresh_server_fn_resolver(&root, &cache, Scan, false));

        // One that could not be made: what the page would call is unknown.
        std::fs::remove_dir_all(&cache).unwrap();
        std::fs::write(&cache, "not a directory").unwrap();
        assert!(generate_server_fn_resolver(&root, &cache, true).is_err());
        assert!(refresh_server_fn_resolver(&root, &cache, Scan, false));
        assert!(!refresh_server_fn_resolver(&root, &cache, None, true));
        let _ = std::fs::remove_dir_all(&root);
    }

    // A builder's module the scan read is a declaring edit whatever its
    // extension: `authed.mts` as `authed.ts`. Taken for a scan, an edit of
    // its middleware left the page on the old server function when the
    // resolver came out the same.
    #[test]
    fn a_builder_module_of_another_kind_is_a_declaring_edit() {
        use ServerFnTrigger::{Declares, None, Scan};
        let root = tmp("resolver-other-kinds");
        let cache = root.join(".oj-cache");
        std::fs::create_dir_all(&cache).unwrap();
        write_app(
            &root,
            &[
                ("package.json", "{ \"name\": \"app\", \"type\": \"module\" }\n"),
                ("src/lib/authed.mts", BUILDER),
                ("shared/second.js", BUILDER),
                // Names the factory, and nothing imports it.
                ("src/lib/unread.mts", BUILDER),
                (
                    "src/lib/fns.ts",
                    "import { authedFn } from \"./authed.mjs\";\nimport { authedFn as second } from \"../../shared/second\";\nimport { lateFn } from \"./late.cjs\";\nexport const first = authedFn.handler(async () => 1);\nexport const other = second.handler(async () => 2);\nexport const late = lateFn.handler(async () => 3);\n",
                ),
            ],
        );
        generate_server_fn_resolver(&root, &cache, true).unwrap();
        let trigger = |rels: &[&str]| trigger_of(&root, &cache, rels);
        assert_eq!(trigger(&["src/lib/authed.mts"]), Declares);
        assert_eq!(trigger(&["shared/second.js"]), Declares);
        assert_eq!(trigger(&["src/styles.css", "shared/second.js"]), Declares);
        assert_eq!(trigger(&["tsconfig.json", "src/lib/authed.mts"]), Declares);
        // Not one the scan read: oj compiles server functions in `.ts` and
        // `.tsx` files alone.
        assert_eq!(trigger(&["src/lib/unread.mts"]), None);
        // Read, and declaring nothing any more.
        std::fs::write(
            root.join("shared/second.js"),
            "export const authedFn = 1;\n",
        )
        .unwrap();
        assert_eq!(trigger(&["shared/second.js"]), Scan);

        // `./late.cjs` is answered by `late.cts`, as Vite's
        // `isPossibleTsOutput` has it, and by `late.cjs`.
        assert!(answers_import("src/lib/late.cjs", "src/lib/late.cts"));
        assert!(answers_import("src/lib/late.cjs", "src/lib/late.cjs"));
        assert!(!answers_import("src/lib/late.cjs", "src/lib/late.json"));
        assert!(!answers_import("src/lib/late.cjs", "src/lib/later.cts"));
        std::fs::write(root.join("src/lib/late.cts"), "export const lateFn = 1;\n").unwrap();
        assert_eq!(trigger(&["src/lib/late.cts"]), Scan);
        assert_eq!(trigger(&["src/lib/late.json"]), None);
        for ext in ["mjs", "js", "mts", "ts", "jsx", "tsx", "cjs", "cts"] {
            assert!(is_module(ext), "{ext}");
        }
        for ext in ["json", "css", "", "d", "map"] {
            assert!(!is_module(ext), "{ext}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // A source file whose last server function was taken out names no
    // factory and no handler any more, and the resolver still imports it:
    // the edit is a scan, and the resolver made again maps it no longer.
    #[test]
    fn a_file_the_resolver_imports_is_a_scan_once_it_declares_nothing() {
        use ServerFnTrigger::{Declares, None, Scan};
        let (root, cache) = aliased_builder_app("resolver-dead-entry");
        generate_server_fn_resolver(&root, &cache, true).unwrap();
        let trigger = |rels: &[&str]| trigger_of(&root, &cache, rels);
        assert_eq!(trigger(&["src/lib/aliased.functions.ts"]), Declares);
        std::fs::write(
            root.join("src/lib/aliased.functions.ts"),
            "export const first = 1;\n",
        )
        .unwrap();
        assert_eq!(trigger(&["src/lib/aliased.functions.ts"]), Scan);
        assert_eq!(trigger(&["src/lib/plain.ts"]), None);
        // A file whose name the imported one's starts with.
        std::fs::write(root.join("src/lib/aliased.ts"), "export const a = 1;\n").unwrap();
        assert_eq!(trigger(&["src/lib/aliased.ts"]), None);
        assert!(resolver_maps(&cache, "first"));
        assert!(refresh_server_fn_resolver(&root, &cache, Scan, false));
        assert!(!resolver_maps(&cache, "first"));
        // The resolver imports it no longer: an edit of it is nothing.
        assert_eq!(trigger(&["src/lib/aliased.functions.ts"]), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    // A directory named alone for the files that came or went with it (a
    // rename, `rm -r`): one under `src/` may hold source files, and one
    // that is gone held what the resolver imports or the scan read under
    // it. Named so, the batch was nothing to the resolver, which kept
    // importing the old paths.
    #[test]
    fn a_directory_that_came_or_went_is_a_scan() {
        use ServerFnTrigger::{None, Scan};
        let root = tmp("resolver-directories");
        let cache = root.join(".oj-cache");
        std::fs::create_dir_all(&cache).unwrap();
        write_app(
            &root,
            &[
                ("package.json", "{ \"name\": \"app\", \"type\": \"module\" }\n"),
                ("shared/authed.js", BUILDER),
                (
                    "src/features/a/fns.ts",
                    "import { createServerFn } from \"@tanstack/react-start\";\nexport const first = createServerFn().handler(async () => 1);\n",
                ),
                (
                    "src/lib/fns.ts",
                    "import { authedFn } from \"../../shared/authed\";\nexport const second = authedFn.handler(async () => 2);\n",
                ),
                ("src/features/ab/plain.ts", "export const plain = 1;\n"),
                ("docs/notes.md", "notes\n"),
            ],
        );
        generate_server_fn_resolver(&root, &cache, true).unwrap();
        let trigger = |rels: &[&str]| trigger_of(&root, &cache, rels);
        // Directories as they stand: under `src/` or not.
        assert_eq!(trigger(&["src/features/a"]), Scan);
        assert_eq!(trigger(&["src"]), Scan);
        assert_eq!(trigger(&["docs"]), None);
        assert_eq!(trigger(&["shared"]), None);
        assert_eq!(trigger(&["srcs"]), None);

        std::fs::rename(root.join("src/features/a"), root.join("src/features/b")).unwrap();
        assert_eq!(
            trigger(&["src/features/a"]),
            Scan,
            "the resolver imports under it"
        );
        assert_eq!(trigger(&["src/features/b"]), Scan);
        assert!(refresh_server_fn_resolver(&root, &cache, Scan, false));
        assert!(resolver_text(&cache).contains("src/features/b/fns.ts"));
        assert!(!resolver_text(&cache).contains("src/features/a/fns.ts"));
        assert_eq!(
            trigger(&["src/features/a"]),
            None,
            "nothing is under it any more"
        );

        std::fs::remove_dir_all(root.join("src/features/ab")).unwrap();
        assert_eq!(
            trigger(&["src/features/ab"]),
            None,
            "held nothing of the resolver's"
        );
        std::fs::remove_dir_all(root.join("docs")).unwrap();
        assert_eq!(trigger(&["docs"]), None);
        std::fs::remove_dir_all(root.join("shared")).unwrap();
        assert_eq!(
            trigger(&["shared"]),
            Scan,
            "the scan read a module under it"
        );
        assert_eq!(trigger(&["share"]), None);
        assert!(refresh_server_fn_resolver(&root, &cache, Scan, false));
        let _ = std::fs::remove_dir_all(&root);
    }

    // Start's resolver template decides the resolver's form (`??=` under
    // `memoizeModules`), so it keys the cached resolver: a Start upgrade that
    // brings the option, or a first run that reads it, regenerates where the
    // cached resolver came back as it was.
    #[test]
    fn the_resolver_is_keyed_on_starts_template() {
        let root = tmp("resolver-start-template");
        let cache = root.join(".oj-cache");
        std::fs::create_dir_all(&cache).unwrap();
        write_app(
            &root,
            &[
                ("package.json", "{ \"name\": \"app\", \"type\": \"module\" }\n"),
                ("src/lib/authed.ts", BUILDER),
                (
                    "src/lib/fns.ts",
                    "import { authedFn } from \"./authed\";\nexport const first = authedFn.handler(async () => 1);\n",
                ),
            ],
        );
        let reads = cache.join(crate::start_bundle::server_fn_reads_file(true));
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(resolver_text(&cache).contains("module ?? (await"));
        assert!(server_fn_resolver(&root, &cache, true).unwrap(), "restored");
        // Start upgraded to a template with the option: no app file changed.
        let template = root.join(
            "node_modules/@tanstack/react-start/node_modules/@tanstack/start-plugin-core/dist/esm/start-compiler/server-fn-resolver-module.js",
        );
        write_app(
            &root,
            &[
                ("node_modules/@tanstack/react-start/package.json", "{}"),
                (
                    template.strip_prefix(&root).unwrap().to_str().unwrap(),
                    "const resolveModule = opts.memoizeModules ? \"a\" : \"b\";\n",
                ),
            ],
        );
        assert!(server_fn_inputs(&root, &reads).contains(&template));
        assert!(
            !server_fn_resolver(&root, &cache, true).unwrap(),
            "regenerated"
        );
        // The dev resolver never memoizes; the build one takes the template's form.
        assert!(resolver_text(&cache).contains("module ?? (await"));
        assert!(
            server_fn_resolver(&root, &cache, true).unwrap(),
            "restored again"
        );
        assert!(!server_fn_resolver(&root, &cache, false).unwrap());
        let built = std::fs::read_to_string(
            cache.join(crate::start_bundle::server_fn_resolver_file(false)),
        )
        .unwrap();
        assert!(built.contains("module ??= await"), "{built}");
        let _ = std::fs::remove_dir_all(&root);
    }

    const RESOLVER_TEMPLATE: &str =
        "@tanstack/start-plugin-core/dist/esm/start-compiler/server-fn-resolver-module.js";

    /// The key the resolver store holds `root`'s cache under now.
    fn resolver_key(root: &Path, cache: &Path) -> String {
        let store = codegen_store(root, cache, "server-fn", None, None, &[]);
        let file = crate::start_bundle::server_fn_resolver_file(true);
        let reads_file = crate::start_bundle::server_fn_reads_file(true);
        let (dest, reads) = (cache.join(file), cache.join(reads_file));
        let outputs = [(file, dest.as_path()), (reads_file, reads.as_path())];
        let inputs = server_fn_inputs(root, &reads);
        store.restore(&inputs, &outputs).unwrap().key
    }

    const TEMPLATE_TEXT: &str = "const resolveModule = opts.memoizeModules ? \"a\" : \"b\";\n";

    /// Start's plugin as pnpm lays it out: a link beside `react-start`'s
    /// copy in the store's `.pnpm`, where Node resolves it from.
    const PNPM_PLUGIN: &str =
        ".pnpm/@tanstack+react-start@1/node_modules/@tanstack/start-plugin-core";

    /// Start installed as pnpm installs it: the packages' copies under
    /// `.pnpm`, the app's `@tanstack/react-start` a link to its copy, the
    /// plugin a link beside that copy.
    #[cfg(unix)]
    fn write_pnpm_start(node_modules: &Path) {
        let packages = node_modules.join(".pnpm");
        let plugin =
            packages.join("@tanstack+start-plugin-core@1/node_modules/@tanstack/start-plugin-core");
        write_app(
            &packages,
            &[(
                "@tanstack+react-start@1/node_modules/@tanstack/react-start/package.json",
                "{}",
            )],
        );
        write_app(
            &plugin,
            &[(
                "dist/esm/start-compiler/server-fn-resolver-module.js",
                TEMPLATE_TEXT,
            )],
        );
        std::fs::create_dir_all(node_modules.join("@tanstack")).unwrap();
        std::os::unix::fs::symlink(
            packages.join("@tanstack+react-start@1/node_modules/@tanstack/react-start"),
            node_modules.join("@tanstack/react-start"),
        )
        .unwrap();
        std::os::unix::fs::symlink(plugin, node_modules.join(PNPM_PLUGIN)).unwrap();
    }

    /// Start installed where `node_modules` holds it, the app's files, the
    /// resolver generated once; the key before that generation and after it.
    fn resolver_keys_around_a_generation(
        root: &Path,
        node_modules: &Path,
    ) -> (Vec<PathBuf>, Vec<PathBuf>) {
        write_app(
            node_modules,
            &[
                ("@tanstack/react-start/package.json", "{}"),
                (RESOLVER_TEMPLATE, TEMPLATE_TEXT),
            ],
        );
        resolver_keys_of_the_app(root)
    }

    /// The app's files written and its resolver generated once, with Start
    /// installed where `root` resolves it; the key before that generation
    /// and after it.
    fn resolver_keys_of_the_app(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
        write_app(
            root,
            &[
                (
                    "package.json",
                    "{ \"name\": \"app\", \"type\": \"module\" }\n",
                ),
                ("src/lib/fns.ts", "export const plain = 1;\n"),
            ],
        );
        let cache = root.join(".oj-cache");
        std::fs::create_dir_all(&cache).unwrap();
        let reads = cache.join(crate::start_bundle::server_fn_reads_file(true));
        let before = server_fn_inputs(root, &reads);
        assert!(!server_fn_resolver(root, &cache, true).unwrap());
        (before, server_fn_inputs(root, &reads))
    }

    /// The entry a generation left, met with no resolver and no reads file
    /// beside it (a cache seeded from another checkout's warm): whether the
    /// store answers the key a fresh boot asks.
    fn seeded_entry_restores(root: &Path) -> bool {
        let cache = root.join(".oj-cache");
        for file in [
            crate::start_bundle::server_fn_resolver_file(true),
            crate::start_bundle::server_fn_reads_file(true),
        ] {
            std::fs::remove_file(cache.join(file)).unwrap();
        }
        server_fn_resolver(root, &cache, true).unwrap()
    }

    // With `node_modules` a symlink to a directory outside the root, the
    // template was keyed by its real path before the first generation and
    // by that path and the root-relative one the reads file recorded after
    // it: a fresh boot asked for a key no entry was under, and a cache
    // warmed elsewhere never fit. The file is named under the root now, as
    // it is with a plain `node_modules`, and the two layouts share a key.
    #[test]
    #[cfg(unix)]
    fn a_node_modules_linked_outside_the_root_keys_the_resolver_as_a_plain_one_does() {
        let base = tmp("resolver-linked-node-modules");
        let root = base.join("app");
        let store = base.join("store/node_modules");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        std::os::unix::fs::symlink(&store, root.join("node_modules")).unwrap();
        let (before, after) = resolver_keys_around_a_generation(&root, &store);
        let template = root.join("node_modules").join(RESOLVER_TEMPLATE);
        assert_eq!(
            crate::start_bundle::start_resolver_template(&root),
            Some(template.clone())
        );
        assert!(before.contains(&template), "{before:?}");
        assert!(same_files(&before, &after), "{before:?} vs {after:?}");
        let reads = std::fs::read_to_string(
            root.join(".oj-cache")
                .join(crate::start_bundle::server_fn_reads_file(true)),
        )
        .unwrap();
        assert!(
            reads
                .lines()
                .any(|l| l == format!("node_modules/{RESOLVER_TEMPLATE}")),
            "{reads}"
        );

        let plain = base.join("plain");
        resolver_keys_around_a_generation(&plain, &plain.join("node_modules"));
        assert_eq!(
            resolver_key(&root, &root.join(".oj-cache")),
            resolver_key(&plain, &plain.join(".oj-cache")),
            "one key for both layouts"
        );
        assert!(seeded_entry_restores(&root));
        let _ = std::fs::remove_dir_all(&base);
    }

    // pnpm under a linked `node_modules`: the template's copy is in the
    // store's `.pnpm`, and its one path under the root runs through the
    // link into `.pnpm`, which no package directory under the root reaches.
    #[test]
    #[cfg(unix)]
    fn a_pnpm_node_modules_linked_outside_the_root_keys_the_resolver_as_a_plain_one_does() {
        let base = tmp("resolver-linked-pnpm");
        let root = base.join("app");
        let store = base.join("store/node_modules");
        std::fs::create_dir_all(&root).unwrap();
        write_pnpm_start(&store);
        std::os::unix::fs::symlink(&store, root.join("node_modules")).unwrap();
        let (before, after) = resolver_keys_of_the_app(&root);
        let template = root
            .join("node_modules")
            .join(PNPM_PLUGIN)
            .join("dist/esm/start-compiler/server-fn-resolver-module.js");
        assert_eq!(
            crate::start_bundle::start_resolver_template(&root),
            Some(template.clone())
        );
        assert!(before.contains(&template), "{before:?}");
        assert!(same_files(&before, &after), "{before:?} vs {after:?}");

        let plain = base.join("plain");
        write_pnpm_start(&plain.join("node_modules"));
        resolver_keys_of_the_app(&plain);
        assert_eq!(
            resolver_key(&root, &root.join(".oj-cache")),
            resolver_key(&plain, &plain.join(".oj-cache")),
            "one key for both layouts"
        );
        assert!(seeded_entry_restores(&root));
        let _ = std::fs::remove_dir_all(&base);
    }

    // Start hoisted above the root (a workspace's `node_modules`): the
    // template is keyed by its path, and the reads file names it `../`-up
    // from the root, which keyed the same file a second time. The template
    // has no path under the root, so it is keyed by its real one, and the
    // temp directory may be reached through a link (macOS's `/var`).
    #[test]
    fn a_resolver_template_above_the_root_is_keyed_once() {
        let base = tmp("resolver-hoisted-template").canonicalize().unwrap();
        let root = base.join("app");
        let (before, after) = resolver_keys_around_a_generation(&root, &base.join("node_modules"));
        let template = base.join("node_modules").join(RESOLVER_TEMPLATE);
        assert_eq!(
            crate::start_bundle::start_resolver_template(&root),
            Some(template.clone())
        );
        assert!(before.contains(&template), "{before:?}");
        assert!(same_files(&before, &after), "{before:?} vs {after:?}");
        assert!(seeded_entry_restores(&root));
        let _ = std::fs::remove_dir_all(&base);
    }

    // The root reached through a linked ancestor (macOS's `/var` for
    // `/private/var`, a linked home), Start hoisted above it: the template
    // is found by its real path, which no path under the root respells, and
    // the reads file names it `../`-up from the root as spelled. One key.
    #[test]
    #[cfg(unix)]
    fn a_root_under_a_linked_ancestor_keys_a_hoisted_template_once() {
        let real = tmp("resolver-linked-ancestor").canonicalize().unwrap();
        let link = real.with_file_name(format!(
            "{}-link",
            real.file_name().unwrap().to_string_lossy()
        ));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let root = link.join("base/app");
        let (before, after) =
            resolver_keys_around_a_generation(&root, &link.join("base/node_modules"));
        let template = real.join("base/node_modules").join(RESOLVER_TEMPLATE);
        assert_eq!(
            crate::start_bundle::start_resolver_template(&root),
            Some(template.clone())
        );
        assert!(before.contains(&template), "{before:?}");
        assert!(same_files(&before, &after), "{before:?} vs {after:?}");
        assert!(seeded_entry_restores(&root));
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&real);
    }

    // The package.json and tsconfig nearest a module decide what its
    // imports name (`imports`, a nested project's `paths`), and only the
    // root's keyed the cached resolver: with `src/package.json` pointing
    // `#builder` at another module, the resolver came back from the cache as
    // it was.
    #[test]
    fn the_resolver_is_keyed_on_the_configs_nearest_the_modules_it_read() {
        let root = tmp("resolver-nearer-configs");
        let cache = root.join(".oj-cache");
        std::fs::create_dir_all(&cache).unwrap();
        let imports = |target: &str| {
            format!("{{ \"name\": \"inner\", \"imports\": {{ \"#builder\": \"./lib/{target}.ts\" }} }}\n")
        };
        write_app(
            &root,
            &[
                ("package.json", "{ \"name\": \"app\", \"type\": \"module\" }\n"),
                ("src/package.json", &imports("authed")),
                ("src/lib/authed.ts", BUILDER),
                ("src/lib/plain.ts", "export const authedFn = { handler() {} };\n"),
                (
                    "src/lib/fns.ts",
                    "import { authedFn } from \"#builder\";\nexport const first = authedFn.handler(async () => 1);\n",
                ),
                ("src/lib/deep/tsconfig.json", "{}\n"),
                ("src/lib/deep/x.ts", "export const x = 1;\n"),
                ("other/package.json", "{}\n"),
            ],
        );
        let maps = |cache: &Path| {
            resolver_text(cache).contains(&oj_compiler::server_fns::server_fn_id(
                "src/lib/fns.ts",
                "first",
            ))
        };
        let reads = cache.join(crate::start_bundle::server_fn_reads_file(true));
        assert!(!server_fn_resolver(&root, &cache, true).unwrap());
        assert!(maps(&cache));
        let inputs = server_fn_inputs(&root, &reads);
        assert!(inputs.contains(&root.join("src/package.json")));
        assert!(inputs.contains(&root.join("src/lib/deep/tsconfig.json")));
        assert!(
            !inputs.contains(&root.join("package.json")),
            "the store's own"
        );
        assert!(
            !inputs.contains(&root.join("other/package.json")),
            "above no module"
        );
        assert!(
            server_fn_resolver(&root, &cache, true).unwrap(),
            "unchanged: restored"
        );

        std::fs::write(root.join("src/package.json"), imports("plain")).unwrap();
        assert_eq!(
            trigger_of(&root, &cache, &["src/package.json"]),
            ServerFnTrigger::Scan
        );
        assert!(refresh_server_fn_resolver(
            &root,
            &cache,
            ServerFnTrigger::Scan,
            false
        ));
        assert!(!maps(&cache), "`#builder` names no builder now");
        std::fs::write(root.join("src/package.json"), imports("authed")).unwrap();
        assert!(refresh_server_fn_resolver(
            &root,
            &cache,
            ServerFnTrigger::Scan,
            false
        ));
        assert!(maps(&cache));

        assert_eq!(
            nearer_configs(&root, &[root.join("src/lib/deep/x.ts"), root.join("x.ts")]),
            [
                root.join("src/package.json"),
                root.join("src/lib/deep/tsconfig.json")
            ]
        );
        assert!(nearer_configs(&root, &[PathBuf::from("/elsewhere/a/x.ts")]).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    // The scan names a module it read through a symlinked directory of the
    // app where the module really is, and one imported in another letter
    // case than the disk has (a case-insensitive volume) as the import
    // spelled it. The watcher's path for either, through the link or as the
    // disk has it, is the module read.
    #[cfg(unix)]
    #[test]
    fn a_module_read_is_matched_by_its_real_path() {
        use ServerFnTrigger::{None, Scan};
        let (root, _) = aliased_builder_app("resolver-real-paths");
        let root = root.canonicalize().unwrap();
        let cache = root.join(".oj-cache");
        write_app(
            &root,
            &[
                ("kept/barrel.ts", "export * from \"@app/lib/authed\";\n"),
                ("kept/plain.ts", "export const plain = 1;\n"),
                (
                    "src/lib/linked.functions.ts",
                    "import { authedFn } from \"@app/linked/barrel\";\nexport const viaLink = authedFn.handler(async () => 1);\n",
                ),
            ],
        );
        std::os::unix::fs::symlink(root.join("kept"), root.join("src/linked")).unwrap();
        generate_server_fn_resolver(&root, &cache, true).unwrap();
        let reads =
            std::fs::read_to_string(cache.join(crate::start_bundle::server_fn_reads_file(true)))
                .unwrap();
        assert!(
            reads.lines().any(|line| line == "kept/barrel.ts"),
            "{reads}"
        );
        let trigger = |rels: &[&str]| trigger_of(&root, &cache, rels);
        assert_eq!(trigger(&["src/linked/barrel.ts"]), Scan);
        assert_eq!(trigger(&["kept/barrel.ts"]), Scan, "where it really is");
        assert_eq!(trigger(&["kept/plain.ts"]), None);
        assert_eq!(trigger(&["kept/barrel.json"]), None);
        assert_eq!(trigger(&["kept/gone/barrel.js"]), None, "no such directory");

        // Another letter case, where the volume takes one for the other.
        if root.join("src/lib/BARREL.ts").exists() {
            std::fs::write(
                root.join("src/lib/cased.functions.ts"),
                "import { authedFn } from \"@app/lib/Barrel\";\nexport const cased = authedFn.handler(async () => 1);\n",
            )
            .unwrap();
            std::fs::write(
                root.join("src/lib/aliased.functions.ts"),
                "export const first = 1;\n",
            )
            .unwrap();
            generate_server_fn_resolver(&root, &cache, true).unwrap();
            let reads = std::fs::read_to_string(
                cache.join(crate::start_bundle::server_fn_reads_file(true)),
            )
            .unwrap();
            assert!(
                reads.lines().any(|line| line == "src/lib/Barrel.ts"),
                "{reads}"
            );
            assert!(
                !reads.lines().any(|line| line == "src/lib/barrel.ts"),
                "{reads}"
            );
            assert_eq!(trigger(&["src/lib/barrel.ts"]), Scan);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // Which edits regenerate the resolver in dev: a file that may declare a
    // server function, a module the last scan read for an imported builder
    // (the builder's module, the barrel between), a deleted source file and
    // the files an import's resolution reads. A module no chain reached does
    // not, nor a style.
    #[test]
    fn a_dev_edit_regenerates_the_resolver_when_its_scan_read_the_file() {
        let (root, cache) = aliased_builder_app("resolver-trigger");
        generate_server_fn_resolver(&root, &cache, true).unwrap();
        let reads =
            std::fs::read_to_string(cache.join(crate::start_bundle::server_fn_reads_file(true)))
                .unwrap();
        assert_eq!(
            reads.lines().collect::<Vec<_>>(),
            ["src/lib/authed.ts", "src/lib/barrel.ts"]
        );
        let changed = |rel: &str| server_fn_inputs_changed(&root, &cache, &[root.join(rel)]);
        assert!(changed("src/lib/aliased.functions.ts"));
        assert!(changed("src/lib/authed.ts"));
        assert!(changed("src/lib/barrel.ts"));
        assert!(changed("src/lib/deleted.ts"));
        assert!(changed("tsconfig.json"));
        assert!(changed("tsconfig.app.json"));
        assert!(changed("package.json"));
        assert!(changed("src/tsconfig.json"));
        assert!(!changed("src/lib/plain.ts"));
        assert!(!changed("src/styles.css"));
        std::fs::write(root.join("components.json"), "{}\n").unwrap();
        assert!(!changed("components.json"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn list_src_ts_files_walks_all_of_src() {
        let root = tmp("srcwalk");
        let src = root.join("src");
        std::fs::create_dir_all(src.join("routes")).unwrap();
        std::fs::create_dir_all(src.join("lib")).unwrap();
        std::fs::write(src.join("routes").join("index.tsx"), "").unwrap();
        std::fs::write(src.join("lib").join("fns.ts"), "").unwrap();
        std::fs::write(src.join("lib").join("types.d.ts"), "").unwrap();
        std::fs::write(src.join("styles.css"), "").unwrap();
        let found = list_src_ts_files(&root);
        assert_eq!(found.len(), 3, "ts/tsx (incl. .d.ts) only: {found:?}");
    }

    #[test]
    fn list_route_files_missing_dir_is_empty() {
        let root = tmp("noroutes");
        assert!(list_route_files(&root.join("src/routes")).is_empty());
    }

    #[test]
    fn collect_headers_serializes_utf8_and_skips_non_utf8() {
        let mut h = header::HeaderMap::new();
        h.insert(
            "content-type",
            header::HeaderValue::from_static("text/html"),
        );
        h.insert("x-custom", header::HeaderValue::from_static("hello"));
        h.insert(
            "x-bin",
            header::HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
        );
        let out = collect_headers(&h);
        assert!(
            out.contains(&("content-type".to_string(), "text/html".to_string())),
            "{out:?}"
        );
        assert!(
            out.contains(&("x-custom".to_string(), "hello".to_string())),
            "{out:?}"
        );
        assert!(
            !out.iter().any(|(k, _)| k == "x-bin"),
            "non-utf8 value dropped: {out:?}"
        );
    }

    #[test]
    fn a_relative_config_path_resolves_against_the_app_root() {
        let root = Path::new("/srv/app");
        assert_eq!(
            config_path(root, Some(PathBuf::from("build/vite.config.mjs"))),
            Some(PathBuf::from("/srv/app/build/vite.config.mjs")),
        );
        assert_eq!(
            config_path(root, Some(PathBuf::from("/out/vite.config.mjs"))),
            Some(PathBuf::from("/out/vite.config.mjs")),
        );
        assert_eq!(config_path(root, None), None);
    }

    #[test]
    fn configured_start_server_entry_reads_the_start_alias_for_app_files_only() {
        let root = std::env::temp_dir().join(format!("oj-start-entry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/@tanstack/react-start/dist")).unwrap();
        std::fs::write(root.join("src/ssr-entry.ts"), "export default {};").unwrap();
        std::fs::write(
            root.join("node_modules/@tanstack/react-start/dist/server-entry.js"),
            "",
        )
        .unwrap();
        let cfg = |target: &str| -> oj_config::OjConfig {
            serde_json::from_str(&format!(
                r#"{{"resolve":{{"alias":{{"virtual:tanstack-start-server-entry":"{}"}}}}}}"#,
                target.replace('\\', "/")
            ))
            .unwrap()
        };
        let app = root.join("src/ssr-entry.ts");
        assert_eq!(
            configured_start_server_entry(&cfg(&app.to_string_lossy()), &root),
            Some(app.canonicalize().unwrap()),
            "an app file named by the Start alias is the server entry"
        );
        assert!(
            configured_start_server_entry(&cfg("src/ssr-entry.ts"), &root).is_some(),
            "root-relative works too"
        );
        let pkg = root.join("node_modules/@tanstack/react-start/dist/server-entry.js");
        assert_eq!(
            configured_start_server_entry(&cfg(&pkg.to_string_lossy()), &root),
            None,
            "Start's own default entry is not an app entry"
        );
        assert_eq!(
            configured_start_server_entry(&cfg("src/missing.ts"), &root),
            None
        );
        let none: oj_config::OjConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(configured_start_server_entry(&none, &root), None);
        let env_scoped: oj_config::OjConfig = serde_json::from_str(&format!(
            r#"{{"environments":{{"ssr":{{"resolve":{{"alias":{{"virtual:tanstack-start-server-entry":"{}"}}}}}}}}}}"#,
            app.to_string_lossy().replace('\\', "/")
        ))
        .unwrap();
        // Start publishes the alias at the top level; Vite 8 ignores an
        // environment's own resolve.alias.
        assert_eq!(
            configured_start_server_entry(&env_scoped, &root),
            None,
            "environments.ssr.resolve.alias does not count"
        );
    }

    // Vite: with the worker rendering the documents from TanStack's own
    // manifest, the page runs the client module graph, and an edit reaches it
    // as that graph's HMR update; the worker environment's own update never
    // reloads the page.
    #[test]
    fn worker_documents_leave_client_edits_to_the_page_hmr() {
        let unbundled = RunSignals {
            unbundled: true,
            ..Default::default()
        };
        for edit in [
            RunSignals {
                server_signals: true,
                ..unbundled
            },
            RunSignals {
                server_fn_changed: true,
                server_signals: true,
                ..unbundled
            },
        ] {
            assert!(
                !reloads_browser(edit),
                "an edit the page's own HMR applies reloaded it"
            );
        }
        // The generated route tree never reaches that HMR (the watcher drops
        // its writes), so a route-set change still reloads.
        assert!(reloads_browser(RunSignals {
            regen_changed: true,
            ..unbundled
        }));
    }

    #[test]
    fn bundle_pages_reload_for_what_no_hot_update_carried() {
        let base = RunSignals::default();
        assert!(!reloads_browser(RunSignals {
            hot: true,
            bundled: true,
            server_signals: true,
            ..base
        }));
        assert!(reloads_browser(RunSignals {
            bundled: true,
            ..base
        }));
        assert!(reloads_browser(RunSignals {
            server_signals: true,
            ..base
        }));
        assert!(reloads_browser(RunSignals {
            hot: true,
            server_fn_changed: true,
            ..base
        }));
        assert!(!reloads_browser(RunSignals {
            bundled: true,
            bundle_failed: true,
            ..base
        }));
        assert!(
            !reloads_browser(base),
            "a change outside every graph reloads nothing"
        );
    }

    // Vite's `update` payload, one entry per changed file: what the editor
    // counts, with the stamp it reads the server's send time from.
    #[test]
    fn the_editors_update_names_each_changed_file_once() {
        let root = Path::new("/app");
        let tree = Path::new("/app/src/routeTree.gen.ts");
        let frame = editor_update_frame(
            root,
            tree,
            &[
                PathBuf::from("/app/src/b.tsx"),
                PathBuf::from("/app/src/styles.css"),
                PathBuf::from("/app/src/b.tsx"),
                PathBuf::from("/outside/lib.ts"),
                // Regenerated beside the edit, never an update of its own.
                PathBuf::from("/app/src/routeTree.gen.ts"),
            ],
        )
        .expect("files to name");
        let before = oj_server::hmr_now();
        let frames: Vec<serde_json::Value> = frame
            .frames()
            .iter()
            .map(|f| serde_json::from_str(f).unwrap())
            .collect();
        // One frame per file, as Vite sends one per watcher event.
        let entries: Vec<(&str, &str)> = frames
            .iter()
            .map(|f| {
                assert_eq!(f["type"], "update");
                assert_eq!(f["ojStart"], true, "not for a page on oj's client");
                let updates = f["updates"].as_array().unwrap();
                assert_eq!(updates.len(), 1, "{f}");
                assert_eq!(updates[0]["acceptedPath"], updates[0]["path"]);
                (
                    updates[0]["type"].as_str().unwrap(),
                    updates[0]["path"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            entries,
            [
                ("js-update", "/src/b.tsx"),
                ("css-update", "/src/styles.css"),
                ("js-update", "/@fs/outside/lib.ts"),
            ]
        );
        // Each stamped on its own when the files were named, not when the
        // frames were made.
        let stamps: Vec<u64> = frames
            .iter()
            .map(|f| f["updates"][0]["timestamp"].as_u64().unwrap())
            .collect();
        assert!(stamps.windows(2).all(|w| w[0] < w[1]), "{stamps:?}");
        assert!(stamps[0] > 0 && stamps[2] < before, "{stamps:?} {before}");
        assert!(
            editor_update_frame(root, tree, &[PathBuf::from("/app/src/routeTree.gen.ts")])
                .is_none(),
            "nothing to name, no frame"
        );
        let tree = Path::new("/app/src/tree.gen.ts");
        assert!(
            editor_update_frame(root, tree, &[tree.to_path_buf()]).is_none(),
            "the tree under its configured name: nothing to name"
        );
    }
}

#[cfg(test)]
mod native_route_tree_tests {
    use super::*;

    #[test]
    fn the_native_generator_takes_the_router_generator_minors_it_was_checked_against() {
        assert!(native_route_tree_version("1.167.41"));
        assert!(native_route_tree_version("1.168.43"));
        assert!(
            !native_route_tree_version("1.169.0"),
            "past the checked minors"
        );
        assert!(!native_route_tree_version("1.170.0-alpha.1"));
        assert!(!native_route_tree_version("2.0.0"));
        assert!(!native_route_tree_version("1.166.9"));
        assert!(!native_route_tree_version("1.99.0"));
        assert!(!native_route_tree_version("next"));
        assert!(!native_route_tree_version(""));
    }

    fn routes(root: &Path, start: Option<&str>) -> RoutePaths {
        RoutePaths {
            dir: root.join("src/routes"),
            tree: root.join("src/routeTree.gen.ts"),
            options: None,
            virtual_config: false,
            entries: crate::start_bundle::StartEntries {
                router: root.join("src/router.tsx"),
                start: start.map(|s| root.join(s)),
            },
        }
    }

    #[test]
    fn the_footer_names_the_router_entry_and_the_start_entry_when_there_is_one() {
        let root = Path::new("/app");
        assert_eq!(
            route_tree_module_declaration(root, &routes(root, None)),
            [
                "import type { getRouter } from './router.tsx'",
                "import type { createStart } from '@tanstack/react-start'",
                "declare module '@tanstack/react-start' {",
                "  interface Register {",
                "    ssr: true",
                "    router: Awaited<ReturnType<typeof getRouter>>",
                "  }",
                "}",
            ]
            .join("\n")
        );
        assert_eq!(
            route_tree_module_declaration(root, &routes(root, Some("src/start.ts"))),
            [
                "import type { getRouter } from './router.tsx'",
                "import type { startInstance } from './start.ts'",
                "declare module '@tanstack/react-start' {",
                "  interface Register {",
                "    ssr: true",
                "    router: Awaited<ReturnType<typeof getRouter>>",
                "    config: Awaited<ReturnType<typeof startInstance.getOptions>>",
                "  }",
                "}",
            ]
            .join("\n")
        );
    }

    #[test]
    fn the_footer_import_climbs_out_of_a_nested_tree_directory() {
        let root = Path::new("/app");
        let mut r = routes(root, None);
        r.tree = root.join("src/routes/routeTree.gen.ts");
        r.entries.router = root.join("app/router.ts");
        assert!(route_tree_module_declaration(root, &r)
            .starts_with("import type { getRouter } from '../../app/router.ts'"));
    }

    /// The generator config the generate script builds: Start's paths and
    /// footer inline, the router options spread, the splitter's left out.
    #[test]
    fn the_native_config_follows_the_generate_script() {
        let root = std::env::temp_dir().join(format!("oj-native-rtc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("node_modules/@tanstack/router-generator")).unwrap();
        std::fs::write(
            root.join("node_modules/@tanstack/router-generator/package.json"),
            r#"{"name":"@tanstack/router-generator","version":"1.167.41"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("tsr.config.json"),
            r#"{"semicolons":true,"routesDirectory":"./elsewhere"}"#,
        )
        .unwrap();
        let mut r = routes(&root, None);
        r.options = Some(
            r#"{"quoteStyle":"double","routeTreeFileFooter":["// app"],"codeSplittingOptions":{"defaultBehavior":[]}}"#
                .to_string(),
        );
        let config = native_route_tree_config(&root, &r).expect("a supported config");
        assert_eq!(
            config.routes_directory,
            root.join("src/routes").to_string_lossy()
        );
        assert!(config.semicolons, "tsr.config.json's own options hold");
        assert_eq!(
            config.quote_style,
            oj_route_tree::config::QuoteStyle::Double
        );
        assert_eq!(
            config.route_tree_file_footer.len(),
            2,
            "oj's declaration, then the app's"
        );
        assert!(config.route_tree_file_footer[0].starts_with("import type { getRouter }"));
        assert_eq!(config.route_tree_file_footer[1], "// app");

        std::fs::write(
            root.join("node_modules/@tanstack/router-generator/package.json"),
            r#"{"name":"@tanstack/router-generator","version":"1.160.0"}"#,
        )
        .unwrap();
        assert_eq!(
            native_route_tree_config(&root, &r).err().as_deref(),
            Some("1.160.0 installed; oj's generator follows 1.167 through 1.168"),
            "an older generator keeps the package's"
        );
        std::fs::write(
            root.join("node_modules/@tanstack/router-generator/package.json"),
            r#"{"name":"@tanstack/router-generator","version":"1.169.0"}"#,
        )
        .unwrap();
        assert!(
            native_route_tree_config(&root, &r).is_err(),
            "a generator past the checked minors keeps the package's"
        );
        std::fs::remove_dir_all(root.join("node_modules/@tanstack/router-generator")).unwrap();
        assert_eq!(
            native_route_tree_config(&root, &r).err().as_deref(),
            Some("version unknown"),
            "no copy to read keeps the package's"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The native config is kept between generations and built again when
    /// what it was made from moved: the generator's package.json, a copy
    /// installed nearer the root, tsr.config.json, Start's paths and options.
    #[test]
    fn the_cached_native_config_follows_its_inputs() {
        let workspace = std::env::temp_dir().join(format!("oj-native-memo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&workspace);
        let root = workspace.join("apps/web");
        std::fs::create_dir_all(root.join("src/routes")).unwrap();
        let generator = |dir: &Path, version: &str| {
            let dir = dir.join("node_modules/@tanstack/router-generator");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("package.json"),
                format!(r#"{{"name":"@tanstack/router-generator","version":"{version}"}}"#),
            )
            .unwrap();
        };
        let r = routes(&root, None);
        assert_eq!(
            cached_native_route_tree_config(&root, &r).err().as_deref(),
            Some("version unknown")
        );
        generator(&workspace, "1.167.41");
        let config = cached_native_route_tree_config(&root, &r)
            .expect("a hoisted copy oj's generator follows");
        assert!(!config.semicolons);

        generator(&root, "1.16.0");
        assert_eq!(
            cached_native_route_tree_config(&root, &r).err().as_deref(),
            Some("1.16.0 installed; oj's generator follows 1.167 through 1.168"),
            "a copy installed at the root shadows the hoisted one"
        );
        std::fs::remove_dir_all(root.join("node_modules")).unwrap();
        assert!(
            cached_native_route_tree_config(&root, &r).is_ok(),
            "removed again: the hoisted copy"
        );

        std::fs::write(root.join("tsr.config.json"), r#"{"semicolons":true}"#).unwrap();
        assert!(
            cached_native_route_tree_config(&root, &r)
                .expect("still supported")
                .semicolons,
            "tsr.config.json appeared: the config reads it"
        );

        let mut other = r.clone();
        other.options = Some(r#"{"quoteStyle":"double"}"#.to_string());
        assert_eq!(
            cached_native_route_tree_config(&root, &other)
                .unwrap()
                .quote_style,
            oj_route_tree::config::QuoteStyle::Double,
            "other options: another config"
        );
        assert_ne!(
            cached_native_route_tree_config(&root, &r)
                .unwrap()
                .quote_style,
            oj_route_tree::config::QuoteStyle::Double,
            "the config is the one made for the paths and options asked"
        );

        std::fs::write(
            workspace.join("node_modules/@tanstack/router-generator/package.json"),
            r#"{"name":"@tanstack/router-generator","version":"1.1.0"}"#,
        )
        .unwrap();
        assert!(
            cached_native_route_tree_config(&root, &r).is_err(),
            "the hoisted package.json rewritten: the version is read again"
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// The line for the package's generator is news once per reason: not on
    /// every generation of a dev server, again after oj's generator took the
    /// tree back, and for another reason.
    #[test]
    fn the_package_generator_is_said_once_per_reason() {
        let mut said = None;
        assert_eq!(
            package_generator_news(&mut said, None),
            None,
            "oj's generator"
        );
        let line = package_generator_news(&mut said, Some("version unknown"));
        assert_eq!(
            line.as_deref(),
            Some("  oj start: route tree by @tanstack/router-generator (version unknown)")
        );
        assert_eq!(
            package_generator_news(&mut said, Some("version unknown")),
            None,
            "the next generation, same reason"
        );
        assert!(
            package_generator_news(&mut said, Some("routes/a.tsx: exports a root route")).is_some(),
            "another reason"
        );
        assert_eq!(package_generator_news(&mut said, None), None);
        assert!(
            package_generator_news(&mut said, Some("routes/a.tsx: exports a root route")).is_some(),
            "after oj's generator ran, the package's is news again"
        );
    }

    /// The version that counts is the copy the generate script would import:
    /// the one Node resolves from the app root (its own `node_modules`, or
    /// an ancestor's, where a workspace hoists it), and down Start's import
    /// chain only when none has it (a strict layout).
    #[test]
    fn the_generator_version_is_the_copy_the_generate_script_imports() {
        let workspace = std::env::temp_dir().join(format!("oj-native-rtv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&workspace);
        let root = workspace.join("apps/web");
        let pkg = |dir: &Path, name: &str, version: &str| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(
                dir.join("package.json"),
                format!(r#"{{"name":"{name}","version":"{version}"}}"#),
            )
            .unwrap();
        };
        let nm = root.join("node_modules/@tanstack");
        assert_eq!(installed_router_generator_version(&root), None);
        let react_start = nm.join("react-start");
        pkg(&react_start, "@tanstack/react-start", "1.168.61");
        let core = react_start.join("node_modules/@tanstack/start-plugin-core");
        pkg(&core, "@tanstack/start-plugin-core", "1.171.50");
        let plugin = core.join("node_modules/@tanstack/router-plugin");
        pkg(&plugin, "@tanstack/router-plugin", "1.168.43");
        pkg(
            &plugin.join("node_modules/@tanstack/router-generator"),
            "@tanstack/router-generator",
            "1.168.0",
        );
        assert_eq!(
            installed_router_generator_version(&root).as_deref(),
            Some("1.168.0"),
            "the chain's copy when the root has none"
        );
        pkg(
            &nm.join("router-generator"),
            "@tanstack/router-generator",
            "1.165.0",
        );
        assert_eq!(
            installed_router_generator_version(&root).as_deref(),
            Some("1.165.0"),
            "the root's copy shadows the chain's, as it does for the script"
        );
        std::fs::remove_dir_all(nm.join("router-generator")).unwrap();
        pkg(
            &workspace.join("node_modules/@tanstack/router-generator"),
            "@tanstack/router-generator",
            "1.169.0",
        );
        assert_eq!(
            installed_router_generator_version(&root).as_deref(),
            Some("1.169.0"),
            "a copy hoisted to the workspace root is the one Node resolves from the app"
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// `disableLogging` silences the generator's warnings (a deprecated
    /// `.component.tsx` piece here), as it does the package's logger.
    #[test]
    fn disable_logging_keeps_the_generator_warnings_quiet() {
        let root = std::env::temp_dir().join(format!("oj-native-rtq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let routes = root.join("src/routes");
        std::fs::create_dir_all(&routes).unwrap();
        std::fs::write(
            routes.join("__root.tsx"),
            "import { createRootRoute } from '@tanstack/react-router'\n\
             export const Route = createRootRoute({})\n",
        )
        .unwrap();
        std::fs::write(
            routes.join("foo.tsx"),
            "import { createFileRoute } from '@tanstack/react-router'\n\
             export const Route = createFileRoute('/foo')({})\n",
        )
        .unwrap();
        std::fs::write(
            routes.join("foo.component.tsx"),
            "export const component = () => null\n",
        )
        .unwrap();
        let load = |disable: bool| {
            let mut inline = serde_json::Map::new();
            inline.insert("disableLogging".into(), serde_json::Value::Bool(disable));
            oj_route_tree::Config::load(&inline, &root.to_string_lossy()).unwrap()
        };
        let config = load(false);
        let output = oj_route_tree::generate(&root.to_string_lossy(), &config).unwrap();
        assert!(
            native_route_tree_warnings(&output.warnings, &config)
                .iter()
                .any(|w| w.contains("deprecated")),
            "{:?}",
            output.warnings
        );
        assert!(native_route_tree_warnings(&output.warnings, &load(true)).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    // The generator's outputs land whole: written to the package's temp
    // directory and renamed into place (a new inode each time, no temp file
    // left behind), never truncated and filled where a reader can see it.
    #[test]
    fn the_outputs_are_written_through_a_temp_file_and_renamed_into_place() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("oj-write-whole-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let tree = root.join("src/routeTree.gen.ts");
        write_whole(&root, &tree, "one\n").unwrap();
        let first = std::fs::metadata(&tree).unwrap().ino();
        write_whole(&root, &tree, "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&tree).unwrap(), "two\n");
        assert_ne!(
            std::fs::metadata(&tree).unwrap().ino(),
            first,
            "the file was written in place, not renamed into place"
        );
        let tmp = root.join(".tanstack/tmp");
        assert_eq!(
            std::fs::read_dir(&tmp).unwrap().count(),
            0,
            "a temp file was left"
        );
        assert_eq!(
            std::fs::read_dir(tree.parent().unwrap()).unwrap().count(),
            1,
            "a temp file was left beside the tree"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // The target's mode carries over to the file renamed into its place, as
    // the package's `safeFileWrite` carries it: a tree readable by its owner
    // alone stays so.
    #[test]
    fn a_target_keeps_its_mode_when_written_whole() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("oj-write-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let tree = root.join("src/routeTree.gen.ts");
        write_whole(&root, &tree, "one\n").unwrap();
        std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_whole(&root, &tree, "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&tree).unwrap(), "two\n");
        assert_eq!(
            std::fs::metadata(&tree).unwrap().permissions().mode() & 0o777,
            0o600,
            "the write took the temp file's mode"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // The generated tree is the watcher's to ignore under whatever name
    // `generatedRouteTree` gives it: its path, not the default name, decides.
    // Before, a tree named src/tree.gen.ts was a relevant change: oj's own
    // write of it was a batch announced to the editor and run by the worker,
    // and one whose event came alone was dropped without its done frame.
    #[test]
    fn the_configured_tree_is_never_a_relevant_change_whatever_its_name() {
        let tree = Path::new("/app/src/tree.gen.ts");
        assert!(!watch_relevant(tree, tree));
        assert!(watch_relevant(Path::new("/app/src/routes/tree.tsx"), tree));
        assert!(watch_relevant(Path::new("/app/src/tree.ts"), tree));
        // The default name stays ignored wherever the tree is configured.
        assert!(!watch_relevant(
            Path::new("/app/src/routeTree.gen.ts"),
            tree
        ));
        assert!(!watch_relevant(
            Path::new("/app/src/routes/.tanstack/tmp/oj-1-2-tree.gen.ts"),
            tree
        ));
    }

    // A temp file the root's temp directory cannot stage (the target on
    // another mount) goes under a `.tanstack` directory beside the target:
    // a path the watcher ignores, gone again once the file is in place.
    #[test]
    fn the_fallback_temp_file_is_one_the_watcher_ignores() {
        let routes = Path::new("/app/src/routes");
        let dir = write_whole_fallback_dir(&routes.join("about.tsx")).unwrap();
        assert_eq!(dir, routes.join(".tanstack/tmp"));
        let tree = Path::new("/app/src/routeTree.gen.ts");
        assert!(!watch_relevant(&dir.join("oj-1-2-about.tsx"), tree));
        assert!(!watch_relevant(&dir.join("oj-1-3-routeTree.gen.ts"), tree));
        // Provoked where the box has a second mount to put the target on.
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = std::env::temp_dir().join(format!("oj-write-mount-{}", std::process::id()));
        let other = Path::new("/dev/shm");
        let same_mount = |a: &Path, b: &Path| {
            std::fs::metadata(a).map(|m| m.dev()).ok() == std::fs::metadata(b).map(|m| m.dev()).ok()
        };
        if !other.is_dir() || same_mount(other, &std::env::temp_dir()) {
            return;
        }
        let far = other.join(format!("oj-write-mount-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&far);
        let tree = far.join("src/routeTree.gen.ts");
        write_whole(&root, &tree, "one\n").unwrap();
        std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_whole(&root, &tree, "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&tree).unwrap(), "two\n");
        assert_eq!(
            std::fs::metadata(&tree).unwrap().permissions().mode() & 0o777,
            0o600,
            "the fallback took the temp file's mode"
        );
        assert_eq!(
            std::fs::read_dir(tree.parent().unwrap()).unwrap().count(),
            1,
            "something was left beside the tree"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&far);
    }

    // A tree that reads other than the last generation left it was edited
    // by hand; the same bytes again (oj's own write, a restore) were not,
    // and nothing counts before a generation recorded the tree. The tree is
    // recorded from the text written, and read back for the comparison.
    #[test]
    fn a_tree_reading_other_than_generated_counts_as_edited() {
        let root = std::env::temp_dir().join(format!("oj-tree-edited-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        let tree = root.join("src/routeTree.gen.ts");
        let generated = "export const routeTree = 1\n";
        std::fs::write(&tree, generated).unwrap();
        let dev = DevRouteTree::default();
        assert!(!dev.tree_recorded(), "before any generation");
        assert!(!dev.tree_edited(&tree), "before any generation");
        dev.status.lock().unwrap().tree_hash = Some(bytes_hash(generated.as_bytes()));
        assert!(dev.tree_recorded());
        assert!(!dev.tree_edited(&tree), "as generated");
        std::fs::write(&tree, "export const routeTree = 2\n").unwrap();
        assert!(dev.tree_edited(&tree), "edited by hand");
        std::fs::write(&tree, generated).unwrap();
        assert!(!dev.tree_edited(&tree), "the generated bytes again");
        let _ = std::fs::remove_dir_all(&root);
    }

    // The worker's batch keeps the tree's own event only for a hand edit:
    // oj's write of the tree (the bytes the generation recorded) is no change
    // and leaves the batch, whatever else the batch names.
    #[test]
    fn the_workers_batch_keeps_the_tree_only_when_it_was_edited() {
        let root = std::env::temp_dir().join(format!("oj-tree-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/routes")).unwrap();
        let tree = root.join("src/routeTree.gen.ts");
        let about = root.join("src/routes/about.tsx");
        let generated = "export const routeTree = 1\n";
        std::fs::write(&tree, generated).unwrap();
        let dev = DevRouteTree::default();
        let mut paths = vec![tree.clone()];
        assert!(!without_own_tree_write(&mut paths, &tree, &dev));
        assert!(paths.is_empty(), "before any generation: {paths:?}");
        dev.status.lock().unwrap().tree_hash = Some(bytes_hash(generated.as_bytes()));
        let mut paths = vec![tree.clone(), about.clone()];
        assert!(!without_own_tree_write(&mut paths, &tree, &dev));
        assert_eq!(
            paths,
            vec![about.clone()],
            "oj's own write stayed in the batch"
        );
        let mut paths = vec![about.clone()];
        assert!(!without_own_tree_write(&mut paths, &tree, &dev));
        assert_eq!(paths, vec![about], "a batch without the tree changed");
        std::fs::write(&tree, "export const routeTree = 2\n").unwrap();
        let mut paths = vec![tree.clone()];
        assert!(without_own_tree_write(&mut paths, &tree, &dev));
        assert_eq!(paths, vec![tree], "the hand edit left the batch");
        let _ = std::fs::remove_dir_all(&root);
    }
}
