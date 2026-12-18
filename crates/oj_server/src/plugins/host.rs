use super::*;
use std::sync::Arc;

/// The host's own plugin container: the environment it boots in.
pub(crate) const MAIN_CONTAINER: u32 = 0;

/// The engine's answer to a group's `name` batch of a chunking pass it holds
/// nothing of, when the batch does not start the pass over (plugin-host.mjs,
/// `callStartFnBatch`): the pass's earlier infos went to an engine respawned
/// since.
pub const STALE_CHUNK_INFOS: &str = "oj: the chunking pass's module infos are not on this engine";

/// What a group's `name` batch is to its chunking pass, for the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkPass {
    /// A later batch of a pass the engine holds.
    Continue,
    /// The batch starts the pass over for the engine, which holds from then
    /// on what this batch and the ones after it carry.
    Start,
    /// [`ChunkPass::Start`], of a bundle whose hooks ran on an engine since
    /// respawned: what they said of the modules (`meta`,
    /// `moduleSideEffects`) went with it, and `getModuleInfo` says so when
    /// either is read.
    StartHooksLost,
}

impl ChunkPass {
    fn as_str(self) -> &'static str {
        match self {
            ChunkPass::Continue => "continue",
            ChunkPass::Start => "start",
            ChunkPass::StartHooksLost => "start-hooks-lost",
        }
    }
}
/// The first id of the containers [`PluginHost::open_environment_container`]
/// opens; worker containers count up from 1 below it.
const ENVIRONMENT_CONTAINERS: u32 = 1 << 20;

/// A handle on one plugin container of a plugin host: the host's own
/// (MAIN_CONTAINER), or a worker bundle's ([`PluginHost::open_worker_container`]).
/// Every container lives in the one engine and realm the host runs.
/// What `experimental.renderBuiltUrl` answered for one output file (see
/// [`PluginHost::render_built_url`]): the URL as a string, a runtime
/// expression that evaluates to it in a chunk, or an override of whether
/// the URL is written relative to its host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderedUrl {
    Url(String),
    Runtime(String),
    Relative(bool),
}

pub struct PluginHost {
    pub(crate) core: std::sync::Arc<HostCore>,
    /// The container this handle's hook calls address.
    pub(crate) container: u32,
    /// A worker container's engine generation: a revived engine numbers its
    /// containers afresh, so the handle answers nothing past it. `None` for
    /// the host's own container, which every generation re-creates.
    generation: Option<u64>,
    /// Live hook plan: starts fail-open, overwritten only by a successful fetch,
    /// reverts to fail-open on engine respawn; a failed fetch is never cached.
    hook_plan: std::sync::RwLock<BuildHookPlan>,
    hook_plan_fetched: std::sync::atomic::AtomicBool,
    hook_plan_prime_started: std::sync::atomic::AtomicBool,
    /// Bumped by every reset: a fetch that began before one (a revive's
    /// refetch racing an environment switch) answered for the old plugin set
    /// and must not land.
    hook_plan_epoch: std::sync::atomic::AtomicU64,
    /// Whether this container's plugins have `watchChange` / `hotUpdate`,
    /// fetched with the hook plan; true until fetched (an HMR dispatch is
    /// never skipped by mistake).
    watch_change: std::sync::atomic::AtomicBool,
    hot_update: std::sync::atomic::AtomicBool,
    /// The environment containers declared at spawn (the host's own handle
    /// only): opened by the host's own init, before its configureServer.
    declared: std::sync::OnceLock<Vec<(String, std::sync::Arc<PluginHost>)>>,
}

/// A plugin host's engine and its lifecycle (boot, pushes, revive), shared by
/// every container on it.
pub(crate) struct HostCore {
    /// Engine hosting plugin-host.mjs; an Option so `declare_gone`/`shutdown` can
    /// take + abandon it. A thread wedged in NATIVE code leaks with its isolate.
    engine: Mutex<Option<std::sync::Arc<oj_js::JsEngine>>>,
    /// The plugin-host.mjs path on disk, the module every hook call targets.
    host_module: String,
    /// Wired once at server boot (the reader clones per push, lock-free).
    ws_out: std::sync::OnceLock<tokio::sync::broadcast::Sender<String>>,
    /// `{ ojServer: { action, ... } }` pushes from the host: a plugin invalidating
    /// a module via server.moduleGraph, or server.restart(). Wired once.
    server_events: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<serde_json::Value>>,
    /// Server events pushed before `server_events` is wired (a plugin's
    /// configureServer or configResolved runs during the host's init: its
    /// `server.watcher.add`), handed over when it is.
    early_server_events: Mutex<Vec<serde_json::Value>>,
    /// The host's async reverse RPC (`{ rpc, method, args, container }`
    /// pushes), routed to the asking container's handler, which answers with
    /// [`PluginHost::rpc_reply`].
    rpc_routes: Mutex<std::collections::HashMap<u32, tokio::sync::mpsc::UnboundedSender<HostRpc>>>,
    /// Host's `{ ojServeInfo }` push: None until top-level init completes; late
    /// subscribers can still activate the middleware path.
    serve_info_push: tokio::sync::watch::Sender<Option<ServeInfo>>,
    /// Host finished top-level init: flipped by the serve-info push, `{ ojInit }`,
    /// or the first hook reply. Hook calls gate on this; see `call`.
    initialized: tokio::sync::watch::Sender<bool>,
    /// Host is gone (engine thread exited, init failed, or declared wedged): fail
    /// calls fast. A watch so waiters select on the death instead of polling.
    pub(crate) host_gone: tokio::sync::watch::Sender<bool>,
    /// When the CURRENT generation spawned (reset by a revive); the init warn
    /// bound reporting tools consult is measured from here.
    spawned: Mutex<tokio::time::Instant>,
    /// Wedge EVIDENCE, not a call gate: true when a full stall window passed
    /// with no milestone, false again on progress. Calls never consult it; waiters do.
    init_failed: tokio::sync::watch::Sender<bool>,
    /// Count of `{ ojResyncDone }` pushes (a resync EXECUTED; the ack only means
    /// enqueued). A counter so a completion landing before the wait starts is never missed.
    resync_done: tokio::sync::watch::Sender<u64>,
    /// Count of `{ ojInitProgress }` pushes (init milestones). The stall monitor
    /// measures its wedge window from the LAST milestone, so a slow but progressing boot is never wedged.
    init_progress_seen: tokio::sync::watch::Sender<u64>,
    /// How often a call waiting on a running hook probes the engine for
    /// liveness (and logs progress); never a budget the hook must finish
    /// within. Tests compress it.
    probe_wait: std::time::Duration,
    /// The last probe's verdict and when it came: the calls waiting at the
    /// same time share it instead of each pinging the host (see `probe`).
    probe_gate: tokio::sync::Mutex<Option<(tokio::time::Instant, ProbeVerdict)>>,
    /// Last "still initializing" progress line, so concurrent init-gated calls
    /// print one line per interval, not one each.
    init_progress: Mutex<std::time::Instant>,
    /// Everything a respawn needs to boot a fresh generation (boot seed, root,
    /// stall window), snapshotted at spawn: a respawn boots the same host on a fresh isolate.
    boot: BootContext,
    /// Revive budget and engine GENERATION under one lock: a death report about
    /// a replaced engine is stale and must not kill the freshly revived host.
    pub(crate) revive: Mutex<ReviveState>,
    /// Set by `shutdown()`: retired on purpose, must never be revived.
    shut_down: std::sync::atomic::AtomicBool,
    /// The module hooks in flight, by container, hook and arguments: a
    /// second identical call while one runs awaits the same run instead of
    /// starting another, as Vite's `transformRequest` hands a request for a
    /// url already being transformed that pending request
    /// (`environment._pendingRequests`). Pages that load the same sheet or
    /// module at once run its plugins once.
    ///
    /// The key carries the count of changes the host had heard of when
    /// the run began (`changes`), so a call made after a change never
    /// shares a run begun before it: a virtual module's `load` is keyed by
    /// id alone, and a run that read the files before an edit would have
    /// handed its stale answer to a caller arriving after it. Vite keeps
    /// the same rule per module, comparing the pending request's timestamp
    /// with the module's `lastInvalidationTimestamp` (`transformRequest`).
    ///
    /// Keyed by the call's subject (container, hook, module id, phase), so
    /// a lookup hashes a path, never the source; the runs under a subject
    /// are told apart by their whole arguments, compared only when two
    /// calls on one module overlap.
    in_flight: Mutex<std::collections::HashMap<std::sync::Arc<InFlightSubject>, Vec<InFlightRun>>>,
    /// How many changes the host has heard of: a watched file's event
    /// (`watcherEvents`, `watchChange`, `hotUpdate`) or a plugin
    /// invalidating a module through the server's module graph. Read into
    /// every shared run's key; see `in_flight`.
    changes: std::sync::atomic::AtomicU64,
    /// Weak self-handle so `&self` methods can hand a fresh generation's tasks their `Arc`s.
    self_ref: std::sync::OnceLock<std::sync::Weak<HostCore>>,
    /// The handle on the host's own container, whose hook plan a respawn resets.
    main: std::sync::OnceLock<std::sync::Weak<PluginHost>>,
    /// The environment containers opened on this host, as each boot reopens
    /// them (their specs ride the boot seed), with the handles whose hook
    /// plans a respawn resets.
    pub(crate) environments: Mutex<Vec<(serde_json::Value, std::sync::Weak<PluginHost>)>>,
    /// Environment containers discarded while no engine was up to drop
    /// them (`discard_environment_container`): an engine being respawned
    /// then may have taken one from its seed already.
    pub(crate) discarded: Mutex<std::collections::HashSet<u32>>,
    next_environment: std::sync::atomic::AtomicU32,
}

/// The dev listener's bound (port, interface): hosts booting after the bind
/// read it in `ignite`; hosts already up are announced via [`LIVE_HOSTS`].
pub(crate) static DEV_LISTENER: Mutex<Option<(u16, String)>> = Mutex::new(None);
/// Every spawned host, weakly: the bind-time announce must reach hosts booted
/// before the listener existed (the normal boot order).
pub(crate) static LIVE_HOSTS: Mutex<Vec<std::sync::Weak<HostCore>>> = Mutex::new(Vec::new());

/// The mark a plugin host puts on a request it hands oj's listener itself
/// (`x-oj-plugin-host-origin`): a value of this process's own, announced to
/// the host with the listener, so a client of the dev server cannot put it
/// on a request of its own and skip the plugins' middlewares.
pub fn plugin_host_origin_token() -> &'static str {
    static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TOKEN.get_or_init(|| {
        let mut bytes = [0u8; 16];
        if getrandom::fill(&mut bytes).is_err() {
            let seed = format!(
                "{}:{:?}:{:p}",
                std::process::id(),
                std::time::SystemTime::now(),
                &bytes
            );
            bytes.copy_from_slice(&blake3::hash(seed.as_bytes()).as_bytes()[..16]);
        }
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    })
}

/// Dev listener bound: remember for hosts yet to boot, tell every live one.
/// The stub `httpServer` emits "listening" only on this signal (Vite parity: the socket really accepts).
pub fn dev_listener_bound(port: u16, interface: &str) {
    *DEV_LISTENER.lock().unwrap() = Some((port, interface.to_string()));
    LIVE_HOSTS.lock().unwrap().retain(|w| match w.upgrade() {
        Some(host) => {
            host.announce_dev_listener(port, interface);
            true
        }
        None => false,
    });
}

impl PluginHost {
    /// [`dev_listener_bound`] for this host alone: a test serving one app's
    /// router on a port of its own tells that app's host, and no other in the
    /// process (the dev server's bind tells every host, there being one).
    pub fn announce_dev_listener(&self, port: u16, interface: &str) {
        self.core.announce_dev_listener(port, interface);
    }
}

/// An engine started ahead of its host (see [`PluginHost::prewarm`]).
pub struct HostPrewarm {
    engine: std::sync::Arc<oj_js::JsEngine>,
    post_rx: tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
    import_meta_env: Arc<std::sync::OnceLock<Arc<oj_compiler::ImportMetaEnv>>>,
    resolvers: ResolverSlot,
    route_splitter: RouteSplitSlot,
    import_protection: ImportProtectionSlot,
    start_compile: StartCompileSlot,
    runner_fetch: RunnerFetchSlot,
    bundles: BundleGraphs,
    registry: Option<oj_js::EngineRegistry>,
    boot_preseed: BootPreseed,
    /// The engine's stand-in switches, for the host that adopts it to set
    /// (see [`PluginHost::spawn_dev`]).
    stand_ins: oj_js::StandIns,
}

impl HostPrewarm {
    /// Offers this engine to the boot's config extraction: a fresh one runs
    /// on it, and the host this engine becomes takes the run over instead of
    /// evaluating the config again.
    pub fn offer_to_extraction(&self, root: &Path) {
        super::extract::offer_host_engine(root, std::sync::Arc::clone(&self.engine));
    }

    /// The engine itself, for work the boot runs on it before its host
    /// exists (a Start boot's route tree generation): calls multiplex on
    /// the isolate, so such a run shares it with the vite import under way.
    pub fn engine(&self) -> std::sync::Arc<oj_js::JsEngine> {
        std::sync::Arc::clone(&self.engine)
    }
}

/// What the dev server resolves plugin requests with: a `this.resolve` no
/// plugin answers takes the calling environment's own resolve options, as
/// Vite builds its resolve plugin per environment (`applyToEnvironment`,
/// plugins/resolve.ts). A `this.load` module's `importedIds` (oj's own
/// field; Vite's dev ModuleInfo has only `id` and `meta`) resolve the same way.
pub struct EnvResolvers {
    pub root: PathBuf,
    pub config: Arc<oj_config::OjConfig>,
    /// The dev server's own client resolver, shared with module serving.
    pub client: Arc<OjResolver>,
    /// Vite's `isProduction` (`NODE_ENV=production`), which maps the
    /// `development|production` condition.
    pub production: bool,
    /// The client's pre-bundle for a bare import, as vite:resolve's
    /// tryOptimizedResolve answers it (see [`PluginHost::set_optimized_dep`]).
    pub optimized_dep: std::sync::OnceLock<OptimizedDep>,
}

/// (bare source, its importer's directory, the file the client resolver found)
/// to what answers it: see [`OptimizedAnswer`].
pub type OptimizedDep = Box<dyn Fn(&str, &Path, &Path) -> OptimizedAnswer + Send + Sync>;

/// vite:resolve's tryOptimizedResolve for a bare import.
pub enum OptimizedAnswer {
    /// This id answers instead of the file: the pre-bundle's, or the file
    /// versioned with the browser hash when it skips optimization.
    Id(String),
    /// The file stands.
    File,
    /// The dependency scan has not settled: tryOptimizedResolve awaits
    /// `scanProcessing` before it answers, so the caller waits and asks again.
    ScanPending,
}

/// An environment's resolved resolve options and consumer, as the plugin host
/// read them off Vite's resolved config.
#[derive(Clone, Debug, Default)]
pub struct ReportedResolve {
    pub conditions: Option<Vec<String>>,
    pub main_fields: Option<Vec<String>>,
    pub extensions: Option<Vec<String>>,
    pub dedupe: Option<Vec<String>>,
    /// `consumer === "server"`, when the host reported a consumer.
    pub server: Option<bool>,
}

impl ReportedResolve {
    /// `{ conditions, mainFields, extensions, dedupe, consumer }`, each list a
    /// string array or null.
    fn from_json(v: Option<&serde_json::Value>) -> Self {
        let list = |key: &str| {
            v?.get(key)?
                .as_array()?
                .iter()
                .map(|s| s.as_str().map(String::from))
                .collect::<Option<Vec<_>>>()
        };
        Self {
            conditions: list("conditions"),
            main_fields: list("mainFields"),
            extensions: list("extensions"),
            dedupe: list("dedupe"),
            server: v
                .and_then(|v| v.get("consumer"))
                .and_then(|c| c.as_str())
                .map(|c| c == "server"),
        }
    }
}

/// The per-environment resolvers behind [`EnvResolvers`]. The host reports an
/// environment's options while it resolves the environment, which can be
/// before the dev server sets the base; resolvers are built on first use.
#[derive(Default)]
pub(crate) struct EnvResolverSlot {
    /// Set once after spawn; unset (`oj build`), a bare resolver at the root answers.
    base: std::sync::OnceLock<EnvResolvers>,
    reported: std::sync::Mutex<std::collections::HashMap<String, ReportedResolve>>,
    built: std::sync::Mutex<std::collections::HashMap<(String, bool), Arc<OjResolver>>>,
}

pub(crate) type ResolverSlot = Arc<EnvResolverSlot>;

/// Start's route code splitter for the environments the host creates from
/// the app's Vite (plugin-host.mjs `runnerRouteSplit`): the three
/// `tanstack-router:code-splitter:*` plugins' transforms, answered by oj's
/// own splitter (`oj_compiler::route_split`) over the route tree the dev
/// server knows, in place of the package's Babel compiles. The dev server
/// sets it once it has the tree ([`PluginHost::set_route_splitter`]); unset,
/// the host runs the package's plugins.
pub trait RouteSplitter: Send + Sync {
    /// The plugins' transforms over one module: Some(code) when they
    /// change it, None when the module is not theirs (no route, no split or
    /// shared query). `client` names a client-consumer environment, whose
    /// compile adds the refresh pieces and deletes the server-only options.
    fn split(&self, id: &str, code: &str, client: bool) -> Result<Option<String>, String>;
}

pub(crate) type RouteSplitSlot = Arc<std::sync::OnceLock<Arc<dyn RouteSplitter>>>;

/// Start's import protection the dev server does itself, as a host holds it.
pub(crate) struct ImportCheck {
    pub(crate) ip: Arc<crate::import_protection::ImportProtection>,
    /// It checks the environments the host creates from the app's Vite
    /// (plugin-host.mjs `runnerImportProtection`, the `importProtection`
    /// ctx RPC), Start's plugins staying in the host's own lists. False
    /// where the host was told to leave Start's plugins out everywhere
    /// (`ojNativeImportProtection`): nothing in the host checks then.
    pub(crate) runner_environments: bool,
}

/// The dev server's import check, set once after spawn and shared by every
/// engine generation.
pub(crate) type ImportProtectionSlot = Arc<std::sync::OnceLock<ImportCheck>>;

/// Whether the server environments the host creates from the app's Vite
/// compile Start's functions through the dev server's own passes
/// (plugin-host.mjs `runnerStartCompile`, [`super::start_compile`]); set
/// ahead of the init that builds them, for a Start boot whose documents a
/// worker runtime renders.
pub(crate) type StartCompileSlot = Arc<std::sync::OnceLock<()>>;

/// The dev server's module fetch for the environments the host creates from
/// the app's Vite ([`crate::runner_fetch`]), set ahead of the init whose
/// worker boots through it; unset, the host fetches through Vite's path.
pub(crate) type RunnerFetchSlot = Arc<std::sync::OnceLock<Arc<crate::runner_fetch::Service>>>;

impl EnvResolverSlot {
    /// The resolver for environment `name` (consumer `server` or not), or None
    /// before the dev server sets the base.
    pub(crate) fn for_environment(&self, name: &str, server: bool) -> Option<Arc<OjResolver>> {
        let base = self.base.get()?;
        let name = match name {
            "" if server => "ssr",
            "" => "client",
            name => name,
        };
        if name == "client" {
            return Some(Arc::clone(&base.client));
        }
        let mut built = self.built.lock().unwrap_or_else(|e| e.into_inner());
        let key = (name.to_string(), server);
        if let Some(r) = built.get(&key) {
            return Some(Arc::clone(r));
        }
        let reported = self
            .reported
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned();
        let r = Arc::new(crate::environment_resolver(
            &base.root,
            &base.config,
            name,
            server,
            !base.production,
            reported.as_ref(),
        ));
        built.insert(key, Arc::clone(&r));
        Some(r)
    }

    /// Whether environment `name`'s consumer is `server`, as the host reported
    /// it; else Vite's default (every environment but the client).
    pub(crate) fn is_server(&self, name: &str) -> bool {
        self.reported
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .and_then(|r| r.server)
            .unwrap_or(name != "client")
    }

    /// What answers bare `source` that resolved to `file` (see
    /// [`OptimizedAnswer`]); the file when the dev server set no lookup.
    pub(crate) fn optimized_dep(&self, source: &str, dir: &Path, file: &Path) -> OptimizedAnswer {
        match self.base.get().and_then(|base| base.optimized_dep.get()) {
            Some(lookup) => lookup(source, dir, file),
            None => OptimizedAnswer::File,
        }
    }

    /// Drops every built resolver's cached lookups, misses included.
    pub(crate) fn clear_caches(&self) {
        for r in self
            .built
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            r.clear_cache();
        }
    }

    /// Records environment `name`'s resolved options, replacing any resolver
    /// already built from older ones (a host respawn reports again).
    fn report(&self, name: &str, options: ReportedResolve) {
        self.reported
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), options);
        self.built
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(n, _), _| n != name);
    }
}

/// The boot-time deps pre-seed the dev server runs alongside the host's start
/// (preseed.rs): set once, before the host builds its environments, and read
/// by every generation's engine. Unset means there is none to wait for.
pub(crate) type BootPreseed = Arc<std::sync::OnceLock<tokio::sync::watch::Receiver<bool>>>;

#[allow(clippy::too_many_arguments)]
fn new_host_engine(
    root: &Path,
    memory_limit_bytes: usize,
    registry: Option<oj_js::EngineRegistry>,
    import_meta_env: Arc<std::sync::OnceLock<Arc<oj_compiler::ImportMetaEnv>>>,
    resolvers: ResolverSlot,
    route_splitter: RouteSplitSlot,
    import_protection: ImportProtectionSlot,
    start_compile: StartCompileSlot,
    runner_fetch: RunnerFetchSlot,
    bundles: BundleGraphs,
    post_tx: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    runtime: Option<tokio::runtime::Handle>,
    boot_preseed: BootPreseed,
    stand_ins: oj_js::StandIns,
) -> Result<oj_js::JsEngine, String> {
    let root = root.to_path_buf();
    let resolver = std::sync::Arc::new(OjResolver::new(&root));
    let preseeds = Preseeds {
        runtime,
        boot: boot_preseed,
        ..Preseeds::default()
    };
    let rpc_handler: oj_js::RpcHandler = {
        let root = root.clone();
        Box::new(move |method, args| {
            bundle_rpc(method, args, &bundles)
                .or_else(|| preseeds.rpc(method, args, &root))
                .unwrap_or_else(|| {
                    let ctx = CtxRpc {
                        resolver: &resolver,
                        resolvers: &resolvers,
                        root: &root,
                        env: import_meta_env.get(),
                        route_splitter: route_splitter.get(),
                        import_protection: import_protection.get(),
                        start_compile: start_compile.get().is_some(),
                        runner_fetch: runner_fetch.get(),
                    };
                    ctx_rpc(method, args, &ctx)
                })
        })
    };
    let mut engine_config = oj_js::EngineConfig::new(&root);
    engine_config.code_cache_dir = Some(crate::engine_code_cache_dir(&root));
    engine_config.memory_limit_bytes = Some(memory_limit_bytes);
    engine_config.registry = registry;
    engine_config.stand_ins = stand_ins;
    oj_js::JsEngine::spawn(
        engine_config,
        None,
        Some(oj_js::EngineHooks {
            post: post_tx,
            rpc: Some(rpc_handler),
        }),
    )
    .map_err(|e| format!("cannot start the embedded plugin host: {e}"))
}

/// Writes the boot module the host's engine calls before the host module.
fn ensure_boot_module(root: &Path) -> Result<String, String> {
    let dir = oj_cache::cache_root(root);
    ensure_asset(&dir, "vite-config-node.mjs", VITE_CONFIG_NODE_JS).map_err(|e| e.to_string())?;
    ensure_asset(&dir, "plugin-host-boot.mjs", PLUGIN_HOST_BOOT_JS).map_err(|e| e.to_string())?;
    Ok(dir
        .join("plugin-host-boot.mjs")
        .to_string_lossy()
        .into_owned())
}

/// See [`HostCore::boot`].
pub(crate) struct BootContext {
    boot_seed: serde_json::Value,
    root: PathBuf,
    stall_wait: std::time::Duration,
    /// Heap cap every generation is spawned with (see `plugin_host_memory_mb`).
    memory_limit_bytes: usize,
    /// Rides into every generation's engine (and the addon keeper), so the
    /// debug GC fan-out keeps reaching this host across respawns.
    registry: Option<oj_js::EngineRegistry>,
    /// The dev server's defines, for `moduleInfo` compiles; set once after spawn.
    import_meta_env: Arc<std::sync::OnceLock<Arc<oj_compiler::ImportMetaEnv>>>,
    /// The dev server's resolvers for `this.resolve`; set once after spawn.
    resolvers: ResolverSlot,
    /// The dev server's route splitter for the runner environments' route
    /// modules ([`RouteSplitter`]); set once after spawn, by a Start boot.
    route_splitter: RouteSplitSlot,
    /// Start's import protection where the dev server checks the imports
    /// itself ([`ImportCheck`]); set once after spawn.
    import_protection: ImportProtectionSlot,
    start_compile: StartCompileSlot,
    runner_fetch: RunnerFetchSlot,
    /// The bundle each container's hooks run inside (see [`BundleGraph`]).
    bundles: BundleGraphs,
    /// The runtime the host was spawned on: a respawn's engine and tasks
    /// stay there even when a hook rolldown called (on its own runtime)
    /// triggers it.
    runtime: Option<tokio::runtime::Handle>,
    boot_preseed: BootPreseed,
    /// The stand-in switches every generation's engine shares (a respawn
    /// stands in for what the first generation did).
    stand_ins: oj_js::StandIns,
}

/// See [`HostCore::revive`].
pub(crate) struct ReviveState {
    /// The live engine's generation; bumped by each revive.
    pub(crate) generation: u64,
    /// Respawns consumed: a LIFETIME budget, never reset by a successful boot
    /// (a recurring wedge would respawn forever, leaking a wedged isolate thread each time).
    pub(crate) attempts: u32,
    /// When the last revive ran: spacing so a burst cannot burn the whole budget at once.
    pub(crate) last: Option<std::time::Instant>,
    /// Addons pending unsafe re-registration when THIS host died (snapshotted
    /// before the abandon): the revive gate refuses only on ones the dead generation itself orphaned.
    pub(crate) pending_before: std::collections::HashSet<PathBuf>,
    /// This generation's death was declared: only the first report may snapshot
    /// `pending_before` (a later one would fold in the dead generation's own orphans). Reset by each revive.
    pub(crate) reported: bool,
}

/// First report for the live generation wins; stale-generation reports and
/// duplicates are dropped. Serialized by the caller holding the `revive` lock.
pub(crate) fn first_death_report(revive: &mut ReviveState, generation: u64) -> bool {
    if revive.generation != generation || revive.reported {
        return false;
    }
    revive.reported = true;
    true
}

/// Respawns per host lifetime (see `ReviveState::attempts`).
pub(crate) const PLUGIN_HOST_RESPAWN_LIMIT: u32 = 3;
/// Minimum spacing between respawns (see `ReviveState::last`).
pub(crate) const PLUGIN_HOST_RESPAWN_SPACING: std::time::Duration =
    std::time::Duration::from_secs(5);

/// The cap when the machine's memory cannot be read: what every engine had
/// before the cap followed it.
const UNREAD_MEMORY_HEAP_MB: usize = 4096;

/// Plugin-host heap cap, as Node sizes its own heap: V8's default for the
/// memory this process may use, with NODE_OPTIONS `--max-old-space-size` as
/// the old space when it is set. Near-limit fails the call with MemoryLimit and revives on a fresh heap.
pub(crate) fn plugin_host_memory_mb() -> usize {
    let old_space = oj_env::get()
        .knobs
        .node_options
        .as_deref()
        .and_then(max_old_space_mb);
    heap_cap_mb(available_memory_bytes(), old_space)
}

/// The cap for a machine with `memory` bytes. V8 computes it
/// (`oj_js::heap_limit_bytes`), as it does for Node and for Deno's CLI: half
/// the memory for the old space up to 4GB, and the young generation on top.
/// `--max-old-space-size=N` is N with that same young generation.
pub(crate) fn heap_cap_mb(memory: Option<u64>, old_space_mb: Option<usize>) -> usize {
    let Some(memory) = memory else {
        return old_space_mb.unwrap_or(UNREAD_MEMORY_HEAP_MB);
    };
    oj_js::heap_limit_bytes(memory, old_space_mb) / (1024 * 1024)
}

/// The memory this process may use: the cgroup ceiling when one is set and
/// below the machine's, else the machine's physical memory (what Node passes
/// to V8: `uv_get_constrained_memory`, then `uv_get_total_memory`).
fn available_memory_bytes() -> Option<u64> {
    let limit = crate::memory_cache::detect_memory_limit().map(|l| l as u64);
    match (physical_memory_bytes(), limit) {
        (Some(physical), Some(limit)) => Some(physical.min(limit)),
        (physical, limit) => physical.or(limit),
    }
}

#[cfg(unix)]
fn physical_memory_bytes() -> Option<u64> {
    // SAFETY: sysconf reads two system constants and touches no memory of ours.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    (pages > 0 && size > 0).then(|| pages as u64 * size as u64)
}

#[cfg(not(unix))]
fn physical_memory_bytes() -> Option<u64> {
    None
}

/// The last `--max-old-space-size` in NODE_OPTIONS (last wins, like Node;
/// underscore spelling accepted too).
pub(crate) fn max_old_space_mb(node_options: &str) -> Option<usize> {
    let mut found = None;
    for token in node_options.split_whitespace() {
        let norm = token.replace('_', "-");
        if let Some(v) = norm.strip_prefix("--max-old-space-size=") {
            if let Some(mb) = v.parse::<usize>().ok().filter(|m| *m > 0) {
                found = Some(mb);
            }
        }
    }
    found
}

/// Process-wide native-addon KEEPER: a hidden engine pre-registers live addons before
/// a dying host's teardown orphans them, so a respawn re-registers into the safe concurrent-envs case.
pub(crate) static ADDON_KEEPER: Mutex<Option<std::sync::Arc<oj_js::JsEngine>>> = Mutex::new(None);

/// Keeper budget, deliberately UNDER `PLUGIN_HOST_RESPAWN_SPACING`: by the time
/// a revive is allowed the keeper has either registered or given up, never in between.
pub(crate) const ADDON_KEEPER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(4);

/// Load `addons` into the keeper engine (spawned on first use), each best-effort:
/// one addon failing to require must not cost the others their keeper.
pub(crate) async fn keep_addons_alive(
    root: &Path,
    addons: &[PathBuf],
    registry: Option<oj_js::EngineRegistry>,
) -> Result<(), String> {
    let engine = {
        let mut keeper = ADDON_KEEPER.lock().unwrap();
        match &*keeper {
            Some(engine) => std::sync::Arc::clone(engine),
            None => {
                let engine = std::sync::Arc::new({
                    let mut config = oj_js::EngineConfig::new(root);
                    config.registry = registry;
                    oj_js::JsEngine::spawn(config, None, None)
                        .map_err(|e| format!("keeper engine failed to spawn: {e}"))?
                });
                *keeper = Some(std::sync::Arc::clone(&engine));
                engine
            }
        }
    };
    // Re-filter at load time: an unrelated engine dying since the snapshot
    // orphans its addons, and requiring one would itself be the dangerous re-registration.
    let live: std::collections::HashSet<PathBuf> = oj_js::addons_with_live_registrations()
        .into_iter()
        .collect();
    let paths = serde_json::to_string(
        &addons
            .iter()
            .filter(|p| live.contains(*p))
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>(),
    )
    .map_err(|e| e.to_string())?;
    // The anchor only seats resolution; it does not need to exist.
    let anchor = serde_json::to_string(&root.join("package.json").to_string_lossy())
        .map_err(|e| e.to_string())?;
    let script = format!(
        r#"import {{ createRequire }} from "node:module";
const req = createRequire({anchor});
globalThis.__ojAddonKeeper ??= [];
for (const p of {paths}) {{
    try {{ globalThis.__ojAddonKeeper.push(req(p)); }} catch {{}}
}}
"#
    );
    engine
        .eval(
            oj_js::EvalInput::Source(script),
            Some(ADDON_KEEPER_DEADLINE),
        )
        .await
        .map(|_| ())
        .map_err(|e| format!("keeper load failed: {e}"))
}

/// Process RSS in MB, best effort, for host-death diagnostics: /proc on Linux,
/// getrusage's PEAK elsewhere.
pub(crate) fn process_rss_mb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
        let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        return Some(kb / 1024);
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
            return None;
        }
        let max_rss = unsafe { usage.assume_init() }.ru_maxrss.max(0) as u64;
        // macOS reports bytes; the BSDs report kilobytes.
        if cfg!(target_os = "macos") {
            return Some(max_rss / (1024 * 1024));
        }
        return Some(max_rss / 1024);
    }
    #[allow(unreachable_code)]
    None
}

/// One async reverse RPC from the host, for work that calls back into it.
#[derive(Debug)]
pub struct HostRpc {
    pub id: u64,
    pub method: String,
    pub args: Vec<serde_json::Value>,
}

/// What the reverse ctx-RPC answers from.
pub(crate) struct CtxRpc<'a> {
    /// The bare root resolver, when the dev server set no [`EnvResolvers`].
    pub(crate) resolver: &'a OjResolver,
    pub(crate) resolvers: &'a EnvResolverSlot,
    pub(crate) root: &'a Path,
    pub(crate) env: Option<&'a Arc<oj_compiler::ImportMetaEnv>>,
    /// The dev server's route splitter, when a Start boot set one.
    pub(crate) route_splitter: Option<&'a Arc<dyn RouteSplitter>>,
    /// Start's import protection, when the dev server set one.
    pub(crate) import_protection: Option<&'a ImportCheck>,
    /// Whether the host's server environments compile Start's functions
    /// through the dev server ([`super::start_compile`]).
    pub(crate) start_compile: bool,
    /// The dev server's module fetch for those environments, when set.
    pub(crate) runner_fetch: Option<&'a Arc<crate::runner_fetch::Service>>,
}

/// The host's reverse ctx-RPC (`this.resolve` fallbacks, `this.load` module
/// info), answered SYNCHRONOUSLY on the isolate thread via the `__oj_rpc` bridge.
pub(crate) fn ctx_rpc(
    method: &str,
    args: &[serde_json::Value],
    ctx: &CtxRpc<'_>,
) -> Result<serde_json::Value, String> {
    let CtxRpc { root, env, .. } = *ctx;
    let arg = |i: usize| args.get(i).and_then(|v| v.as_str()).unwrap_or("");
    // Vite's tryNodeResolve basedir: the importer's directory when the
    // importer is an existing absolute file, else the root (a virtual id).
    let dir_of = |path: &Path| {
        let file = Path::new(
            path.to_str()
                .and_then(|p| p.split('?').next())
                .unwrap_or_default(),
        );
        match file.parent() {
            Some(dir) if file.is_absolute() && file.exists() => dir.to_path_buf(),
            _ => root.to_path_buf(),
        }
    };
    // The calling environment's name and consumer ("client" or "server").
    let env_resolver =
        |name: &str, consumer: &str| ctx.resolvers.for_environment(name, consumer == "server");
    match method {
        "environmentResolve" => {
            ctx.resolvers
                .report(arg(0), ReportedResolve::from_json(args.get(1)));
            Ok(serde_json::Value::Null)
        }
        "resolve" => {
            let (source, importer) = (arg(0), arg(1));
            let dir = if importer.is_empty() {
                root.to_path_buf()
            } else {
                dir_of(Path::new(importer))
            };
            let server = arg(3) == "server";
            let own = env_resolver(arg(2), arg(3));
            let resolver = own.as_deref().unwrap_or(ctx.resolver);
            // The importing file, when it is one, so `resolve.tsconfigPaths`
            // takes the tsconfig that owns it.
            let file = Path::new(importer.split('?').next().unwrap_or_default());
            let resolved = if file.is_absolute() && file.is_file() {
                resolver.resolve_from(file, source)
            } else {
                resolver.resolve(&dir, source)
            };
            let p = match resolved {
                Ok(p) => p,
                // A package's `browser` field mapping the import to `false`
                // (node-forge's `crypto`): Vite's resolver answers with its
                // browser-external stub, one module for every such import
                // and every builtin; rolldown's own answer was an empty
                // module named for the package's directory.
                Err(failure) if failure.ignored && !server => {
                    return Ok(serde_json::Value::String("__vite-browser-external".into()));
                }
                Err(_) => return Ok(serde_json::Value::Null),
            };
            // The client's deps optimizer answers for the client alone: Vite
            // gives any other environment its own (or none).
            let client = !server && matches!(arg(2), "client" | "");
            let answer = match client && arg(4) == "optimize" {
                true => ctx.resolvers.optimized_dep(source, &dir, &p),
                false => OptimizedAnswer::File,
            };
            Ok(match answer {
                OptimizedAnswer::Id(id) => serde_json::Value::String(id),
                // A bare import's file with its package.json (the nearest one
                // above it), as Vite's resolve answers one (`tryNodeResolve`
                // alone sets `moduleSideEffects`/`packageJsonPath`): a plugin
                // passing the answer on keeps the package's side-effects
                // verdict and format with it. A relative or absolute import
                // is the bare id, as under Vite: rolldown then reads the
                // app's own package.json itself (a `sideEffects` glob there
                // keeps a pure module; a hook's `moduleSideEffects: true`
                // would make rolldown analyze it instead).
                OptimizedAnswer::File if is_bare_import(source) => match nearest_package_json(&p) {
                    Some(pkg) => {
                        let mut answer = serde_json::json!({
                            "id": p.display().to_string(),
                            "packageJsonPath": pkg.path,
                        });
                        if let Some(side_effects) = pkg.side_effects {
                            answer["moduleSideEffects"] = serde_json::Value::Bool(side_effects);
                        }
                        answer
                    }
                    None => serde_json::Value::String(p.display().to_string()),
                },
                OptimizedAnswer::File => serde_json::Value::String(p.display().to_string()),
                OptimizedAnswer::ScanPending => serde_json::json!({ "scanPending": true }),
            })
        }
        "moduleInfo" => {
            let id = arg(0);
            let path = Path::new(id);
            let Ok(src) = std::fs::read_to_string(path) else {
                return Ok(serde_json::Value::Null);
            };
            let dir = dir_of(path);
            let opts = oj_compiler::CompileOptions {
                env: env.cloned(),
                ..oj_compiler::CompileOptions::prod()
            };
            let (code, imports) = match oj_compiler::compile(path, &src, &opts) {
                Ok(out) => (out.code, out.imports),
                Err(_) => (src, Vec::new()),
            };
            let own = env_resolver(arg(1), arg(2));
            let resolver = own.as_deref().unwrap_or(ctx.resolver);
            let imported_ids: Vec<String> = imports
                .iter()
                .map(|spec| {
                    resolver
                        .resolve(&dir, spec)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| spec.clone())
                })
                .collect();
            Ok(serde_json::json!({ "id": id, "code": code, "importedIds": imported_ids }))
        }
        // The module runner transform of a server environment the host
        // created (plugin-host.mjs `installNativeRunnerTransform`): the
        // module's transformed code rewritten for Vite's module runner by
        // oj's own rewrite, the one its engine's renders run, in place of
        // Vite's `ssrTransform`. The code is JavaScript by then (Vite's
        // pipeline compiled it), whatever the module's extension.
        "ssrRewrite" => oj_compiler::ssr::ssr_transform_checked(arg(0), Path::new("module.mjs"))
            .map(serde_json::Value::String),
        // Start's route code splitter over a module of an environment the
        // host created (plugin-host.mjs `runnerRouteSplit`): the module's
        // id (with its query), its code and the environment's consumer.
        // `{ code }` when the splitter changed the module, null when the
        // module is not its, `{ unavailable: true }` when no splitter is
        // set, which sends the host back to the package's own plugin.
        "routeSplit" => {
            match ctx.route_splitter {
                None => Ok(serde_json::json!({ "unavailable": true })),
                Some(splitter) => splitter
                    .split(arg(0), arg(1), arg(2) == "client")
                    .map(|out| match out {
                        Some(code) => serde_json::json!({ "code": code }),
                        None => serde_json::Value::Null,
                    }),
            }
        }
        // Start's import protection for an environment the host created
        // (plugin-host.mjs `runnerImportProtection`): the operations of
        // `import_protection::hosted`. `{ unavailable: true }` when the dev
        // server set no check for those environments, which leaves Start's
        // own plugins in.
        "importProtection" => match ctx.import_protection {
            Some(check) if check.runner_environments => {
                crate::import_protection::hosted::rpc(&check.ip, args)
            }
            _ => Ok(serde_json::json!({ "unavailable": true })),
        },
        // Start's compiler over a server environment the host created, and
        // the dev ids its resolver asks about (plugin-host.mjs
        // `runnerStartCompile`): the operations of `start_compile`.
        // `{ unavailable: true }` when the dev server set no compile for
        // those environments, which leaves Start's own transform in.
        "startCompile" => {
            if ctx.start_compile {
                super::start_compile::rpc(root, args)
            } else {
                Ok(serde_json::json!({ "unavailable": true }))
            }
        }
        // With options (a Start build's composed plugin, plugin-host.mjs
        // `installStylexHost`): the plugin for them, and the module's rules
        // for the store the host keeps. Without: the dev server's plugin,
        // whose store is its own.
        // The runner environments' module fetches (plugin-host.mjs
        // `installNativeRunnerFetch`): Null sends the host to Vite's.
        "runnerFetchPlan" | "runnerFetch" | "runnerFetchCode" | "runnerFetchDrop" => {
            match ctx.runner_fetch {
                Some(service) => service
                    .answer(
                        method,
                        args,
                        ctx.resolvers,
                        ctx.import_protection,
                        ctx.route_splitter,
                        ctx.start_compile,
                    )
                    .unwrap_or(Ok(serde_json::Value::Null)),
                None => Ok(serde_json::Value::Null),
            }
        }
        "stylexTransform" => Ok(match args.get(2).filter(|o| !o.is_null()) {
            Some(options) => match crate::stylex::build_transform(root, arg(0), arg(1), options)? {
                Some((code, map, rules)) => {
                    serde_json::json!({ "code": code, "map": map, "rules": rules })
                }
                None => serde_json::Value::Null,
            },
            None => match crate::stylex::runner_transform(root, arg(0), arg(1))? {
                Some((code, map)) => serde_json::json!({ "code": code, "map": map }),
                None => serde_json::Value::Null,
            },
        }),
        // rolldown's hash of an asset's bytes, for the name the host gives an
        // asset a plugin emits while the bundle is generated.
        "contentHash" => {
            let text = arg(0);
            // A binary asset's bytes come base64 behind the lookup's marker.
            let bytes = match text.strip_prefix("\0base64:") {
                Some(encoded) => {
                    use base64::Engine as _;
                    base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .map_err(|e| format!("contentHash: {e}"))?
                }
                None => text.as_bytes().to_vec(),
            };
            Ok(serde_json::Value::String(
                rolldown_utils::xxhash::xxhash_with_base(&bytes, 64),
            ))
        }
        other => Err(format!("unknown ctx method: {other}")),
    }
}

/// The deps pre-seeds of the dev server setup's registrations (plugin-host.mjs
/// `seedBootRegistrations`): asked for and polled over the synchronous
/// bridge, which a host still in its top-level init can use (a hook reply
/// cannot reach it then, and the setup may be what waits on the seed).
#[derive(Default)]
struct Preseeds {
    runs: Arc<std::sync::Mutex<std::collections::HashMap<u64, Option<bool>>>>,
    next: std::sync::atomic::AtomicU64,
    /// The runtime the engine was made on: the bridge runs on the isolate's thread.
    runtime: Option<tokio::runtime::Handle>,
    boot: BootPreseed,
}

impl Preseeds {
    /// `preseedRegistered(mode, registrations)` starts one and returns its
    /// id; `preseedRegisteredDone(id)` is null while it runs, then whether
    /// the child committed. `preseedBootDone()` is false while the boot-time
    /// pre-seed runs, then true (also when there is none). None for any
    /// other method.
    fn rpc(
        &self,
        method: &str,
        args: &[serde_json::Value],
        root: &Path,
    ) -> Option<Result<serde_json::Value, String>> {
        let arg = |i: usize| {
            args.get(i)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        match method {
            "preseedRegistered" => {
                let Some(runtime) = &self.runtime else {
                    return Some(Ok(serde_json::Value::Null));
                };
                let id = self.next.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                self.runs.lock().unwrap().insert(id, None);
                let (runs, root, mode, registered) =
                    (Arc::clone(&self.runs), root.to_path_buf(), arg(0), arg(1));
                runtime.spawn(async move {
                    let seeded = crate::preseed::seed_registered(&root, &mode, &registered).await;
                    runs.lock().unwrap().insert(id, Some(seeded));
                });
                Some(Ok(serde_json::json!(id)))
            }
            // A dropped sender (the pre-seed task died) is over too.
            "preseedBootDone" => {
                Some(Ok(serde_json::Value::Bool(self.boot.get().is_none_or(
                    |done| *done.borrow() || done.has_changed().is_err(),
                ))))
            }
            "preseedRegisteredDone" => {
                let id = args.first().and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
                let mut runs = self.runs.lock().unwrap();
                Some(Ok(match runs.get(&id) {
                    Some(Some(seeded)) => {
                        let seeded = *seeded;
                        runs.remove(&id);
                        serde_json::Value::Bool(seeded)
                    }
                    Some(None) => serde_json::Value::Null,
                    None => serde_json::Value::Bool(false),
                }))
            }
            _ => None,
        }
    }
}

/// The bundle a plugin container's hooks run inside. Its `this.getModuleInfo`
/// and `this.getModuleIds` read this graph as Rollup's plugin context reads
/// its own: every module the bundler has met is in it, whether or not a JS
/// hook ran for the module (the hook gate skips most).
pub trait BundleGraph: Send + Sync {
    /// Rollup's ModuleInfo fields but `code`, as JSON, or None for a module
    /// the bundle has not met.
    fn module_info(&self, id: &str) -> Option<serde_json::Value>;
    /// The module's code as plugins read it, once loaded.
    fn module_code(&self, id: &str) -> Option<String>;
    fn module_ids(&self) -> Vec<String>;
    /// The text of one of the bundle's outputs (a chunk's code, an asset's
    /// source) while a `generateBundle` or `writeBundle` hook runs. The
    /// bundle those hooks get names its files and carries their metadata;
    /// the text stays here and is read when a hook asks for one
    /// (`bundleOutputText`), so the hook call carries kilobytes of metadata
    /// instead of the whole output, hundreds of MB on a large app and copied
    /// several times on its way into the isolate. None outside those hooks,
    /// and for a binary asset.
    fn output_text(&self, _file: &str) -> Option<String> {
        None
    }
}

/// Each container's bundle, by container id.
pub(crate) type BundleGraphs =
    Arc<std::sync::Mutex<std::collections::HashMap<u32, Arc<dyn BundleGraph>>>>;

/// `bundleModuleInfo`, `bundleModuleCode`, `bundleModuleIds` and
/// `bundleOutputText` (the asking container first), answered SYNCHRONOUSLY
/// on the isolate thread from that container's bundle; null while it has
/// none. None for any other method.
fn bundle_rpc(
    method: &str,
    args: &[serde_json::Value],
    bundles: &BundleGraphs,
) -> Option<Result<serde_json::Value, String>> {
    if !matches!(
        method,
        "bundleModuleInfo" | "bundleModuleCode" | "bundleModuleIds" | "bundleOutputText"
    ) {
        return None;
    }
    let container = args.first().and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let graph = bundles.lock().unwrap().get(&container).cloned();
    let Some(graph) = graph else {
        return Some(Ok(serde_json::Value::Null));
    };
    let id = args.get(1).and_then(|v| v.as_str()).unwrap_or("");
    Some(Ok(match method {
        "bundleModuleInfo" => graph.module_info(id).unwrap_or_default(),
        "bundleModuleCode" => graph
            .module_code(id)
            .map_or(serde_json::Value::Null, serde_json::Value::String),
        "bundleOutputText" => graph
            .output_text(id)
            .map_or(serde_json::Value::Null, serde_json::Value::String),
        _ => serde_json::json!(graph.module_ids()),
    }))
}

/// How often a waiting call probes a running hook for engine liveness, and
/// the stall monitor's default no-milestone window. Vite runs plugin work
/// unbounded, so elapsed time alone never fails anything here: only process
/// death, or a probe met with total engine silence, does.
pub const PROBE_WINDOW: std::time::Duration = std::time::Duration::from_secs(20);

/// When reporting tools start calling an uninitialized boot loud (the boot
/// warning, the Start prewarm hold's outer bound). Never a call gate: calls
/// wait init out however long it takes, exactly as a Vite request can only
/// exist after `initServer` resolved.
pub(crate) const INIT_WARN: std::time::Duration = std::time::Duration::from_secs(300);

/// A `{ ojWs }` push as the HMR payload to broadcast: a custom event when it
/// names one, else the raw object. Empty means nothing to send.
fn ws_push_payload(ws: &serde_json::Value) -> String {
    match ws.get("event").and_then(|e| e.as_str()) {
        Some(event) => serde_json::json!({
            "type": "custom",
            "event": event,
            "data": ws.get("data").cloned().unwrap_or(serde_json::Value::Null),
        })
        .to_string(),
        None => ws
            .get("data")
            .filter(|d| d.is_object())
            .map(|d| d.to_string())
            .unwrap_or_default(),
    }
}

/// Abandon rides a Drop guard: a cancelled keeper task must still abandon,
/// or the engine Arc's drop would JOIN a possibly-wedged thread.
struct AbandonOnDrop(Option<std::sync::Arc<oj_js::JsEngine>>);

impl Drop for AbandonOnDrop {
    fn drop(&mut self) {
        if let Some(engine) = self.0.take() {
            engine.abandon();
        }
    }
}

impl std::fmt::Debug for PluginHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PluginHost")
    }
}

impl std::fmt::Debug for HostCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostCore")
    }
}

/// A host dropped without an explicit shutdown abandons its engine: the last
/// `Arc<JsEngine>` drop must not JOIN a thread parked in a never-settling init.
impl Drop for HostCore {
    fn drop(&mut self) {
        if let Some(engine) = self
            .engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            engine.abandon();
        }
    }
}

/// Per-spawn window overrides for tests, compressing the probe and stall
/// windows without racing env state. Production spawns pass the default.
#[derive(Default)]
pub(crate) struct SpawnTimeouts {
    /// The stall monitor's no-progress window (defaults to the probe window).
    pub(crate) stall: Option<std::time::Duration>,
    /// The liveness probe interval (`PluginHost::probe_wait`).
    pub(crate) probe: Option<std::time::Duration>,
    /// The engine heap cap (defaults to `plugin_host_memory_mb`).
    pub(crate) memory: Option<usize>,
}

impl PluginHost {
    /// The runtime the host was spawned on, for work that must outlive a
    /// hook (a hook rolldown calls runs on rolldown's runtime).
    pub fn runtime(&self) -> Option<&tokio::runtime::Handle> {
        self.core.boot.runtime.as_ref()
    }

    /// Spawn a boot-time host.
    pub async fn spawn(
        root: &Path,
        plugins_file: &Path,
        config_json: &str,
        registry: Option<oj_js::EngineRegistry>,
    ) -> anyhow::Result<std::sync::Arc<PluginHost>> {
        Self::spawn_with_policy(
            root,
            plugins_file,
            config_json,
            SpawnTimeouts::default(),
            registry,
        )
        .await
    }

    /// Test-only spawn with the probe and stall windows explicit (see `SpawnTimeouts`).
    #[cfg(test)]
    pub(crate) async fn spawn_with_timeouts(
        root: &Path,
        plugins_file: &Path,
        config_json: &str,
        timeouts: SpawnTimeouts,
    ) -> anyhow::Result<std::sync::Arc<PluginHost>> {
        Self::spawn_with_policy(root, plugins_file, config_json, timeouts, None).await
    }

    /// [`PluginHost::spawn`] onto the engine a [`PluginHost::prewarm`] started.
    pub async fn spawn_prewarmed(
        root: &Path,
        plugins_file: &Path,
        config_json: &str,
        prewarm: HostPrewarm,
    ) -> anyhow::Result<std::sync::Arc<PluginHost>> {
        Self::spawn_dev(
            root,
            plugins_file,
            config_json,
            None,
            Some(prewarm),
            &[],
            None,
            false,
            None,
            false,
            None,
        )
        .await
    }

    /// The dev server's host: on a prewarmed engine when there is one, with
    /// `environments` (name, leave out the reimplemented framework plugins)
    /// declared up front, so its own init opens them before its
    /// configureServer runs, as Vite's createServer creates and inits every
    /// environment first. [`PluginHost::environment`] hands them out.
    /// With `start_plugin_stand_in`, the host's engine stands in for
    /// `@tanstack/<framework>-start/plugin/vite` (see [`oj_js::StandIns`]):
    /// a Start dev server whose boot runs none of Start's plugin hooks (oj
    /// checks the imports itself) loads Start's plugins by name only, not the
    /// package. The verdict comes after the config extraction, which may
    /// have run on the prewarmed engine and evaluated the real package
    /// there: the stand-in replaces a module as the realm first loads it,
    /// never one it holds, so the host takes that run over as any other and
    /// swaps the package's instances in it for the stand-in's hookless shape
    /// (plugin-host.mjs `standInForStartPackage`, told by the payload's
    /// `ojStartPluginStandIn`): one resolve of the config per start, and
    /// the same list on every boot. With `runner_import_protection`, the
    /// environments the host creates from the app's Vite (a worker
    /// runtime's `ssr`) check their imports through it, over the
    /// `importProtection` ctx RPC, in place of Start's plugins in their
    /// lists ([`ImportCheck`]); it is set ahead of the init that builds them.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_dev(
        root: &Path,
        plugins_file: &Path,
        config_json: &str,
        registry: Option<oj_js::EngineRegistry>,
        prewarm: Option<HostPrewarm>,
        environments: &[(&str, bool)],
        boot_preseed: Option<tokio::sync::watch::Receiver<bool>>,
        start_plugin_stand_in: bool,
        runner_import_protection: Option<Arc<crate::import_protection::ImportProtection>>,
        runner_start_compile: bool,
        runner_fetch: Option<Arc<crate::runner_fetch::Service>>,
    ) -> anyhow::Result<std::sync::Arc<PluginHost>> {
        let registry = prewarm
            .as_ref()
            .map(|p| p.registry.clone())
            .unwrap_or(registry);
        Self::spawn_inner(
            root,
            plugins_file,
            config_json,
            SpawnTimeouts::default(),
            registry,
            prewarm,
            environments,
            boot_preseed,
            start_plugin_stand_in,
            runner_import_protection,
            runner_start_compile,
            runner_fetch,
        )
        .await
    }

    /// A container [`PluginHost::spawn_dev`] declared.
    pub fn environment(&self, name: &str) -> Option<std::sync::Arc<PluginHost>> {
        self.declared
            .get()?
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, h)| std::sync::Arc::clone(h))
    }

    /// The host's engine, started before its config payload exists: the
    /// engine boot and the import of the app's vite (most of a host's start)
    /// need none of it, so the dev server runs them alongside the config
    /// extraction instead of after it. The engine is configured exactly as
    /// [`PluginHost::spawn`] would; its first generation adopts it.
    pub fn prewarm(root: &Path, registry: Option<oj_js::EngineRegistry>) -> Option<HostPrewarm> {
        let boot_module = ensure_boot_module(root).ok()?;
        let (post_tx, post_rx) = tokio::sync::mpsc::unbounded_channel();
        let import_meta_env: Arc<std::sync::OnceLock<Arc<oj_compiler::ImportMetaEnv>>> =
            Arc::default();
        let bundles = BundleGraphs::default();
        let boot_preseed = BootPreseed::default();
        let resolvers = ResolverSlot::default();
        let route_splitter = RouteSplitSlot::default();
        let import_protection = ImportProtectionSlot::default();
        let start_compile = StartCompileSlot::default();
        let runner_fetch = RunnerFetchSlot::default();
        let stand_ins = oj_js::StandIns::default();
        let engine = new_host_engine(
            root,
            plugin_host_memory_mb() * 1024 * 1024,
            registry.clone(),
            Arc::clone(&import_meta_env),
            Arc::clone(&resolvers),
            Arc::clone(&route_splitter),
            Arc::clone(&import_protection),
            Arc::clone(&start_compile),
            Arc::clone(&runner_fetch),
            Arc::clone(&bundles),
            post_tx,
            tokio::runtime::Handle::try_current().ok(),
            Arc::clone(&boot_preseed),
            stand_ins.clone(),
        )
        .ok()?;
        let engine = std::sync::Arc::new(engine);
        let anchor = serde_json::json!(root.join("package.json"));
        let warming = std::sync::Arc::clone(&engine);
        tokio::spawn(async move {
            let _ = warming
                .call(boot_module, "warmVite", vec![anchor], None)
                .await;
        });
        Some(HostPrewarm {
            engine,
            post_rx,
            import_meta_env,
            resolvers,
            route_splitter,
            import_protection,
            start_compile,
            runner_fetch,
            bundles,
            registry,
            boot_preseed,
            stand_ins,
        })
    }

    async fn spawn_with_policy(
        root: &Path,
        plugins_file: &Path,
        config_json: &str,
        timeouts: SpawnTimeouts,
        registry: Option<oj_js::EngineRegistry>,
    ) -> anyhow::Result<std::sync::Arc<PluginHost>> {
        Self::spawn_inner(
            root,
            plugins_file,
            config_json,
            timeouts,
            registry,
            None,
            &[],
            None,
            false,
            None,
            false,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_inner(
        root: &Path,
        plugins_file: &Path,
        config_json: &str,
        timeouts: SpawnTimeouts,
        registry: Option<oj_js::EngineRegistry>,
        mut prewarm: Option<HostPrewarm>,
        environments: &[(&str, bool)],
        boot_preseed: Option<tokio::sync::watch::Receiver<bool>>,
        start_plugin_stand_in: bool,
        runner_import_protection: Option<Arc<crate::import_protection::ImportProtection>>,
        runner_start_compile: bool,
        runner_fetch: Option<Arc<crate::runner_fetch::Service>>,
    ) -> anyhow::Result<std::sync::Arc<PluginHost>> {
        // A prewarmed engine's switches are its own; the host sets them before
        // its first generation boots (the engine imported nothing but vite, or
        // ran the config's extraction, whose run the host takes over).
        let stand_ins = prewarm
            .as_ref()
            .map(|p| p.stand_ins.clone())
            .unwrap_or_default();
        stand_ins.set_start_plugin(start_plugin_stand_in);
        let boot_preseed_lock = prewarm
            .as_ref()
            .map(|p| Arc::clone(&p.boot_preseed))
            .unwrap_or_default();
        if let Some(done) = boot_preseed {
            let _ = boot_preseed_lock.set(done);
        }
        let script = oj_cache::cache_root(root).join("plugin-host.mjs");

        let probe_wait = timeouts.probe.unwrap_or(PROBE_WINDOW);
        let stall_wait = timeouts.stall.unwrap_or(probe_wait);
        let boot_seed = serde_json::json!({
            "pluginsPath": plugins_file,
            "initialJson": config_json,
            "cacheRoot": oj_cache::cache_root(root),
        });
        let core = std::sync::Arc::new(HostCore {
            engine: Mutex::new(None),
            host_module: script.to_string_lossy().into_owned(),
            ws_out: std::sync::OnceLock::new(),
            server_events: std::sync::OnceLock::new(),
            early_server_events: Mutex::new(Vec::new()),
            rpc_routes: Mutex::new(std::collections::HashMap::new()),
            serve_info_push: tokio::sync::watch::channel(None).0,
            initialized: tokio::sync::watch::channel(false).0,
            host_gone: tokio::sync::watch::channel(false).0,
            spawned: Mutex::new(tokio::time::Instant::now()),
            init_failed: tokio::sync::watch::channel(false).0,
            resync_done: tokio::sync::watch::channel(0).0,
            init_progress_seen: tokio::sync::watch::channel(0).0,
            probe_wait,
            probe_gate: tokio::sync::Mutex::new(None),
            init_progress: Mutex::new(std::time::Instant::now()),
            boot: BootContext {
                boot_seed,
                root: root.to_path_buf(),
                stall_wait,
                memory_limit_bytes: timeouts
                    .memory
                    .unwrap_or_else(|| plugin_host_memory_mb() * 1024 * 1024),
                registry,
                import_meta_env: prewarm
                    .as_ref()
                    .map(|p| Arc::clone(&p.import_meta_env))
                    .unwrap_or_default(),
                resolvers: prewarm
                    .as_ref()
                    .map(|p| Arc::clone(&p.resolvers))
                    .unwrap_or_default(),
                route_splitter: prewarm
                    .as_ref()
                    .map(|p| Arc::clone(&p.route_splitter))
                    .unwrap_or_default(),
                import_protection: prewarm
                    .as_ref()
                    .map(|p| Arc::clone(&p.import_protection))
                    .unwrap_or_default(),
                start_compile: prewarm
                    .as_ref()
                    .map(|p| Arc::clone(&p.start_compile))
                    .unwrap_or_default(),
                runner_fetch: prewarm
                    .as_ref()
                    .map(|p| Arc::clone(&p.runner_fetch))
                    .unwrap_or_default(),
                bundles: prewarm
                    .as_ref()
                    .map(|p| Arc::clone(&p.bundles))
                    .unwrap_or_default(),
                runtime: tokio::runtime::Handle::try_current().ok(),
                boot_preseed: boot_preseed_lock,
                stand_ins,
            },
            revive: Mutex::new(ReviveState {
                generation: 0,
                attempts: 0,
                last: None,
                pending_before: std::collections::HashSet::new(),
                reported: false,
            }),
            shut_down: std::sync::atomic::AtomicBool::new(false),
            in_flight: Mutex::new(std::collections::HashMap::new()),
            changes: std::sync::atomic::AtomicU64::new(0),
            self_ref: std::sync::OnceLock::new(),
            main: std::sync::OnceLock::new(),
            environments: Mutex::new(Vec::new()),
            discarded: Mutex::new(std::collections::HashSet::new()),
            next_environment: std::sync::atomic::AtomicU32::new(ENVIRONMENT_CONTAINERS),
        });
        let _ = core.self_ref.set(std::sync::Arc::downgrade(&core));
        let host = std::sync::Arc::new(PluginHost::over(
            std::sync::Arc::clone(&core),
            MAIN_CONTAINER,
            None,
        ));
        let _ = core.main.set(std::sync::Arc::downgrade(&host));
        // Set ahead of the engine's init, which builds the environments the
        // host creates from the app's Vite and asks whether they check
        // through the dev server (plugin-host.mjs `runnerImportCheck`).
        if let Some(ip) = runner_import_protection {
            let _ = core.boot.import_protection.set(ImportCheck {
                ip,
                runner_environments: true,
            });
        }
        if runner_start_compile {
            let _ = core.boot.start_compile.set(());
        }
        if let Some(service) = runner_fetch {
            let _ = core.boot.runner_fetch.set(service);
        }
        let declared = environments
            .iter()
            .map(|(name, leave_out)| {
                let (spec, handle) = core.declare_environment(name, *leave_out, false);
                core.environments
                    .lock()
                    .unwrap()
                    .push((spec, std::sync::Arc::downgrade(&handle)));
                (name.to_string(), handle)
            })
            .collect();
        let _ = host.declared.set(declared);
        LIVE_HOSTS
            .lock()
            .unwrap()
            .push(std::sync::Arc::downgrade(&core));
        let warm = prewarm.take().map(|p| (p.engine, p.post_rx));
        HostCore::ignite_with(&core, 0, warm).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(host)
    }

    pub async fn transform(
        &self,
        code: &str,
        id: &str,
        resolved: &str,
    ) -> Result<HostTransform, String> {
        let raw = self.call("transform", &[code, id, resolved]).await?;
        Ok(HostTransform::parse(raw, code))
    }

    /// One slot of a stylesheet's transform chain, around Vite's core CSS
    /// plugins: `"pre"` (the source, before vite:css compiles it), `"normal"`
    /// (the compiled CSS) or `"post"` (the JS module vite:css-post makes).
    pub async fn transform_phase(
        &self,
        code: &str,
        id: &str,
        phase: &str,
    ) -> Result<HostTransform, String> {
        let raw = self
            .call("transformPhase", &[code, id, "{}", phase])
            .await?;
        Ok(HostTransform::parse(raw, code))
    }

    /// [`PluginHost::transform_phase`] continuing a chain run elsewhere:
    /// `prior` is `{ original, maps, broken }`, the code the chain started
    /// from and its maps so far, for the plugins' getCombinedSourcemap.
    pub async fn transform_phase_after(
        &self,
        code: &str,
        id: &str,
        phase: &str,
        prior: &str,
    ) -> Result<HostTransform, String> {
        let raw = self
            .call("transformPhase", &[code, id, "{}", phase, prior])
            .await?;
        Ok(HostTransform::parse(raw, code))
    }

    pub async fn seed_chunk_names(&self, map_json: &str) -> Result<Option<String>, String> {
        self.call("seedChunkNames", &[map_json]).await
    }

    #[inline]
    pub async fn has_module_parsed(&self) -> bool {
        self.call_flag("hasModuleParsed", false).await
    }

    #[inline]
    pub async fn module_parsed(&self, id: &str) -> Result<(), String> {
        self.call_unit("replayModuleParsed", &[id]).await
    }

    /// A Start build's module_parsed: rolldown's ModuleInfo as JSON (`id`,
    /// `code`, `importedIds`, `dynamicallyImportedIds`, `importers`,
    /// `dynamicImporters`, `exports`, `isEntry`).
    #[inline]
    pub async fn bundle_module_parsed(&self, info_json: &str) -> Result<(), String> {
        self.call_unit("bundleModuleParsed", &[info_json]).await
    }

    /// Moves a Start build's host to the next environment's build, on the
    /// same plugin instances (Vite's `builder.sharedPlugins`).
    /// The next environment brings its own plugin set (`applyToEnvironment`),
    /// so the hook gates take that set's filters, as rolldown takes each
    /// environment's plugins' filters in Vite.
    #[inline]
    /// The next build over the same plugins (a library's next format):
    /// buildStart and the module graph afresh, closeBundle still to come.
    pub async fn next_build(&self) -> Result<(), String> {
        self.call_unit("nextBuild", &[]).await
    }

    pub async fn switch_environment(&self, name: &str) -> Result<(), String> {
        self.call_unit("switchEnvironment", &[name]).await?;
        // The host just let go of the finished environment's module infos,
        // and the next environment's build allocates from here: a full
        // collection now, instead of V8's own later, shrinks the heap the next
        // build grows on, so the two builds' peaks do not add up.
        self.collect_garbage().await;
        self.reset_hook_plan();
        self.ensure_hook_plan().await;
        Ok(())
    }

    /// A full V8 collection in the host's engine, awaited. Between a build's
    /// environments (see [`PluginHost::switch_environment`]); otherwise V8
    /// schedules its own collections better than callers can. False when the
    /// engine is gone or did not answer in time.
    pub async fn collect_garbage(&self) -> bool {
        let engine = self.core.engine.lock().unwrap().clone();
        let Some(engine) = engine else {
            return false;
        };
        tokio::task::spawn_blocking(move || {
            engine.collect_garbage(std::time::Duration::from_secs(10))
        })
        .await
        .unwrap_or(false)
    }

    /// Vite's `builder.buildApp`: the plugins' buildApp hooks, which reach
    /// oj's environment builds through the `buildEnvironments` reverse RPC.
    /// `built_json` names the environments oj builds (name -> `{ outDir, input }`).
    #[inline]
    pub async fn build_app(&self, built_json: &str) -> Result<(), String> {
        self.call_unit("buildApp", &[built_json]).await
    }

    #[inline]
    pub async fn resolve_id(&self, source: &str, importer: &str) -> Result<Option<String>, String> {
        self.call("resolveId", &[source, importer]).await
    }

    /// The resolveId chain cut to the plugins Vite runs before its own
    /// resolver (`enforce: "pre"` or `order: "pre"`).
    pub async fn resolve_id_pre(
        &self,
        source: &str,
        importer: &str,
        aliased: Option<&str>,
    ) -> Result<Option<crate::PreAnswer>, String> {
        // The `order: "pre"` hooks see the specifier as written; the alias
        // plugin then resolves an aliased one again (all the pre hooks on
        // it), else the `enforce: "pre"` plugins see the original.
        let mut answer = self
            .resolve_id_phase(source, importer, "pre-ordered", false)
            .await?;
        if answer.is_none() {
            answer = match aliased.filter(|a| *a != source) {
                Some(aliased) => {
                    self.resolve_id_phase(aliased, importer, "pre", false)
                        .await?
                }
                None => {
                    self.resolve_id_phase(source, importer, "pre-enforced", false)
                        .await?
                }
            };
        }
        Ok(answer.map(|r| crate::PreAnswer {
            external: r.external.is_some(),
            id: r.id,
            resolver: false,
        }))
    }

    /// One phase of the resolveId chain for a Start bundle host: `"pre"` (the
    /// hooks Vite runs before its core resolver), `"post"` (the rest), or
    /// `"all"`. The winning result whole, `external` included.
    pub async fn resolve_id_phase(
        &self,
        source: &str,
        importer: &str,
        phase: &str,
        is_entry: bool,
    ) -> Result<Option<ResolvedId>, String> {
        let entry = if is_entry { "true" } else { "false" };
        let raw = self
            .call("resolveIdPhase", &[source, importer, phase, entry])
            .await?;
        match raw {
            None => Ok(None),
            Some(raw) => serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| ResolvedId::from_json(&v))
                .map(Some)
                .ok_or_else(|| format!("resolveId result for {source}: {raw}")),
        }
    }

    /// The live config values a Start bundle reads (plugin-host.mjs
    /// `startFacts`): aliases, externals, chunk policy, the Cloudflare Worker
    /// environment and dev-server flags, functions as `{ "$fn": n }` handles.
    pub async fn start_facts(&self) -> Result<serde_json::Value, String> {
        let raw = self.call("startFacts", &[]).await?.unwrap_or_default();
        serde_json::from_str(&raw).map_err(|e| format!("start facts: {e}"))
    }

    /// Calls the config function behind a `{ "$fn": n }` handle with JSON
    /// arguments; its JSON result.
    pub async fn call_start_fn(
        &self,
        handle: u64,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let raw = self
            .call("callStartFn", &[&handle.to_string(), &args.to_string()])
            .await?
            .unwrap_or_default();
        serde_json::from_str(&raw).map_err(|e| format!("config function #{handle}: {e}"))
    }

    /// A codeSplitting group function over a batch of module ids (one result
    /// per id). `infos` (module infos, as JSON) carries the ones this
    /// chunking `generation` has not sent yet. `tolerant`: a throw comes back
    /// as `{ "$threw": message }` for its id instead of failing the batch.
    /// A build (not `tolerant`) takes what rolldown takes from the function
    /// and fails in its words on anything else.
    /// `named`: the function is a group's `name`, called with the chunking
    /// context (`getModuleInfo`) after the id; a `test` gets the id alone,
    /// and `pass` is nothing to it. A `name` batch that does not start its
    /// pass, for a pass the engine holds nothing of (it was respawned since
    /// the pass started), fails with [`STALE_CHUNK_INFOS`].
    #[allow(clippy::too_many_arguments)]
    pub async fn call_start_fn_batch(
        &self,
        handle: u64,
        ids: &[String],
        generation: u64,
        infos: Option<&str>,
        tolerant: bool,
        named: bool,
        pass: ChunkPass,
    ) -> Result<Vec<serde_json::Value>, String> {
        let ids = serde_json::to_string(ids).map_err(|e| e.to_string())?;
        let raw = self
            .call(
                "callStartFnBatch",
                &[
                    &handle.to_string(),
                    &ids,
                    &generation.to_string(),
                    infos.unwrap_or(""),
                    if tolerant { "true" } else { "false" },
                    if named { "true" } else { "false" },
                    pass.as_str(),
                ],
            )
            .await?
            .unwrap_or_default();
        serde_json::from_str(&raw).map_err(|e| format!("codeSplitting function #{handle}: {e}"))
    }

    /// The resolveId chain as the dep scan runs it (Vite's
    /// `pluginContainer.resolveId(..., { scan: true })`): the winning result
    /// whole, `external` included.
    pub(crate) async fn scan_resolve_id(
        &self,
        source: &str,
        importer: &str,
        aliased: Option<&str>,
    ) -> Result<Option<ResolvedId>, String> {
        let aliased = aliased.unwrap_or("");
        let raw = self
            .call("scanResolveId", &[source, importer, aliased])
            .await?;
        Ok(raw
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|v| ResolvedId::from_json(&v)))
    }

    /// Which hooks the live `optimizeDeps.rolldownOptions.plugins` implement;
    /// `None` when the config lists none.
    pub(crate) async fn scan_plugin_hooks(
        &self,
    ) -> Result<Option<crate::prebundle::ScanPluginHooks>, String> {
        let Some(raw) = self.call("scanPluginHooks", &[]).await? else {
            return Ok(None);
        };
        let v: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| format!("scan plugin hooks: {e}"))?;
        let has = |k: &str| v.get(k).and_then(|b| b.as_bool()).unwrap_or(false);
        Ok(Some(crate::prebundle::ScanPluginHooks {
            resolve_id: has("resolveId"),
            load: has("load"),
            transform: has("transform"),
        }))
    }

    /// One hook of `optimizeDeps.rolldownOptions.plugins` over JSON
    /// arguments: resolveId and load return the first plugin's answer,
    /// transform the code after every plugin; null when none answered.
    pub(crate) async fn scan_plugin_hook(
        &self,
        hook: &str,
        args: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>, String> {
        let raw = self
            .call("scanPluginHook", &[hook, &args.to_string()])
            .await?;
        raw.map(|raw| serde_json::from_str(&raw).map_err(|e| format!("scan plugin {hook}: {e}")))
            .transpose()
    }

    #[inline]
    pub async fn load(&self, id: &str) -> Result<Option<String>, String> {
        self.call("load", &[id]).await
    }

    /// Environment `env`'s `build.assetsInlineLimit` for `file`: Ok(Ok(true
    /// or false)) when a function decided, Ok(Err(limit)) with the byte limit
    /// to apply instead, or the error the function threw.
    pub async fn assets_inline_limit(
        &self,
        env: &str,
        file: &Path,
    ) -> Result<Result<bool, u64>, String> {
        let answer = self
            .call("assetsInlineLimit", &[env, &file.to_string_lossy()])
            .await?
            .ok_or_else(|| "assetsInlineLimit: no answer from the plugin host".to_string())?;
        let v: serde_json::Value =
            serde_json::from_str(&answer).map_err(|e| format!("assetsInlineLimit: {e}"))?;
        match (
            v.get("inline").and_then(|i| i.as_bool()),
            v.get("limit").and_then(|l| l.as_u64()),
        ) {
            (Some(inline), _) => Ok(Ok(inline)),
            (None, Some(limit)) => Ok(Err(limit)),
            _ => Err(format!("assetsInlineLimit: unexpected answer {answer}")),
        }
    }

    /// The config's `experimental.renderBuiltUrl` asked for `filename` (an
    /// output file relative to the outDir, or a public file's path) as
    /// `host_id` (a `host_type` file: `js`, `css` or `html`) writes it:
    /// Vite's toOutputFilePathInJS and toOutputFilePathWithoutRuntime hand
    /// it `kind` (`asset` or `public`) and whether this is a server
    /// consumer's build. Ok(None) where the function answered nothing (the
    /// base decides), Err when it threw.
    pub async fn render_built_url(
        &self,
        filename: &str,
        kind: &str,
        host_id: &str,
        host_type: &str,
        ssr: bool,
    ) -> Result<Option<RenderedUrl>, String> {
        let answer = self
            .call(
                "renderBuiltUrl",
                &[
                    filename,
                    kind,
                    host_id,
                    host_type,
                    if ssr { "true" } else { "false" },
                ],
            )
            .await?
            .ok_or_else(|| "renderBuiltUrl: no answer from the plugin host".to_string())?;
        let v: serde_json::Value =
            serde_json::from_str(&answer).map_err(|e| format!("renderBuiltUrl: {e}"))?;
        if v.is_null() {
            return Ok(None);
        }
        if let Some(url) = v.get("url").and_then(|u| u.as_str()) {
            return Ok(Some(RenderedUrl::Url(url.to_string())));
        }
        if let Some(runtime) = v.get("runtime").and_then(|r| r.as_str()) {
            return Ok(Some(RenderedUrl::Runtime(runtime.to_string())));
        }
        if let Some(relative) = v.get("relative").and_then(|r| r.as_bool()) {
            return Ok(Some(RenderedUrl::Relative(relative)));
        }
        Err(format!("renderBuiltUrl: unexpected answer {answer}"))
    }

    /// The load hooks Vite runs before its core plugins (`enforce: "pre"`,
    /// `order: "pre"`) for an id a Start bundle's own loader would claim.
    #[inline]
    pub async fn load_pre(&self, id: &str) -> Result<Option<String>, String> {
        self.call("loadPhase", &[id, "pre"]).await
    }

    #[inline]
    pub async fn handle_hot_update(
        &self,
        file: &str,
        timestamp: u64,
        change_type: &str,
        modules_json: &str,
    ) -> Result<Option<String>, String> {
        self.core.note_change();
        self.call(
            "handleHotUpdate",
            &[file, &timestamp.to_string(), change_type, modules_json],
        )
        .await
    }

    /// `ctx_json` is Vite's IndexHtmlTransformContext; the host adds the dev
    /// server. A throwing hook is an `Err`, as in Vite.
    #[inline]
    pub async fn transform_index_html(&self, html: &str, ctx_json: &str) -> Result<String, String> {
        Ok(self
            .call("transformIndexHtml", &[html, ctx_json])
            .await?
            .unwrap_or_else(|| html.to_string()))
    }

    /// One group of a build's transformIndexHtml hooks, as Vite's
    /// vite:build-html runs them: `"pre"` (the `order: "pre"` ones, on the
    /// page source before its scripts are read) or `"post"` (the rest, once
    /// the bundle is written).
    pub async fn transform_index_html_phase(
        &self,
        html: &str,
        ctx_json: &str,
        phase: &str,
    ) -> Result<String, String> {
        Ok(self
            .call("transformIndexHtmlPhase", &[html, ctx_json, phase])
            .await?
            .unwrap_or_else(|| html.to_string()))
    }

    #[inline]
    pub async fn build_start(&self) -> Result<Vec<ChunkEmit>, String> {
        let Some(raw) = self.call("buildStart", &[]).await? else {
            return Ok(Vec::new());
        };
        Ok(serde_json::from_str::<serde_json::Value>(&raw)
            .map(|v| emitted_chunks(&v))
            .unwrap_or_default())
    }

    /// `buildEnd(error?)`: Rollup passes the error that failed the build, so
    /// plugins see a failed build too (`None` for a successful one).
    #[inline]
    pub async fn build_end(&self, error: Option<&str>) -> Result<(), String> {
        match error {
            Some(e) => self.call_unit("buildEnd", &[e]).await,
            None => self.call_unit("buildEnd", &[]).await,
        }
    }

    #[inline]
    pub async fn render_start(&self) -> Result<(), String> {
        self.call_unit("renderStart", &[]).await
    }

    #[inline]
    pub async fn watch_change(&self, file: &str, event: &str) -> Result<(), String> {
        self.core.note_change();
        self.call_unit("watchChange", &[file, event]).await
    }

    /// The dev server watcher's listeners hear `changes` (path, `create` |
    /// `update` | `delete`), as Vite's chokidar tells them of each event.
    pub async fn watcher_events(&self, changes: &[(String, &str)]) -> Result<(), String> {
        let json = serde_json::Value::Array(
            changes
                .iter()
                .map(|(path, kind)| serde_json::json!({ "path": path, "type": kind }))
                .collect(),
        )
        .to_string();
        self.core.note_change();
        self.call_unit("watcherEvents", &[json.as_str()]).await
    }

    /// Hands changed files to Start's import protection, which forgets what
    /// it learned about them (see `importProtectionChanged` in the host).
    pub async fn import_protection_changed(&self, files: &[String]) -> Result<(), String> {
        match self.core.boot.import_protection.get() {
            // The plugins were left out: nothing in the host learned of the files.
            Some(check) if !check.runner_environments => return Ok(()),
            // The environments the host created check through the dev
            // server's own, which forgets the files on both sides; the
            // plugins in the host's own lists are told as before.
            Some(check) => {
                for file in files {
                    check
                        .ip
                        .changed(crate::import_protection::Side::Client, file);
                    check
                        .ip
                        .changed(crate::import_protection::Side::Server, file);
                }
            }
            None => {}
        }
        let json = serde_json::to_string(files).map_err(|e| e.to_string())?;
        self.call_unit("importProtectionChanged", &[&json]).await
    }

    #[inline]
    pub async fn close_bundle(&self) -> Result<(), String> {
        self.call_unit("closeBundle", &[]).await
    }

    /// Vite's environment close: buildEnd, then closeBundle with what
    /// buildEnd threw (the close fails with it).
    pub async fn close_environment(&self) -> Result<(), String> {
        self.call_unit("closeEnvironment", &[]).await
    }

    /// The dev server's `close()`, which plugins wrap to dispose what `configureServer` started.
    pub async fn close_dev_server(&self) -> Result<(), String> {
        self.call_unit("closeDevServer", &[]).await
    }

    #[inline]
    pub async fn watch_files(&self) -> Result<Vec<String>, String> {
        let Some(json) = self.call("getWatchFiles", &[]).await? else {
            return Ok(Vec::new());
        };
        serde_json::from_str(&json).map_err(|e| e.to_string())
    }

    #[inline]
    pub async fn has_generate_bundle(&self) -> bool {
        self.call_flag("hasGenerateBundle", false).await
    }

    /// Fails open: only an explicit "false" skips the hook, so a wedged host
    /// still fails the build at the RPC instead of shipping untransformed HTML.
    #[inline]
    pub async fn has_transform_index_html(&self) -> bool {
        !matches!(self.call("hasTransformIndexHtml", &[]).await, Ok(Some(s)) if s == "false")
    }

    /// One bounded per-host fetch of the hook filter plan, so gates run on real
    /// filters from the first dispatch; a slow or wedged host degrades to fail-open.
    pub async fn prime_hook_plan(self: &std::sync::Arc<Self>) {
        use std::sync::atomic::Ordering;
        if self.hook_plan_fetched.load(Ordering::Acquire) {
            return;
        }
        if self.hook_plan_prime_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let fetch = self.ensure_hook_plan();
        if tokio::time::timeout(std::time::Duration::from_millis(500), fetch)
            .await
            .is_err()
        {
            // Keep trying off the request path; gates stay fail-open until
            // the plan lands.
            let host = std::sync::Arc::clone(self);
            tokio::spawn(async move { host.ensure_hook_plan().await });
        }
    }

    pub async fn build_hook_plan(&self) -> BuildHookPlan {
        self.ensure_hook_plan().await;
        self.hook_plan.read().unwrap().clone()
    }

    /// Dispatch the runner environments' `server.warmup` transforms
    /// (fire-and-forget, like Vite's warmup.ts); replies once dispatched.
    /// Returns `{environments, started}`, None when nothing was warmable.
    pub async fn warm_environments(&self) -> Result<Option<String>, String> {
        self.call("warmEnvironments", &[]).await
    }

    async fn ensure_hook_plan(&self) {
        use std::sync::atomic::Ordering;
        if self.hook_plan_fetched.load(Ordering::Acquire) {
            return;
        }
        let epoch = self.hook_plan_epoch.load(Ordering::Acquire);
        // Only a successful fetch is cached; a failure leaves the fail-open
        // default in place to be retried on the next call.
        if let Some(v) = self.call_json("getBuildHookPlan").await {
            if super::hook_gate_debug() {
                eprintln!("oj: hook plan: {v}");
            }
            let plan = BuildHookPlan {
                transform: HookFilterPlan::from_json(v.get("transform")),
                load: HookFilterPlan::from_json(v.get("load")),
                resolve_id: HookFilterPlan::from_json(v.get("resolveId")),
            };
            let flag = |key: &str| v.get(key).and_then(|b| b.as_bool()).unwrap_or(true);
            let mut slot = self.hook_plan.write().unwrap();
            if self.hook_plan_epoch.load(Ordering::Acquire) == epoch {
                *slot = plan;
                self.watch_change
                    .store(flag("watchChange"), Ordering::Release);
                self.hot_update.store(flag("hotUpdate"), Ordering::Release);
                self.hook_plan_fetched.store(true, Ordering::Release);
            }
        }
    }

    /// Whether this container's plugins take `watchChange` (fetched with
    /// the hook plan, refetched on a revive; true until then).
    pub fn wants_watch_change(&self) -> bool {
        self.watch_change.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether this container's plugins take `hotUpdate` (see
    /// [`PluginHost::wants_watch_change`]).
    pub fn wants_hot_update(&self) -> bool {
        self.hot_update.load(std::sync::atomic::Ordering::Acquire)
    }

    #[inline]
    pub fn hook_wants_transform(&self, id: &str, code: &str) -> bool {
        self.hook_plan
            .read()
            .unwrap()
            .transform
            .wants(id, Some(code))
    }

    /// [`Self::hook_wants_transform`] whatever the module's code: false only
    /// when no `transform` takes `id` under any.
    #[inline]
    pub fn hook_may_want_transform(&self, id: &str) -> bool {
        self.hook_plan.read().unwrap().transform.wants(id, None)
    }

    #[inline]
    pub fn hook_wants_load(&self, id: &str) -> bool {
        self.hook_plan.read().unwrap().load.wants(id, None)
    }

    /// [`Self::hook_wants_load`] for a module `vite:asset` would answer (a
    /// plain svg): only a `load` Vite runs before it is asked.
    #[inline]
    pub fn hook_wants_load_before_asset(&self, id: &str) -> bool {
        self.hook_plan.read().unwrap().load.wants_before_asset(id)
    }

    /// Whether a `load` or `transform` filter could claim `id`, its source
    /// unknown (see [`BuildHookPlan::claims_module`]).
    #[inline]
    pub fn hook_claims_module(&self, id: &str) -> bool {
        self.hook_plan.read().unwrap().claims_module(id)
    }

    /// Whether a `load` or `transform` id filter names `id` outright (see
    /// [`BuildHookPlan::names_module`]).
    #[inline]
    pub fn hook_names_module(&self, id: &str) -> bool {
        self.hook_plan.read().unwrap().names_module(id)
    }

    /// The hooks the host is running right now, oldest first (what a probe
    /// reports; see [`RunningHook`]). Empty when the host is gone.
    pub async fn running_hooks(&self) -> Vec<RunningHook> {
        let engine = self.core.engine.lock().unwrap().clone();
        let Some(engine) = engine else {
            return Vec::new();
        };
        match engine
            .call(self.core.host_module.clone(), "ojPing", Vec::new(), None)
            .await
        {
            Ok(answer) => running_hooks_of(&answer),
            Err(_) => Vec::new(),
        }
    }

    #[inline]
    pub fn hook_wants_resolve_id(&self, spec: &str) -> bool {
        self.hook_plan.read().unwrap().resolve_id.wants(spec, None)
    }

    #[inline]
    pub async fn generate_bundle(
        &self,
        bundle_json: &str,
        is_write: bool,
    ) -> Result<Option<String>, String> {
        self.call("generateBundle", &[bundle_json, bool_arg(is_write)])
            .await
    }

    #[inline]
    pub async fn has_render_chunk(&self) -> bool {
        self.call_flag("hasRenderChunk", false).await
    }

    /// `format` is the output's (`es`, `cjs`, `iife`, `umd`): the hooks'
    /// output options carry it, as a library build calls them per format.
    pub async fn render_chunk(
        &self,
        code: &str,
        chunk_json: &str,
        format: &str,
    ) -> Result<HostTransform, String> {
        let raw = self
            .call("renderChunk", &[code, chunk_json, format])
            .await?;
        Ok(HostTransform::parse(raw, code))
    }

    #[inline]
    pub async fn has_write_bundle(&self) -> bool {
        self.call_flag("hasWriteBundle", false).await
    }

    #[inline]
    pub async fn write_bundle(&self, bundle_json: &str, is_write: bool) -> Result<(), String> {
        self.call_unit("writeBundle", &[bundle_json, bool_arg(is_write)])
            .await
    }

    /// How the host serves requests. An already-pushed value returns without a round
    /// trip; only a host that blew the init deadline yields the default (watch `serve_info_updates` for the late push).
    pub async fn serve_info(&self) -> ServeInfo {
        if let Some(info) = *self.core.serve_info_push.borrow() {
            return info;
        }
        let rpc = self.call("getServeInfo", &[]).await;
        // The push may have landed while the RPC ran; it is the definitive value.
        if let Some(info) = *self.core.serve_info_push.borrow() {
            return info;
        }
        rpc.ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .map(|v| ServeInfo::from_json(&v))
            .unwrap_or_default()
    }

    /// Subscribe to `{ ojServeInfo }`: `None` until init completes; lets the
    /// caller activate the plugin-middleware path late.
    pub fn serve_info_updates(&self) -> tokio::sync::watch::Receiver<Option<ServeInfo>> {
        self.core.serve_info_push.subscribe()
    }

    /// Plugins still active after oj filters out natively reimplemented ones.
    /// Defaults to 1 on RPC failure so an uncertain host is never dropped.
    pub async fn plugin_count(&self) -> usize {
        self.call_ok("getPluginCount")
            .await
            .and_then(|s| s.parse().ok())
            .unwrap_or(1)
    }

    /// The active plugins' names, in order (Vite keys its dep pre-bundle on
    /// them). Empty on RPC failure.
    pub async fn plugin_names(&self) -> Vec<String> {
        self.call_json("getPluginNames")
            .await
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    /// `define` entries plugin `config()` hooks contributed, as (key, js
    /// expression) pairs, reaching oj's compile like Vite's merged `config.define`. Empty on RPC failure.
    pub async fn config_defines(&self) -> Vec<(String, String)> {
        let Some(v) = self.call_json("getPluginConfig").await else {
            return Vec::new();
        };
        v.get("define")
            .and_then(|d| d.as_object())
            .map(|d| {
                d.iter()
                    .map(|(k, v)| {
                        let expr = match v {
                            serde_json::Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        (k.clone(), expr)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn env_delta(&self) -> std::collections::BTreeMap<String, String> {
        self.call_ok("getEnvDelta")
            .await
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Whether any active plugin has a `transform` hook. Defaults to true on RPC
    /// failure so the per-module transform pass is never skipped by mistake.
    pub async fn has_transform(&self) -> bool {
        self.call_flag("getHasTransform", true).await
    }

    /// Whether any active plugin has a `resolveId` hook: only one can answer a
    /// bare import oj's resolver cannot. Defaults to true on RPC failure, so a
    /// plugin-served bare id is never failed by mistake.
    pub async fn has_resolve_id(&self) -> bool {
        self.call_flag("getHasResolveId", true).await
    }

    /// The `pre` resolveId hooks' `filter.id` patterns, empty when there is no
    /// such hook; `None` when one takes every id, or on RPC failure.
    pub async fn pre_resolve_id_filters(&self) -> Option<Vec<HookFilter>> {
        let pats: Option<Vec<serde_json::Value>> =
            serde_json::from_str(&self.call_ok("getPreResolveIdFilters").await?).ok()?;
        Some(pats?.iter().map(HookFilter::from_json).collect())
    }

    /// Whether any active plugin has a `load` hook (Vite runs load before the fs
    /// read). Defaults to false on RPC failure (the fs read alone is always correct).
    pub async fn has_load(&self) -> bool {
        self.call_flag("getHasLoad", false).await
    }

    /// `filter.code` include patterns of every object-form transform hook;
    /// dependency transforms are gated on these.
    pub async fn dep_transform_filters(&self) -> Vec<HookFilter> {
        self.call_ok("getDepTransformFilters")
            .await
            .map(|s| HookFilter::list_from_json(&s))
            .unwrap_or_default()
    }

    /// `filter.id` include patterns of every object-form `load` hook: deps cost
    /// no RPC unless a plugin asked for them.
    pub async fn dep_load_filters(&self) -> Vec<HookFilter> {
        self.call_ok("getDepLoadFilters")
            .await
            .map(|s| HookFilter::list_from_json(&s))
            .unwrap_or_default()
    }

    /// `filter.id` include patterns of every object-form `resolveId` hook: a
    /// non-bare import is offered to plugin resolveId only when it matches one.
    pub async fn resolve_id_filters(&self) -> Vec<HookFilter> {
        self.call_ok("getResolveIdFilters")
            .await
            .map(|s| HookFilter::list_from_json(&s))
            .unwrap_or_default()
    }

    /// Where this container's async reverse RPCs go (each container answers
    /// its own: a worker bundle's `this.resolve` ends in that bundle).
    pub fn set_rpc_request_sender(&self, tx: tokio::sync::mpsc::UnboundedSender<HostRpc>) {
        if self.is_stale() {
            return;
        }
        self.core
            .rpc_routes
            .lock()
            .unwrap()
            .insert(self.container, tx);
    }

    #[inline]
    pub async fn ws_message(&self, event: &str, data: &str) -> Result<(), String> {
        self.call_unit("wsMessage", &[event, data]).await
    }

    /// An HMR client connected: the host fires `server.ws.on("connection")`
    /// listeners (Vite's ws server emits one per accepted socket).
    #[inline]
    pub async fn ws_connection(&self) -> Result<(), String> {
        self.call_unit("wsConnection", &[]).await
    }

    #[inline]
    pub async fn emitted_files(&self) -> Result<Vec<EmittedFile>, String> {
        let Some(json) = self.call("getEmittedFiles", &[]).await? else {
            return Ok(Vec::new());
        };
        let arr: Vec<serde_json::Value> = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        Ok(arr
            .into_iter()
            .filter_map(|v| {
                let source = v.get("source")?.as_str()?;
                // A binary file's bytes come base64 behind the marker the
                // host puts on them (plugin-host.mjs emitFile).
                let source = match source.strip_prefix("\0base64:") {
                    Some(encoded) => {
                        use base64::Engine as _;
                        base64::engine::general_purpose::STANDARD
                            .decode(encoded)
                            .ok()?
                    }
                    None => source.as_bytes().to_vec(),
                };
                Some(EmittedFile {
                    file_name: v.get("fileName")?.as_str()?.to_string(),
                    source,
                })
            })
            .collect())
    }

    /// CSS that plugins (e.g. UnoCSS) routed through oj's `vite:css-post` shim.
    /// Returned as `(source_id, css)` pairs.
    pub async fn get_plugin_css(&self) -> Vec<(String, String)> {
        self.call_json("getPluginCss")
            .await
            .and_then(|v| {
                v.as_array().map(|a| {
                    a.iter()
                        .filter_map(|e| {
                            let css = e.get("css")?.as_str()?.to_string();
                            let id = e
                                .get("id")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                            Some((id, css))
                        })
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    /// One hook call into this handle's container.
    async fn call(&self, hook: &'static str, args: &[&str]) -> Result<Option<String>, String> {
        if self.is_stale() {
            return Err(format!(
                "plugin container {} died with its plugin host's engine",
                self.container
            ));
        }
        self.core.call(self.container, hook, args).await
    }

    /// Which of the host's engines is the one running: it goes up each time
    /// the engine is respawned. What an engine held (what its hooks said of
    /// the modules they saw) is gone with it.
    pub fn engine_generation(&self) -> u64 {
        self.core.revive.lock().unwrap().generation
    }

    /// [`PluginHost::engine_generation`] of an engine that is up: a host
    /// found dead is respawned first, by a call that asks nothing of the
    /// plugins, so that what runs next runs on the engine counted here. A
    /// dead host's count is still its last engine's: read as it stands, the
    /// next hook would respawn the host and run on an engine one later.
    pub async fn live_engine_generation(&self) -> u64 {
        if *self.core.host_gone.borrow() {
            let _ = self.call_ok("getTopLevelPluginCount").await;
        }
        self.engine_generation()
    }

    /// A worker container from an engine since revived: its id may name
    /// another bundle's container in the new one.
    fn is_stale(&self) -> bool {
        self.generation
            .is_some_and(|g| g != self.core.revive.lock().unwrap().generation)
    }

    async fn call_unit(&self, hook: &'static str, args: &[&str]) -> Result<(), String> {
        self.call(hook, args).await.map(|_| ())
    }

    /// A no-arg query, with any failure or empty reply as `None`.
    async fn call_ok(&self, hook: &'static str) -> Option<String> {
        self.call(hook, &[]).await.ok().flatten()
    }

    /// A no-arg query parsed as JSON; `None` on failure or bad JSON.
    /// The config's values once its configResolved hooks ran, when this host
    /// took the config extraction's run over (see `resolvedValues`).
    pub async fn resolved_values(&self) -> Option<serde_json::Value> {
        self.call_json("resolvedValues")
            .await
            .filter(|v| v.is_object())
    }

    async fn call_json(&self, hook: &'static str) -> Option<serde_json::Value> {
        serde_json::from_str(&self.call_ok(hook).await?).ok()
    }

    /// A no-arg `"true"` query; `default` when the call fails or returns nothing.
    async fn call_flag(&self, hook: &'static str, default: bool) -> bool {
        match self.call(hook, &[]).await {
            Ok(Some(s)) => s == "true",
            _ => default,
        }
    }

    /// A handle on `container` of `core`, its hook plan fail-open until fetched.
    fn over(core: std::sync::Arc<HostCore>, container: u32, generation: Option<u64>) -> PluginHost {
        PluginHost {
            core,
            container,
            generation,
            hook_plan: std::sync::RwLock::new(BuildHookPlan::fail_open()),
            hook_plan_fetched: std::sync::atomic::AtomicBool::new(false),
            hook_plan_prime_started: std::sync::atomic::AtomicBool::new(false),
            hook_plan_epoch: std::sync::atomic::AtomicU64::new(0),
            watch_change: std::sync::atomic::AtomicBool::new(true),
            hot_update: std::sync::atomic::AtomicBool::new(true),
            declared: std::sync::OnceLock::new(),
        }
    }

    /// A worker entry's bundle (Vite's bundleWorkerEntry): a container of its
    /// own on this host's engine, over `worker.plugins` called afresh, in the
    /// realm of the app's plugins so the two share module state as under
    /// Vite. Its resolved config is `isWorker` with `chain`, the bundle chain.
    /// Close it with [`PluginHost::close_container`] once the bundle is done.
    pub async fn open_worker_container(&self, chain: &[String]) -> Result<PluginHost, String> {
        let chain = serde_json::to_string(chain).map_err(|e| e.to_string())?;
        let id = self
            .core
            .call(self.container, "openWorkerContainer", &[&chain])
            .await?
            .and_then(|id| id.parse::<u32>().ok())
            .ok_or("the plugin host opened no worker container")?;
        let generation = self.core.revive.lock().unwrap().generation;
        let worker = PluginHost::over(std::sync::Arc::clone(&self.core), id, Some(generation));
        // Gated by `worker.plugins`' own filters, not the app's.
        worker.ensure_hook_plan().await;
        Ok(worker)
    }

    /// Start's import protection, when oj checks imports in place of the
    /// plugins this host left out (`ojNativeImportProtection`): what the
    /// client bundle and the server render check with. Every container of
    /// the host shares it, as Start's plugin shares its state across
    /// environments. None where the check is for the environments the host
    /// creates from the app's Vite alone ([`ImportCheck`]): Start's plugins
    /// stay in the host's own lists and check the client bundle themselves,
    /// so a bundle that took this one too would check every import twice;
    /// the `importProtection` ctx RPC and
    /// [`import_protection_changed`](Self::import_protection_changed) read
    /// the slot directly.
    pub fn import_protection(
        &self,
    ) -> Option<std::sync::Arc<crate::import_protection::ImportProtection>> {
        self.core
            .boot
            .import_protection
            .get()
            .filter(|check| !check.runner_environments)
            .map(|check| std::sync::Arc::clone(&check.ip))
    }

    /// Sets [`import_protection`](Self::import_protection), for a host
    /// spawned with `ojNativeImportProtection`. The first call stands.
    pub fn set_import_protection(
        &self,
        import_protection: std::sync::Arc<crate::import_protection::ImportProtection>,
    ) {
        let _ = self.core.boot.import_protection.set(ImportCheck {
            ip: import_protection,
            runner_environments: false,
        });
    }

    /// Another Vite environment on this host's plugin instances (Vite's
    /// createServer gives every environment a container over the one plugin
    /// array): `name`'s, with the framework plugins oj reimplements left out
    /// when `leave_out`, its `this.resolve` ending in a bundle's own
    /// resolution when `bundle`. One of the host's own environment is that
    /// environment (one buildStart). A respawned engine reopens it.
    pub async fn open_environment_container(
        &self,
        name: &str,
        leave_out: bool,
        bundle: bool,
    ) -> Result<std::sync::Arc<PluginHost>, String> {
        self.core.drop_discarded().await;
        let (spec, handle) = self.core.declare_environment(name, leave_out, bundle);
        let id = handle.container;
        // Recorded first: a revive racing the open reopens it from the seed.
        self.core
            .environments
            .lock()
            .unwrap()
            .push((spec.clone(), std::sync::Arc::downgrade(&handle)));
        let open = || async {
            self.core
                .call(
                    MAIN_CONTAINER,
                    "openEnvironmentContainer",
                    &[&spec.to_string()],
                )
                .await
        };
        let generation = || self.core.revive.lock().unwrap().generation;
        let mut tried = generation();
        let mut opened = open().await;
        // An engine that died meanwhile comes back with the container (its
        // seed lists it): a later call revives it, and the open adopts it,
        // also when another caller revived it first. A revive held back
        // (respawn spacing, an addon that cannot be re-registered) fails the
        // call at once, so the retries wait between calls, within a bound.
        let deadline = tokio::time::Instant::now() + 3 * PLUGIN_HOST_RESPAWN_SPACING;
        while opened.is_err() && tokio::time::Instant::now() < deadline {
            if generation() == tried {
                if !(*self.core.host_gone.borrow() && self.core.can_revive()) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            tried = generation();
            opened = open().await;
        }
        if let Err(e) = opened {
            self.core
                .environments
                .lock()
                .unwrap()
                .retain(|(s, _)| s["id"] != id);
            // A live engine that opened it anyway (from a seed) drops it.
            if !*self.core.host_gone.borrow() {
                let _ = self.core.call(id, "closeContainer", &["environment"]).await;
            }
            return Err(e);
        }
        handle.ensure_hook_plan().await;
        Ok(handle)
    }

    /// How many plugins the host's config lists before any environment
    /// drops one (`applyToEnvironment`): a host whose client runs none may
    /// still run some elsewhere. Defaults to 1 on RPC failure.
    pub async fn top_level_plugin_count(&self) -> usize {
        self.call_ok("getTopLevelPluginCount")
            .await
            .and_then(|s| s.parse().ok())
            .unwrap_or(1)
    }

    /// Drops this handle's environment container from the host, for one
    /// whose opener could not use it (a bundle that failed to read its
    /// facts): the engine holds it no longer, a respawned one does not
    /// reopen it, and the handle answers no more hooks. A container in use
    /// is never dropped, and neither is the host's own.
    pub async fn discard_environment_container(&self) {
        if self.generation.is_some() || self.container == MAIN_CONTAINER {
            return;
        }
        let id = self.container;
        self.core
            .environments
            .lock()
            .unwrap()
            .retain(|(spec, _)| spec["id"] != id);
        // Its bundler-resolve route, and the task parked on it.
        self.core.rpc_routes.lock().unwrap().remove(&id);
        // An engine being respawned may have taken the container from the
        // seed already: it is dropped there once the engine is up (the next
        // environment container to open asks).
        self.core.discarded.lock().unwrap().insert(id);
        self.core.drop_discarded().await;
    }

    /// How many environment containers the host keeps open, each reopened
    /// on every engine it respawns.
    pub fn environment_containers(&self) -> usize {
        self.core.environments.lock().unwrap().len()
    }

    /// Drops this handle's worker container from the host (its plugins answer
    /// no more hooks); the host's own and its environment containers are never closed.
    pub async fn close_container(&self) -> Result<(), String> {
        // A stale handle's container died with its engine, and its id may
        // be a live bundle's now.
        if self.generation.is_none() || self.is_stale() {
            return Ok(());
        }
        self.core.rpc_routes.lock().unwrap().remove(&self.container);
        self.core
            .boot
            .bundles
            .lock()
            .unwrap()
            .remove(&self.container);
        // A dead host's containers died with it: the call would respawn it
        // to close an id the new engine never opened, or has since given
        // to another bundle.
        if *self.core.host_gone.borrow() {
            return Ok(());
        }
        self.call_unit("closeContainer", &[]).await
    }

    /// The bundle this container's hooks run inside from now on (a bundle's
    /// buildStart): its `this.getModuleInfo` and `this.getModuleIds` read
    /// that bundle's graph.
    pub fn set_bundle_graph(&self, graph: Arc<dyn BundleGraph>) {
        if self.is_stale() {
            return;
        }
        self.core
            .boot
            .bundles
            .lock()
            .unwrap()
            .insert(self.container, graph);
    }

    /// The container's bundle is over: its graph goes, and with it the
    /// module table rolldown's context keeps alive (every module's code),
    /// now rather than when the next bundle's buildStart replaces it. A
    /// `this.getModuleInfo` asked in between answers from the container's
    /// own records.
    pub fn clear_bundle_graph(&self) {
        self.core
            .boot
            .bundles
            .lock()
            .unwrap()
            .remove(&self.container);
    }

    /// Fail-open gates until the plan is fetched again (a respawned engine).
    fn reset_hook_plan(&self) {
        use std::sync::atomic::Ordering;
        let mut slot = self.hook_plan.write().unwrap();
        self.hook_plan_epoch.fetch_add(1, Ordering::AcqRel);
        *slot = BuildHookPlan::fail_open();
        self.watch_change.store(true, Ordering::Release);
        self.hot_update.store(true, Ordering::Release);
        drop(slot);
        self.hook_plan_fetched.store(false, Ordering::Release);
        self.hook_plan_prime_started.store(false, Ordering::Release);
    }

    /// Whether the host finished its top-level init (the serve-info push, or
    /// any RPC reply, whichever came first).
    pub fn is_initialized(&self) -> bool {
        self.core.is_initialized()
    }

    /// Live updates of the initialized flag, for waiters keyed on the init
    /// transition itself (the watcher's SSR catch-up replay).
    pub fn initialized_updates(&self) -> tokio::sync::watch::Receiver<bool> {
        self.core.initialized_updates()
    }

    /// When an uninitialized boot turns loud, measured from spawn.
    pub fn init_warn_at(&self) -> tokio::time::Instant {
        self.core.init_warn_at()
    }

    /// Live updates of the host-gone flag.
    pub fn host_gone_updates(&self) -> tokio::sync::watch::Receiver<bool> {
        self.core.host_gone_updates()
    }

    /// Init-failure evidence updates.
    pub fn init_failure_updates(&self) -> tokio::sync::watch::Receiver<bool> {
        self.core.init_failure_updates()
    }

    /// Resync-executed counter updates.
    pub fn resync_done_updates(&self) -> tokio::sync::watch::Receiver<u64> {
        self.core.resync_done_updates()
    }

    /// Resolves when the host is gone.
    pub(crate) async fn host_gone_wait(&self) {
        self.core.host_gone_wait().await
    }

    /// Whether a dead host may still come back.
    pub fn can_revive(&self) -> bool {
        self.core.can_revive()
    }

    /// Retire the engine now, with every container on it.
    pub fn shutdown(&self) {
        self.core.shutdown()
    }

    pub fn set_server_events_sender(
        &self,
        tx: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    ) {
        self.core.set_server_events_sender(tx)
    }

    /// The dev server's defines for `moduleInfo` compiles (`oj build` leaves it unset).
    pub fn set_import_meta_env(&self, env: Arc<oj_compiler::ImportMetaEnv>) {
        self.core.set_import_meta_env(env)
    }

    /// The dev server's resolvers for `this.resolve` (`oj build` leaves them unset).
    pub fn set_resolvers(&self, resolvers: EnvResolvers) {
        let _ = self.core.boot.resolvers.base.set(resolvers);
    }

    /// The route splitter for the environments this host creates from the
    /// app's Vite ([`RouteSplitter`]): a Start boot whose routes oj splits
    /// sets it, and every generation's engine answers `routeSplit` with it.
    pub fn set_route_splitter(&self, splitter: Arc<dyn RouteSplitter>) {
        let _ = self.core.boot.route_splitter.set(splitter);
    }

    /// Environment `name`'s plugin-facing resolver (see [`EnvResolvers`]), or
    /// None when the dev server set none.
    pub fn environment_resolver(&self, name: &str, server: bool) -> Option<Arc<OjResolver>> {
        self.core.boot.resolvers.for_environment(name, server)
    }

    /// Environment `name`'s plugin-facing resolver under its own consumer.
    pub fn own_environment_resolver(&self, name: &str) -> Option<Arc<OjResolver>> {
        let resolvers = &self.core.boot.resolvers;
        resolvers.for_environment(name, resolvers.is_server(name))
    }

    /// Drops the cached lookups of every environment's resolver (see
    /// [`crate::hmr::drop_resolver_misses`]).
    pub fn clear_environment_resolvers(&self) {
        self.core.boot.resolvers.clear_caches()
    }

    /// The client pre-bundle lookup, set once the dev server's deps exist;
    /// a no-op before [`Self::set_resolvers`].
    pub fn set_optimized_dep(&self, lookup: OptimizedDep) {
        if let Some(r) = self.core.boot.resolvers.base.get() {
            let _ = r.optimized_dep.set(lookup);
        }
    }

    pub fn set_ws_sender(&self, tx: tokio::sync::broadcast::Sender<String>) {
        self.core.set_ws_sender(tx)
    }

    /// Answers the host's async reverse RPC `id`.
    pub fn rpc_reply(&self, id: u64, result: Result<serde_json::Value, String>) {
        self.core.rpc_reply(id, result)
    }
}

impl HostCore {
    /// A fresh environment container's spec and handle (not yet recorded).
    fn declare_environment(
        self: &std::sync::Arc<Self>,
        name: &str,
        leave_out: bool,
        bundle: bool,
    ) -> (serde_json::Value, std::sync::Arc<PluginHost>) {
        let id = self
            .next_environment
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let spec =
            serde_json::json!({ "id": id, "name": name, "leaveOut": leave_out, "bundle": bundle });
        let handle = std::sync::Arc::new(PluginHost::over(std::sync::Arc::clone(self), id, None));
        (spec, handle)
    }

    /// Drops the discarded environment containers from the engine, when one
    /// is up: a dead host is not respawned for it, and keeps them for the
    /// engine that comes.
    async fn drop_discarded(&self) {
        if *self.host_gone.borrow() {
            return;
        }
        let ids: Vec<u32> = self.discarded.lock().unwrap().drain().collect();
        for id in ids {
            let _ = self.call(id, "closeContainer", &["environment"]).await;
        }
    }

    /// The host's own container, while a handle on it lives.
    fn main_container(&self) -> Option<std::sync::Arc<PluginHost>> {
        self.main.get().and_then(std::sync::Weak::upgrade)
    }

    /// The live handles on the containers every generation re-creates.
    fn durable_containers(&self) -> Vec<std::sync::Arc<PluginHost>> {
        let mut out: Vec<_> = self.main_container().into_iter().collect();
        out.extend(
            self.environments
                .lock()
                .unwrap()
                .iter()
                .filter_map(|(_, h)| h.upgrade()),
        );
        out
    }

    /// Boot one engine GENERATION onto `host` (initial spawn and every revive). A
    /// superseded `generation` abandons the just-spawned engine: racing ignites must never leave a live loser.
    fn ignite(host: &std::sync::Arc<HostCore>, generation: u64) -> Result<(), String> {
        Self::ignite_with(host, generation, None)
    }

    fn ignite_with(
        host: &std::sync::Arc<HostCore>,
        generation: u64,
        warm: Option<(
            std::sync::Arc<oj_js::JsEngine>,
            tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        )>,
    ) -> Result<(), String> {
        host.write_host_module()?;
        // Pushes arrive as values on `post_rx`, so nothing a plugin prints can
        // splice into the protocol.
        let (engine, post_rx) = match warm {
            Some(warm) => warm,
            None => {
                let (post_tx, post_rx) = tokio::sync::mpsc::unbounded_channel();
                (std::sync::Arc::new(host.spawn_engine(post_tx)?), post_rx)
            }
        };
        {
            let revive = host.revive.lock().unwrap();
            // A shutdown racing this boot must not gain a live engine it can no
            // longer take, and a newer revive must not gain a live loser.
            if revive.generation != generation
                || host.shut_down.load(std::sync::atomic::Ordering::SeqCst)
            {
                drop(revive);
                engine.abandon();
                return Err("superseded by a newer respawn or a shutdown".into());
            }
            *host.engine.lock().unwrap() = Some(std::sync::Arc::clone(&engine));
        }
        Self::spawn_boot_task(host, engine, generation);
        Self::spawn_push_dispatcher(host, post_rx, generation);
        Self::spawn_stall_monitor(host);
        Ok(())
    }

    /// Written atomically (tmp + rename): hosts spawn concurrently, and a
    /// truncating write could hand a sibling engine a half-written module.
    fn write_host_module(&self) -> Result<(), String> {
        let script = PathBuf::from(&self.host_module);
        if let Some(parent) = script.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let _ = ensure_asset(
            oj_cache::cache_root(&self.boot.root).as_path(),
            "discovered-deps.mjs",
            DISCOVERED_DEPS_JS,
        );
        ensure_asset(
            oj_cache::cache_root(&self.boot.root).as_path(),
            "vite-config-node.mjs",
            VITE_CONFIG_NODE_JS,
        )
        .map_err(|e| e.to_string())?;
        ensure_asset(
            oj_cache::cache_root(&self.boot.root).as_path(),
            "native-plugins.mjs",
            NATIVE_PLUGINS_JS,
        )
        .map_err(|e| e.to_string())?;
        ensure_asset(
            oj_cache::cache_root(&self.boot.root).as_path(),
            "vite-html.mjs",
            VITE_HTML_JS,
        )
        .map_err(|e| e.to_string())?;
        ensure_asset(
            oj_cache::cache_root(&self.boot.root).as_path(),
            "sourcemap-combine.mjs",
            SOURCEMAP_COMBINE_JS,
        )
        .map_err(|e| e.to_string())?;
        super::ensure_glob_assets(oj_cache::cache_root(&self.boot.root).as_path())
            .map_err(|e| e.to_string())?;
        if std::fs::read(&script).ok().as_deref() != Some(PLUGIN_HOST_JS.as_bytes()) {
            let tmp = script.with_extension(format!("tmp-{}.mjs", std::process::id()));
            std::fs::write(&tmp, PLUGIN_HOST_JS).map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, &script).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// A fresh engine whose pushes arrive on `post_tx` and whose reverse ctx-RPC
    /// is answered by [`ctx_rpc`].
    fn spawn_engine(
        &self,
        post_tx: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    ) -> Result<oj_js::JsEngine, String> {
        new_host_engine(
            &self.boot.root,
            self.boot.memory_limit_bytes,
            self.boot.registry.clone(),
            Arc::clone(&self.boot.import_meta_env),
            Arc::clone(&self.boot.resolvers),
            Arc::clone(&self.boot.route_splitter),
            Arc::clone(&self.boot.import_protection),
            Arc::clone(&self.boot.start_compile),
            Arc::clone(&self.boot.runner_fetch),
            Arc::clone(&self.boot.bundles),
            post_tx,
            self.boot.runtime.clone(),
            Arc::clone(&self.boot.boot_preseed),
            self.boot.stand_ins.clone(),
        )
    }

    /// BOOT task: seed the host's identity, then trigger top-level init via a trivial
    /// export. No deadline (the Rust-side watches own boot patience); a top-level throw declares the host gone.
    fn spawn_boot_task(
        host: &std::sync::Arc<HostCore>,
        engine: std::sync::Arc<oj_js::JsEngine>,
        generation: u64,
    ) {
        let host = std::sync::Arc::clone(host);
        let mut seed = host.boot.boot_seed.clone();
        seed["containers"] = serde_json::Value::Array(
            host.environments
                .lock()
                .unwrap()
                .iter()
                .map(|(spec, _)| spec.clone())
                .collect(),
        );
        let host_module = host.host_module.clone();
        tokio::spawn(async move {
            let seeded = match ensure_boot_module(&host.boot.root) {
                Ok(boot_module) => engine
                    .call(boot_module, "seed", vec![seed], None)
                    .await
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e),
            };
            if let Err(e) = seeded {
                host.declare_gone(&format!("plugin host boot prelude failed: {e}"), generation);
                return;
            }
            match engine
                .call(host_module, "ojHostReady", Vec::new(), None)
                .await
            {
                // The `{ ojInit }` push already flipped `initialized`; the reply is
                // the error path's carrier. Deliver a bind-time announce this host missed.
                Ok(_) => {
                    let listener = DEV_LISTENER.lock().unwrap().clone();
                    if let Some((port, interface)) = listener {
                        host.announce_dev_listener(port, &interface);
                    }
                }
                Err(oj_js::EngineError::Closed) => {}
                Err(e) => {
                    host.declare_gone(
                        &format!("plugin host failed to initialize: {e}"),
                        generation,
                    );
                }
            }
        });
    }

    /// The PUSH DISPATCHER: control pushes arrive whole on the engine channel;
    /// hook replies come back on their own call futures.
    fn spawn_push_dispatcher(
        host: &std::sync::Arc<HostCore>,
        mut post_rx: tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        generation: u64,
    ) {
        let host = std::sync::Arc::clone(host);
        tokio::spawn(async move {
            while let Some(msg) = post_rx.recv().await {
                // Drain and drop pushes from a superseded or declared-dead generation:
                // a stale `ojInit` would open the call gate before the NEW engine evaluated its module.
                if *host.host_gone.borrow() || host.revive.lock().unwrap().generation != generation
                {
                    continue;
                }
                host.dispatch_push(&msg);
            }
            // Push channel closed = engine thread exited: fail future calls fast.
            // Generation-guarded: an abandoned engine's late exit must not kill the fresh generation.
            let revive = host.revive.lock().unwrap();
            if revive.generation == generation {
                drop(revive);
                let _ = host.host_gone.send_replace(true);
            }
        });
    }

    fn dispatch_push(self: &std::sync::Arc<Self>, msg: &serde_json::Value) {
        if let Some(id) = msg.get("rpc").and_then(|v| v.as_u64()) {
            let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
            let args = match msg.get("args") {
                Some(serde_json::Value::Array(args)) => args.clone(),
                _ => Vec::new(),
            };
            let rpc = HostRpc {
                id,
                method: method.to_string(),
                args,
            };
            // The container whose bundle asks answers it. Without one to
            // answer (`oj build`), fail the call: an unanswered one would
            // leave its hook awaiting forever.
            let container = msg
                .get("container")
                .and_then(|c| c.as_u64())
                .and_then(|c| u32::try_from(c).ok())
                .unwrap_or(MAIN_CONTAINER);
            let route = self.rpc_routes.lock().unwrap().get(&container).cloned();
            match route {
                Some(tx) => {
                    if let Err(e) = tx.send(rpc) {
                        self.rpc_reply(id, Err(format!("no handler for {}", e.0.method)));
                    }
                }
                None => self.rpc_reply(id, Err(format!("no handler for {method}"))),
            }
        } else if let Some(info) = msg.get("ojServeInfo") {
            self.serve_info_push
                .send_replace(Some(ServeInfo::from_json(info)));
            self.mark_initialized();
        } else if msg.get("ojInit").is_some() {
            // Unconditional init-complete, sent in BOTH modes: build mode
            // has no ojServeInfo push, and the gate must not wait for the first reply.
            self.mark_initialized();
        } else if msg.get("ojResyncDone").is_some() {
            // An enqueued resync actually ran; see resync_done.
            self.resync_done.send_modify(|c| *c += 1);
        } else if msg.get("ojInitProgress").is_some() {
            // Real init milestone: wedge evidence is stale, the stall monitor re-arms.
            self.init_progress_seen.send_modify(|c| *c += 1);
            let _ = self.init_failed.send_replace(false);
        } else if let Some(ev) = msg.get("ojServer") {
            if matches!(
                ev.get("action").and_then(|a| a.as_str()),
                Some("invalidate" | "invalidateAll")
            ) {
                self.note_change();
            }
            let mut early = self.early_server_events.lock().unwrap();
            match self.server_events.get() {
                Some(tx) => {
                    let _ = tx.send(ev.clone());
                }
                None => early.push(ev.clone()),
            }
        } else if let Some(ws) = msg.get("ojWs") {
            if let Some(tx) = self.ws_out.get() {
                let payload = ws_push_payload(ws);
                if !payload.is_empty() {
                    let _ = tx.send(payload);
                }
            }
        }
    }

    /// Init completed (or a reply proved it): open the gate, clear the evidence.
    fn mark_initialized(&self) {
        let _ = self.initialized.send_replace(true);
        let _ = self.init_failed.send_replace(false);
    }

    /// Init STALL MONITOR, wedge evidence independent of any caller's window: a
    /// full RPC-scale window with NO milestone flips `init_failed`, progress clears it. Calls never consult it.
    fn spawn_stall_monitor(host: &std::sync::Arc<HostCore>) {
        let host = std::sync::Arc::clone(host);
        let stall_wait = host.boot.stall_wait;
        tokio::spawn(async move {
            let mut init_rx = host.initialized.subscribe();
            let mut gone_rx = host.host_gone.subscribe();
            let mut prog_rx = host.init_progress_seen.subscribe();
            loop {
                if *init_rx.borrow_and_update() || *gone_rx.borrow_and_update() {
                    return;
                }
                let _ = prog_rx.borrow_and_update();
                let deadline = tokio::time::Instant::now() + stall_wait;
                let mut stalled = false;
                tokio::select! {
                    biased;
                    changed = init_rx.changed() => { if changed.is_err() { return; } }
                    changed = gone_rx.changed() => { if changed.is_err() { return; } }
                    changed = prog_rx.changed() => { if changed.is_err() { return; } }
                    _ = tokio::time::sleep_until(deadline) => { stalled = true; }
                }
                if stalled {
                    let _ = host.init_failed.send_replace(true);
                    // Window spent: re-arm only on new progress; the reader clears the evidence.
                    loop {
                        tokio::select! {
                            biased;
                            changed = init_rx.changed() => {
                                if changed.is_err() || *init_rx.borrow() { return; }
                            }
                            changed = gone_rx.changed() => {
                                if changed.is_err() || *gone_rx.borrow() { return; }
                            }
                            changed = prog_rx.changed() => {
                                if changed.is_err() { return; }
                                break;
                            }
                        }
                    }
                }
            }
        });
    }

    /// Whether a dead host may still come back: budget left, and never after an
    /// on-purpose `shutdown`.
    pub fn can_revive(&self) -> bool {
        !self.shut_down.load(std::sync::atomic::Ordering::SeqCst)
            && self.revive.lock().unwrap().attempts < PLUGIN_HOST_RESPAWN_LIMIT
    }

    /// Revive a dead host with a fresh generation, bounded by lifetime budget and
    /// spacing (see `ReviveState`). Returns whether the host is now (or already was) live.
    fn try_revive(&self) -> bool {
        if self.shut_down.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let Some(host) = self.self_ref.get().and_then(std::sync::Weak::upgrade) else {
            return false;
        };
        let mut revive = self.revive.lock().unwrap();
        if !*self.host_gone.borrow() {
            // A concurrent caller already revived it (or the report was stale).
            return true;
        }
        if revive.attempts >= PLUGIN_HOST_RESPAWN_LIMIT {
            return false;
        }
        if let Some(last) = revive.last {
            if last.elapsed() < PLUGIN_HOST_RESPAWN_SPACING {
                // Too soon: fail fast instead of stacking engines against a recurring wedge.
                return false;
            }
        }
        // Re-registering an addon whose every runtime is gone can crash the process
        // (napi-rs pre-3.10): refuse only for addons this host's own teardown orphaned; no attempt is consumed.
        let orphaned = oj_js::addons_pending_unsafe_reregistration();
        if let Some(addon) = orphaned
            .iter()
            .find(|p| !revive.pending_before.contains(*p))
        {
            revive.last = Some(std::time::Instant::now());
            eprintln!(
                "oj: not respawning the plugin host: native addon {} was torn down with it and re-registering can crash (napi-rs before 3.10); restart the dev server to recover",
                addon.display()
            );
            oj_diag::emit(
                oj_diag::Event::new(
                    oj_diag::Kind::HostExhausted,
                    format!(
                        "not respawning the plugin host: native addon {} was torn down with it",
                        addon.display()
                    ),
                )
                .source(oj_diag::Source::Host),
            );
            return false;
        }
        revive.attempts += 1;
        revive.last = Some(std::time::Instant::now());
        revive.generation += 1;
        revive.reported = false;
        eprintln!(
            "oj: respawning the plugin host (attempt {} of {PLUGIN_HOST_RESPAWN_LIMIT})",
            revive.attempts
        );
        oj_diag::emit(
            oj_diag::Event::new(
                oj_diag::Kind::HostRespawn,
                format!(
                    "respawning the plugin host (attempt {} of {PLUGIN_HOST_RESPAWN_LIMIT})",
                    revive.attempts
                ),
            )
            .source(oj_diag::Source::Host)
            .warn(),
        );
        self.reset_generation_state();
        let generation = revive.generation;
        drop(revive);
        match Self::ignite(&host, generation) {
            Ok(()) => {
                // Lift the death flag last: a caller sees a dead host or a fully re-armed one.
                let _ = self.host_gone.send_replace(false);
                if let Some(runtime) = &self.boot.runtime {
                    for handle in self.durable_containers() {
                        runtime.spawn(async move { handle.ensure_hook_plan().await });
                    }
                }
                true
            }
            Err(e) => {
                eprintln!("oj: plugin host respawn failed: {e}");
                oj_diag::emit(
                    oj_diag::Event::new(
                        oj_diag::Kind::HostRespawn,
                        format!("plugin host respawn failed: {e}"),
                    )
                    .source(oj_diag::Source::Host),
                );
                false
            }
        }
    }

    /// Reset per-generation state BEFORE the new engine can push: init pending
    /// again, evidence cleared, stale serve info dropped. The fresh engine
    /// re-evaluates the plugins file: hook plan fail-open now, the refetch restores precise gating.
    fn reset_generation_state(&self) {
        let _ = self.initialized.send_replace(false);
        let _ = self.init_failed.send_replace(false);
        self.serve_info_push.send_replace(None);
        // Worker containers died with the old engine, their routes with them;
        // the host's own and its environment containers come back and refetch.
        self.rpc_routes.lock().unwrap().retain(|&container, _| {
            container == MAIN_CONTAINER || container >= ENVIRONMENT_CONTAINERS
        });
        for handle in self.durable_containers() {
            handle.reset_hook_plan();
        }
        *self.spawned.lock().unwrap() = tokio::time::Instant::now();
    }

    /// Fire-and-forget `serverListening` delivery (see [`dev_listener_bound`]):
    /// a failure only means this host's plugins never see "listening".
    pub(crate) fn announce_dev_listener(self: &std::sync::Arc<Self>, port: u16, interface: &str) {
        let host = std::sync::Arc::clone(self);
        let interface = interface.to_string();
        tokio::spawn(async move {
            let _ = host
                .call(
                    MAIN_CONTAINER,
                    "serverListening",
                    &[&port.to_string(), &interface, plugin_host_origin_token()],
                )
                .await;
        });
    }

    /// A change the host is about to hear of, or has pushed: runs begun
    /// before it are never shared with calls made after it (see `in_flight`).
    pub(crate) fn note_change(&self) {
        self.changes
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// One hook call into `container`. The hook is a name from the host's
    /// fixed set, a literal at every call site, so what records it (a
    /// shared run's subject) points at the binary instead of copying it.
    async fn call(
        &self,
        container: u32,
        hook: &'static str,
        args: &[&str],
    ) -> Result<Option<String>, String> {
        if *self.host_gone.borrow() && !self.try_revive() {
            return Err("plugin host exited".into());
        }
        self.wait_for_init().await?;
        if !shares_a_run(hook) {
            return self.run_hook(container, hook, shared_args(args)).await;
        }
        let Some(core) = self.self_ref.get().and_then(std::sync::Weak::upgrade) else {
            return self.run_hook(container, hook, shared_args(args)).await;
        };
        let subject = InFlightSubject::of(container, hook, args);
        let changes = self.changes.load(std::sync::atomic::Ordering::Acquire);
        let shared = {
            let mut in_flight = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let same = in_flight
                .get(&subject)
                .and_then(|runs| runs.iter().find(|r| r.key.is_call(changes, args)));
            match same {
                Some(run) => run.call.clone(),
                None => {
                    // The arguments are copied once, for the key and the
                    // engine call both: a module's code is not written
                    // out again for either.
                    let key = std::sync::Arc::new(InFlightKey {
                        subject: std::sync::Arc::new(subject),
                        args: shared_args(args),
                        changes,
                    });
                    let run = tokio::spawn({
                        let key = std::sync::Arc::clone(&key);
                        async move {
                            // Dropped however the run ends, a panic
                            // included: a key left behind would hand every
                            // later identical call this run's failure.
                            let done = InFlightDone { core, key };
                            let args = std::sync::Arc::clone(&done.key.args);
                            done.core
                                .run_hook(container, done.key.subject.hook, args)
                                .await
                        }
                    });
                    let run: InFlightCall =
                        futures_util::FutureExt::shared(futures_util::FutureExt::boxed(
                            futures_util::FutureExt::map(run, |joined| match joined {
                                Ok(result) => result,
                                Err(e) => Err(format!("plugin hook task failed: {e}")),
                            }),
                        ));
                    in_flight
                        .entry(std::sync::Arc::clone(&key.subject))
                        .or_default()
                        .push(InFlightRun {
                            key,
                            call: run.clone(),
                        });
                    run
                }
            }
        };
        shared.await
    }

    /// Init gate, BEFORE anything reaches the engine: the host answers hooks
    /// only after top-level init, and a job submitted to a wedged mid-init
    /// isolate would queue behind the wedge and be blamed on the hook.
    /// Deliberately UNBOUNDED, like a Vite request (which can only exist
    /// after `initServer` resolved): elapsed time is a slow boot, not a
    /// wedge, so it only logs; the stall monitor owns wedge evidence, and
    /// only host death (host_gone) fails the wait.
    async fn wait_for_init(&self) -> Result<(), String> {
        let mut init_rx = self.initialized.subscribe();
        if *init_rx.borrow_and_update() {
            return Ok(());
        }
        let mut host_gone_rx = self.host_gone.subscribe();
        // A death flipped before this subscribe is already "seen" (changed()
        // never fires for it): consult the value once after subscribing.
        if *host_gone_rx.borrow_and_update() {
            return Err("plugin host exited".into());
        }
        let mut progress = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(30),
        );
        loop {
            tokio::select! {
                biased;
                changed = init_rx.changed() => {
                    if changed.is_err() || *init_rx.borrow() {
                        return Ok(());
                    }
                }
                changed = host_gone_rx.changed() => {
                    if changed.is_err() || *host_gone_rx.borrow() {
                        return Err("plugin host exited".into());
                    }
                }
                _ = progress.tick() => self.log_init_progress(),
            }
        }
    }

    /// One "still initializing" line per interval across concurrent waiters.
    fn log_init_progress(&self) {
        let elapsed = self.spawned.lock().unwrap().elapsed().as_secs();
        let mut last = self
            .init_progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.elapsed().as_secs() >= 29 {
            *last = std::time::Instant::now();
            eprintln!("oj: plugin host still initializing ({elapsed}s)…");
        }
    }

    /// Runs one hook with NO deadline of its own: Vite runs plugin work
    /// unbounded, so elapsed time alone never fails a call. Liveness is
    /// PROBED instead: each probe window a no-op export is called, and a
    /// parked event loop answers it instantly however long the hook has been
    /// awaiting (that just logs progress). A probe met with total silence
    /// for two windows means the isolate thread is wedged — blocked in
    /// native code, or spinning in synchronous JS — so declare the host
    /// gone; the next call revives a fresh one.
    async fn run_hook(
        &self,
        container: u32,
        hook: &str,
        args: HookArgs,
    ) -> Result<Option<String>, String> {
        // Generation read before the engine: a racing revive makes the pair stale
        // (probe verdict ignored), never a stale generation blaming a fresh engine.
        let generation = self.revive.lock().unwrap().generation;
        let engine = self
            .engine
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "plugin host exited".to_string())?;
        let call = engine.call_with(
            self.host_module.clone(),
            "ojRun",
            vec![
                oj_js::CallArg::Str(hook.into()),
                oj_js::CallArg::Strs(std::sync::Arc::clone(&args)),
                oj_js::CallArg::Json(serde_json::Value::from(container)),
            ],
            None,
        );
        tokio::pin!(call);
        let started = tokio::time::Instant::now();
        let mut probe = tokio::time::interval_at(started + self.probe_wait, self.probe_wait);
        probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                r = &mut call => return self.finish_call(hook, generation, r),
                _ = self.host_gone_wait() => return Err("plugin host exited".into()),
                _ = probe.tick() => {
                    let (verdict, fresh) = self.probe(&engine).await;
                    match verdict {
                        ProbeVerdict::Exited => return Err("plugin host exited".into()),
                        ProbeVerdict::Alive(answer) => {
                            // One line per probe, from the call that made it;
                            // the calls that took its answer say nothing.
                            if fresh {
                                let args: Vec<&str> = args.iter().map(|a| &**a).collect();
                                let elapsed = started.elapsed().as_secs();
                                eprintln!("{}", long_hooks_notice(hook, &args, elapsed, &answer));
                            }
                        }
                        ProbeVerdict::Silent => {
                            let msg = format!(
                                "plugin host unresponsive for {}s running {hook} (the engine stopped scheduling)",
                                (2 * self.probe_wait).as_secs()
                            );
                            // Where its JS is, when V8 reaches an interrupt
                            // check in time: the one lead on what wedged it.
                            if fresh {
                                if let Some(stack) = engine.dump_stack(std::time::Duration::from_secs(3)) {
                                    eprintln!("oj: the plugin host's JS stack:\n{stack}");
                                }
                            }
                            self.declare_gone(&msg, generation);
                            return Err(msg);
                        }
                    }
                }
            }
        }
    }

    /// One ping for every call waiting at the same time: the first to ask
    /// pings, and the others take its verdict while it is younger than half
    /// a probe window (`fresh` tells the two apart). Each waiting call used
    /// to ping for itself, and the host answered each with every hook in
    /// flight: a build resolving a large graph has thousands of calls
    /// waiting at once, so the host spent its time on pings about itself,
    /// and was declared wedged for it.
    ///
    /// The ping is deliberately UNGUARDED (no engine deadline): an armed
    /// watchdog terminates whatever executes on the isolate, which could be
    /// someone else's healthy work.
    async fn probe(&self, engine: &std::sync::Arc<oj_js::JsEngine>) -> (ProbeVerdict, bool) {
        let mut gate = self.probe_gate.lock().await;
        if let Some((at, verdict)) = &*gate {
            if at.elapsed() < self.probe_wait / 2 {
                return (verdict.clone(), false);
            }
        }
        let ping = engine.call(self.host_module.clone(), "ojPing", Vec::new(), None);
        let verdict = match tokio::time::timeout(2 * self.probe_wait, ping).await {
            Ok(Err(oj_js::EngineError::Closed)) => ProbeVerdict::Exited,
            Ok(answer) => ProbeVerdict::Alive(
                answer
                    .ok()
                    .as_ref()
                    .map(probe_answer_of)
                    .unwrap_or_default(),
            ),
            Err(_) => ProbeVerdict::Silent,
        };
        *gate = Some((tokio::time::Instant::now(), verdict.clone()));
        (verdict, true)
    }

    /// Maps one engine reply to the hook result, latching init or death as it proves.
    fn finish_call(
        &self,
        hook: &str,
        generation: u64,
        result: Result<serde_json::Value, oj_js::EngineError>,
    ) -> Result<Option<String>, String> {
        match result {
            Ok(value) => {
                // Any reply proves top-level init completed. Generation-guarded: a
                // reply from a replaced engine must not open the gate for the new one.
                if self.revive.lock().unwrap().generation == generation {
                    self.mark_initialized();
                }
                Ok(match value {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s),
                    other => Some(other.to_string()),
                })
            }
            // Defensive: hook calls carry no deadline, so this arm is only
            // reachable through an engine-internal termination.
            Err(oj_js::EngineError::Deadline) => Err(format!(
                "plugin host abandoned {hook} (execution terminated)"
            )),
            Err(oj_js::EngineError::Closed) => Err("plugin host exited".into()),
            // An in-process engine is never killed apart from its process; the
            // variant belongs to the one-shot engine job children.
            Err(oj_js::EngineError::Interrupted(why)) => {
                Err(format!("plugin host interrupted running {hook}: {why}"))
            }
            Err(oj_js::EngineError::MemoryLimit) => {
                // A near-limit heap is a property of the isolate, not this call:
                // declare it gone, the next call revives a fresh one.
                let msg = format!(
                    "plugin host exceeded its memory limit ({}MB; raise it with NODE_OPTIONS=--max-old-space-size) running {hook}",
                    self.boot.memory_limit_bytes / (1024 * 1024)
                );
                self.declare_gone(&msg, generation);
                Err(msg)
            }
            Err(oj_js::EngineError::Boot(e)) => Err(e),
            Err(oj_js::EngineError::Js(e)) => {
                // A throwing hook still proves the host is up and serving.
                self.mark_initialized();
                Err(e)
            }
        }
    }

    /// Treat the host as dead NOW: abandon the engine and flip `host_gone`; the next
    /// call may revive it. A report about a since-replaced generation is stale and must not kill the replacement.
    pub(crate) fn declare_gone(&self, why: &str, generation: u64) {
        let mut revive = self.revive.lock().unwrap();
        if !first_death_report(&mut revive, generation) {
            return;
        }
        // Snapshot addons ALREADY orphaned before this death, so the revive gate
        // can tell the dead generation's from someone else's (see `pending_before`).
        revive.pending_before = oj_js::addons_pending_unsafe_reregistration()
            .into_iter()
            .collect();
        let rss = process_rss_mb()
            .map(|m| format!(" (process rss {m}MB)"))
            .unwrap_or_default();
        eprintln!("oj: {why}; treating the plugin host as gone{rss}");
        oj_diag::emit(
            oj_diag::Event::new(
                oj_diag::Kind::HostGone,
                format!("{why}; treating the plugin host as gone{rss}"),
            )
            .source(oj_diag::Source::Host),
        );
        if let Some(engine) = self.engine.lock().unwrap().take() {
            self.retire_engine(engine, &mut revive);
        }
        drop(revive);
        let _ = self.host_gone.send_replace(true);
    }

    /// KEEPER sequence: register live addons BEFORE the abandon (the open job
    /// channel keeps their env alive until then); the spacing stamp defers the first revive past the keeper.
    fn retire_engine(&self, engine: std::sync::Arc<oj_js::JsEngine>, revive: &mut ReviveState) {
        let addons = oj_js::addons_with_live_registrations();
        if addons.is_empty() {
            engine.abandon();
            return;
        }
        revive.last = Some(std::time::Instant::now());
        let root = self.boot.root.clone();
        let registry = self.boot.registry.clone();
        let guard = AbandonOnDrop(Some(engine));
        tokio::spawn(async move {
            let _guard = guard;
            if let Err(e) = keep_addons_alive(&root, &addons, registry).await {
                eprintln!(
                    "oj: native-addon keeper unavailable ({e}); a plugin host respawn that would re-register an orphaned addon will be refused"
                );
            }
        });
    }

    /// Whether the host finished its top-level init (the serve-info push, or
    /// any RPC reply, whichever came first).
    pub fn is_initialized(&self) -> bool {
        *self.initialized.borrow()
    }

    /// Live updates of the initialized flag, for waiters keyed on the init
    /// transition itself (the watcher's SSR catch-up replay).
    pub fn initialized_updates(&self) -> tokio::sync::watch::Receiver<bool> {
        self.initialized.subscribe()
    }

    /// When an uninitialized boot turns loud, measured from spawn: the boot
    /// warning and the Start prewarm hold anchor to THIS instant instead of
    /// starting fresh periods. Reporting only — calls never gate on it.
    pub fn init_warn_at(&self) -> tokio::time::Instant {
        *self.spawned.lock().unwrap() + INIT_WARN
    }

    /// Live updates of the host-gone flag, for waiters selecting on wedge
    /// evidence without holding the `Arc<PluginHost>`.
    pub fn host_gone_updates(&self) -> tokio::sync::watch::Receiver<bool> {
        self.host_gone.subscribe()
    }

    /// Init-failure evidence updates: true while a pre-init call burned its full
    /// window, false again on progress. For health waiters, never a per-call gate.
    pub fn init_failure_updates(&self) -> tokio::sync::watch::Receiver<bool> {
        self.init_failed.subscribe()
    }

    /// Resync-executed counter updates: snapshot FIRST, then wait for it to move
    /// past the baseline (the /__oj_invalidate ack only means "enqueued").
    pub fn resync_done_updates(&self) -> tokio::sync::watch::Receiver<u64> {
        self.resync_done.subscribe()
    }

    /// Resolves when the host is gone: a task holding an `Arc<PluginHost>` keeps
    /// every sender alive, so `changed().is_err()` can never observe the death.
    pub(crate) async fn host_gone_wait(&self) {
        let mut rx = self.host_gone.subscribe();
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// Retire the engine now. Abandon, not drop: dropping joins the thread; the
    /// push dispatcher's channel-closed path then latches `host_gone`.
    pub(crate) fn shutdown(&self) {
        // Retired on purpose: never revived. The revive lock orders this against
        // an in-flight ignite, so a racing revive can never leave a live engine behind.
        self.shut_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _revive = self.revive.lock().unwrap();
        if let Some(engine) = self.engine.lock().unwrap().take() {
            engine.abandon();
        }
    }

    pub fn set_server_events_sender(
        &self,
        tx: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    ) {
        let mut early = self.early_server_events.lock().unwrap();
        for ev in early.drain(..) {
            let _ = tx.send(ev);
        }
        let _ = self.server_events.set(tx);
    }

    /// The dev server's defines for `moduleInfo` compiles (`oj build` leaves it unset).
    pub fn set_import_meta_env(&self, env: Arc<oj_compiler::ImportMetaEnv>) {
        let _ = self.boot.import_meta_env.set(env);
    }

    /// Answers the host's async reverse RPC `id`.
    pub fn rpc_reply(
        self: &std::sync::Arc<Self>,
        id: u64,
        result: Result<serde_json::Value, String>,
    ) {
        let reply = match result {
            Ok(result) => serde_json::json!({ "result": result }),
            Err(error) => serde_json::json!({ "error": error }),
        }
        .to_string();
        let host = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            let _ = host
                .call(MAIN_CONTAINER, "rpcReply", &[&id.to_string(), &reply])
                .await;
        });
    }

    pub fn set_ws_sender(&self, tx: tokio::sync::broadcast::Sender<String>) {
        let _ = self.ws_out.set(tx);
    }
}

fn bool_arg(b: bool) -> &'static str {
    if b {
        "true"
    } else {
        "false"
    }
}

/// One hook the host is running (what `ojPing` reports): its subject (a
/// transform's or load's id, a resolve's specifier), the plugin whose
/// handler it awaits at the moment, and how long it has run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningHook {
    pub hook: String,
    pub id: Option<String>,
    pub phase: Option<String>,
    pub plugin: Option<String>,
    pub ms: u64,
}

/// A ping's answer: how many hook calls the host has in flight, and the
/// oldest of them (up to eight; every one when there are no more).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeAnswer {
    pub total: usize,
    pub oldest: Vec<RunningHook>,
}

/// What a probe found: the engine gone, the host answering (with what it
/// runs), or an isolate that gave no answer in two probe windows.
#[derive(Debug, Clone)]
enum ProbeVerdict {
    Exited,
    Alive(ProbeAnswer),
    Silent,
}

/// The running hooks a ping answered with, oldest first (an older host
/// answers `true`: none; one older still answers the whole list).
pub(crate) fn running_hooks_of(answer: &serde_json::Value) -> Vec<RunningHook> {
    probe_answer_of(answer).oldest
}

pub(crate) fn probe_answer_of(answer: &serde_json::Value) -> ProbeAnswer {
    let text = answer.as_str().unwrap_or("");
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(text) else {
        return ProbeAnswer::default();
    };
    let (total, list) = match &parsed {
        serde_json::Value::Array(list) => (list.len(), list.as_slice()),
        serde_json::Value::Object(_) => (
            parsed["total"].as_u64().unwrap_or(0) as usize,
            parsed["oldest"].as_array().map_or(&[][..], Vec::as_slice),
        ),
        _ => return ProbeAnswer::default(),
    };
    let string =
        |v: &serde_json::Value, k: &str| v.get(k).and_then(|s| s.as_str()).map(str::to_string);
    let oldest = list
        .iter()
        .map(|v| RunningHook {
            hook: string(v, "hook").unwrap_or_default(),
            id: string(v, "id"),
            phase: string(v, "phase"),
            plugin: string(v, "plugin"),
            ms: v.get("ms").and_then(serde_json::Value::as_u64).unwrap_or(0),
        })
        .collect();
    ProbeAnswer { total, oldest }
}

/// The hooks whose identical concurrent calls share one run (see
/// `HostCore::in_flight`): the module hooks, whose answer is a function of
/// the module they are asked about. Lifecycle hooks and the server's own
/// calls each run every time.
fn shares_a_run(hook: &str) -> bool {
    matches!(hook, "transform" | "transformPhase" | "load" | "loadPhase")
}

/// What a shared run's map entry is found by: the container, the hook
/// and the module it is about (see [`hook_subject`]). Hashing it touches
/// the id and the phase, not the source a transform carries. The hook and
/// a known phase are the binary's own literals; only the id, a path, is
/// allocated.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct InFlightSubject {
    container: u32,
    hook: &'static str,
    id: Option<String>,
    phase: Option<std::borrow::Cow<'static, str>>,
}

impl InFlightSubject {
    fn of(container: u32, hook: &'static str, args: &[&str]) -> Self {
        let (id, phase) = hook_subject(hook, args);
        Self {
            container,
            hook,
            id: id.map(str::to_string),
            phase: phase.map(known_phase),
        }
    }
}

/// A stylesheet slot's name as the binary's literal, so a subject holds no
/// copy of it; an unknown phase (none today) is carried as it came.
fn known_phase(phase: &str) -> std::borrow::Cow<'static, str> {
    match phase {
        "pre" => std::borrow::Cow::Borrowed("pre"),
        "normal" => std::borrow::Cow::Borrowed("normal"),
        "post" => std::borrow::Cow::Borrowed("post"),
        other => std::borrow::Cow::Owned(other.to_string()),
    }
}

/// What identifies one shared run: the whole call, so two calls share a
/// run only when they are the same call (a hash alone could pair two
/// modules by collision and hand one the other's code), begun with the
/// same changes heard of.
#[derive(Debug)]
struct InFlightKey {
    /// Shared with the map entry the run sits under.
    subject: std::sync::Arc<InFlightSubject>,
    /// Shared with the engine call the run makes.
    args: HookArgs,
    /// `HostCore::changes` when the run began.
    changes: u64,
}

impl InFlightKey {
    /// Whether a call with these arguments, made with this many changes
    /// heard of, is this run's call (its subject already matched).
    fn is_call(&self, changes: u64, args: &[&str]) -> bool {
        self.changes == changes
            && self.args.len() == args.len()
            && self.args.iter().zip(args).all(|(a, b)| &**a == *b)
    }
}

/// A hook call's arguments as the engine reads them and a shared run's key
/// holds them: one copy of each, however many hands it passes through.
type HookArgs = std::sync::Arc<[std::sync::Arc<str>]>;

fn shared_args(args: &[&str]) -> HookArgs {
    args.iter().map(|a| std::sync::Arc::from(*a)).collect()
}

/// One run under a subject: its key and the future its callers share.
struct InFlightRun {
    key: std::sync::Arc<InFlightKey>,
    call: InFlightCall,
}

/// Forgets a shared run's key when the run ends, however it ends.
struct InFlightDone {
    core: std::sync::Arc<HostCore>,
    key: std::sync::Arc<InFlightKey>,
}

impl Drop for InFlightDone {
    fn drop(&mut self) {
        let mut in_flight = self
            .core
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let subject: &InFlightSubject = &self.key.subject;
        if let Some(runs) = in_flight.get_mut(subject) {
            runs.retain(|r| !std::sync::Arc::ptr_eq(&r.key, &self.key));
            if runs.is_empty() {
                in_flight.remove(subject);
            }
        }
    }
}

type InFlightCall = futures_util::future::Shared<
    futures_util::future::BoxFuture<'static, Result<Option<String>, String>>,
>;

/// The module a hook call is about, from its arguments (see `hookSubject`
/// in plugin-host.mjs): `(id, phase)`.
fn hook_subject<'a>(hook: &str, args: &[&'a str]) -> (Option<&'a str>, Option<&'a str>) {
    match hook {
        "transform" => (args.get(1).copied(), None),
        "transformPhase" => (args.get(1).copied(), args.get(3).copied()),
        "loadPhase" => (args.first().copied(), args.get(1).copied()),
        "load" | "resolveId" | "resolveIdPhase" | "scanResolveId" => (args.first().copied(), None),
        _ => (None, None),
    }
}

/// The line a call waiting out a long hook logs each probe window: the hook
/// and what it runs on, and the plugin it is awaiting if the host knows
/// (Vite's `DEBUG=vite:plugin-transform` names the plugin and the module of
/// each transform the same way).
pub(crate) fn long_hook_notice(
    hook: &str,
    args: &[&str],
    elapsed_secs: u64,
    running: &[RunningHook],
) -> String {
    let (id, phase) = hook_subject(hook, args);
    let mut line = format!("oj: {hook}");
    if let Some(phase) = phase {
        line.push_str(&format!(" ({phase})"));
    }
    if let Some(id) = id {
        line.push_str(&format!(" of {id}"));
    }
    line.push_str(&format!(" has been running for {elapsed_secs}s"));
    let plugin = running
        .iter()
        .find(|r| r.hook == hook && r.id.as_deref() == id && r.phase.as_deref() == phase)
        .and_then(|r| r.plugin.as_deref());
    if let Some(plugin) = plugin {
        line.push_str(&format!(", in plugin {plugin}'s {}", hook_name(hook)));
    }
    line.push_str(" (the plugin host is responsive)…");
    line
}

/// [`long_hook_notice`] for the call that probed, when other calls are
/// waiting too: the one line names how many, and the oldest of them.
pub(crate) fn long_hooks_notice(
    hook: &str,
    args: &[&str],
    elapsed_secs: u64,
    answer: &ProbeAnswer,
) -> String {
    if answer.total <= 1 {
        return long_hook_notice(hook, args, elapsed_secs, &answer.oldest);
    }
    let describe = |r: &RunningHook| {
        let mut s = hook_name(&r.hook).to_string();
        if let Some(id) = &r.id {
            s.push_str(&format!(" of {id}"));
        }
        if let Some(plugin) = &r.plugin {
            s.push_str(&format!(" in plugin {plugin}"));
        }
        s.push_str(&format!(" ({}s)", r.ms / 1000));
        s
    };
    let oldest: Vec<String> = answer.oldest.iter().take(3).map(describe).collect();
    format!(
        "oj: {} plugin hook calls are running, this {hook} for {elapsed_secs}s (the plugin host is responsive); the oldest: {}…",
        answer.total,
        oldest.join("; ")
    )
}

/// The plugin hook a host call runs: a phase call is still the plugins' `transform` or `load`.
fn hook_name(hook: &str) -> &str {
    match hook {
        "transformPhase" => "transform",
        "loadPhase" => "load",
        "resolveIdPhase" | "scanResolveId" => "resolveId",
        other => other,
    }
}

/// The `emittedChunks` of a transform or buildStart reply.
fn emitted_chunks(v: &serde_json::Value) -> Vec<ChunkEmit> {
    v.get("emittedChunks")
        .and_then(|c| c.as_array())
        .map(|a| a.iter().filter_map(ChunkEmit::from_value).collect())
        .unwrap_or_default()
}

/// What a plugin chain (transform or renderChunk) made of a module or chunk.
#[derive(Debug, Default)]
pub struct HostTransform {
    pub code: String,
    pub watch_files: Vec<String>,
    /// The maps the plugins returned, in chain order.
    pub maps: Vec<String>,
    /// The plugin that returned each of `maps`.
    pub map_plugins: Vec<String>,
    /// The first plugin that returned code without a map, which breaks the
    /// chain as in Rollup (`map: null` does not).
    pub map_broken: Option<String>,
    pub chunks: Vec<ChunkEmit>,
    /// The module type the chain left the code as, when a plugin said
    /// (vite:oxc's strip returns `"js"`): rolldown then runs no TypeScript
    /// transform of its own over the lowered code.
    pub module_type: Option<String>,
}

impl HostTransform {
    /// `code` with no plugin's transform.
    pub fn unchanged(code: &str) -> Self {
        Self {
            code: code.to_string(),
            ..Self::default()
        }
    }

    /// This chain followed by `next`, which ran on what it returned (and on
    /// whatever ran between them, which returned no map).
    pub fn then(&mut self, next: HostTransform) {
        self.code = next.code;
        self.watch_files.extend(next.watch_files);
        self.maps.extend(next.maps);
        self.map_plugins.extend(next.map_plugins);
        if self.map_broken.is_none() {
            self.map_broken = next.map_broken;
        }
        self.chunks.extend(next.chunks);
        if next.module_type.is_some() {
            self.module_type = next.module_type;
        }
    }

    /// A reply that is not the host's JSON is the code itself; none leaves
    /// `code` as it was.
    fn parse(raw: Option<String>, code: &str) -> Self {
        let Some(raw) = raw else {
            return Self {
                code: code.to_string(),
                ..Self::default()
            };
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Self {
                code: raw,
                ..Self::default()
            };
        };
        let str_array = |key: &str| {
            v.get(key)
                .and_then(|w| w.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        Self {
            code: v
                .get("code")
                .and_then(|c| c.as_str())
                .unwrap_or(code)
                .to_string(),
            watch_files: str_array("watchFiles"),
            maps: str_array("maps"),
            map_plugins: str_array("mapPlugins"),
            map_broken: v
                .get("mapBroken")
                .and_then(|n| n.as_str())
                .map(str::to_string),
            chunks: emitted_chunks(&v),
            module_type: v
                .get("moduleType")
                .and_then(|n| n.as_str())
                .map(str::to_string),
        }
    }
}

/// What a module's nearest `package.json` says about it, as Vite's resolver
/// answers a resolution: the file's real path (rolldown reads the module's
/// format, ESM or CommonJS, off its `type` field where the extension does
/// not say) and, when the package declares `sideEffects`, whether the
/// module is covered. Vite returns that as `moduleSideEffects`, and rolldown
/// takes a `true` as "analyze the module", not as a side effect in itself,
/// so a pure module a glob covers (a StyleX tokens file under
/// `**/*.stylex.ts`) still drops out of a chunk that imports it for
/// nothing; without the answer rolldown reads the field itself and keeps
/// the module, and the chunk its import.
struct PackageFacts {
    path: String,
    side_effects: Option<bool>,
}

/// Vite's `bareImportRE` (`/^(?![a-zA-Z]:)[\w@](?!.*:\/\/)/`): a specifier
/// that names a package, not a path, a URL or a virtual id.
pub(crate) fn is_bare_import(specifier: &str) -> bool {
    let mut chars = specifier.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first.is_ascii_alphabetic() && chars.next() == Some(':') {
        return false;
    }
    (first.is_ascii_alphanumeric() || first == '_' || first == '@') && !specifier.contains("://")
}

fn nearest_package_json(file: &Path) -> Option<PackageFacts> {
    let mut dir = file.parent()?;
    loop {
        let candidate = dir.join("package.json");
        if candidate.is_file() {
            let real = std::fs::canonicalize(&candidate).unwrap_or(candidate);
            let side_effects = std::fs::read_to_string(&real)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .and_then(|json| {
                    let relative = std::fs::canonicalize(file)
                        .ok()
                        .and_then(|f| f.strip_prefix(real.parent()?).ok().map(Path::to_path_buf))
                        .unwrap_or_else(|| file.to_path_buf());
                    package_side_effects(json.get("sideEffects")?, &relative.to_string_lossy())
                });
            return Some(PackageFacts {
                path: real.to_string_lossy().into_owned(),
                side_effects,
            });
        }
        dir = dir.parent()?;
    }
}

/// Whether `sideEffects` (a package.json field: a boolean, a glob or a list
/// of globs over the package's files) covers `relative`, the module's path
/// from the package's directory. Globs match as rolldown matches them: one
/// without a slash, or starting `./`, applies at any depth.
fn package_side_effects(field: &serde_json::Value, relative: &str) -> Option<bool> {
    let covers = |pattern: &str| {
        let trimmed = pattern.trim_start_matches("./");
        let glob = if trimmed.len() != pattern.len() || !trimmed.contains('/') {
            format!("**/{trimmed}")
        } else {
            trimmed.to_string()
        };
        globset::GlobBuilder::new(&glob)
            .literal_separator(true)
            .build()
            .map(|g| {
                g.compile_matcher()
                    .is_match(relative.trim_start_matches("./"))
            })
            .unwrap_or(false)
    };
    match field {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::String(pattern) => Some(covers(pattern)),
        serde_json::Value::Array(patterns) => {
            Some(patterns.iter().filter_map(|p| p.as_str()).any(covers))
        }
        _ => None,
    }
}

#[cfg(test)]
mod package_side_effects_tests {
    use super::package_side_effects;
    use serde_json::json;

    #[test]
    fn side_effects_globs_match_as_rolldowns_do() {
        // A bare pattern applies at any depth; `./`-relative and slashed
        // ones from the package root; a boolean answers for every file.
        let field = json!(["*.css", "./src/setup.js", "lib/**/*.fx.js"]);
        assert_eq!(package_side_effects(&field, "dist/a.css"), Some(true));
        assert_eq!(package_side_effects(&field, "src/setup.js"), Some(true));
        assert_eq!(
            package_side_effects(&field, "lib/deep/tokens.fx.js"),
            Some(true)
        );
        assert_eq!(package_side_effects(&field, "lib/tokens.js"), Some(false));
        assert_eq!(
            package_side_effects(&json!("**/*.stylex.ts"), "stylex/theme.stylex.ts"),
            Some(true)
        );
        assert_eq!(package_side_effects(&json!(false), "any.js"), Some(false));
        assert_eq!(package_side_effects(&json!(true), "any.js"), Some(true));
        assert_eq!(package_side_effects(&json!(null), "any.js"), None);
        // `*` stays within one path segment, as in rolldown's matcher.
        assert_eq!(
            package_side_effects(&json!(["src/*.js"]), "src/deep/a.js"),
            Some(false)
        );
    }
}

#[cfg(test)]
mod bare_import_tests {
    use super::is_bare_import;

    /// Vite's bareImportRE (`/^(?![a-zA-Z]:)[\w@](?!.*:\/\/)/`): a package
    /// name (scoped or not) is bare; a path, a Windows drive, a URL and a
    /// virtual id are not. A `data:` URL passes the regex as it does in
    /// Vite, where the resolver takes data URLs before asking it.
    #[test]
    fn a_bare_import_is_a_package_name() {
        for bare in [
            "react",
            "@scope/pkg/sub",
            "lodash/fp",
            "_private",
            "pkg?query",
            "data:text/javascript,1",
        ] {
            assert!(is_bare_import(bare), "{bare}");
        }
        for not in [
            "./a.js",
            "../a.js",
            "/abs/a.js",
            "C:\\x\\a.js",
            "\0virtual:x",
            "https://x/y.js",
            "éclair",
            "",
        ] {
            assert!(!is_bare_import(not), "{not}");
        }
    }
}
