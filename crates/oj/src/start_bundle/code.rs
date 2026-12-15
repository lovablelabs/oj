// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The source rewrites a Start bundle applies to the app's code, in the
//! order Vite's plugins apply them: `new URL(..., import.meta.url)` (client
//! bundles), `import.meta.glob`, and TanStack's `createServerFn` split (the
//! RPC stub in the browser, the provider export on the server).

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use oj_compiler::glob::GlobCall;

use super::facts::AliasEntry;
use oj_compiler::meta_glob::{self, MetaUrlTarget};
use rolldown_plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookTransformArgs, HookTransformOutput,
    HookTransformReturn, Plugin, PluginContextResolveOptions, SharedLoadPluginContext,
    SharedTransformPluginContext,
};

/// One `import.meta.glob` a bundle expanded, with the module that holds it
/// (glob-scopes.json): the dev server re-expands the importer when a file the
/// call matches is created or deleted, as Vite's import-glob plugin adds the
/// glob's importers to such an update (its `hotUpdate`).
#[derive(Debug, Clone)]
pub(crate) struct GlobScope {
    pub importer: PathBuf,
    pub call: GlobCall,
}

/// Which bundle the code goes to.
#[derive(Debug, Clone)]
pub(crate) enum CodeTarget {
    /// The browser client: URL and glob rewrites everywhere, the server-fn
    /// stub in app code.
    Client,
    /// The server bundle: globs and the server-fn provider in app code.
    Server,
    /// A worker bundle whose entry is `entry`: URL and glob rewrites
    /// everywhere, a worker starting itself getting `self.location.href`.
    Worker {
        entry: PathBuf,
        /// A classic (`iife`) worker: its `import.meta` is Vite's worker
        /// plugin's rewrite (meta_glob::rewrite_classic_worker_import_meta).
        classic: bool,
    },
}

pub(crate) struct StartCodePlugin {
    root: PathBuf,
    target: CodeTarget,
    /// Every glob a client bundle expanded, with its importer: the dev
    /// server's rebundle gate (a file created or deleted that one matches
    /// changes the bundle) and its server graphs (the importer re-expands).
    glob_scopes: Option<Arc<Mutex<Vec<GlobScope>>>>,
    /// The app's `resolve.alias`, which an aliased glob pattern resolves
    /// through (Vite's toAbsoluteGlob -> resolveId).
    alias: Vec<AliasEntry>,
    /// The plugin host's transform runs [`StartCodePlugin::compile`] in its
    /// slot (between the plugins' "pre" and "normal" transforms), so this
    /// plugin leaves it out.
    compiled_in_host: bool,
    /// A dev server's bundle (`command === "serve"`): the route splitter
    /// adds its refresh pieces and writes its warnings into the code.
    dev: bool,
    /// The route files the generated route tree (`StartConfig::route_tree`)
    /// imports: the ones the route splitter compiles.
    route_files: super::route_tree::RouteFiles,
    /// The splitter's configured groupings (`codeSplittingOptions.
    /// defaultBehavior`); None for its default.
    groupings: Option<oj_compiler::route_split::Groupings>,
    /// The plugin host runs Start's own route code splitter (the config
    /// sets `splitBehavior` or `compilerPlugins`, which only it runs):
    /// this plugin leaves the routes, their split modules and the shared
    /// ones whole, as the host's three splitter plugins compile them.
    routes_split_in_host: bool,
    warned: Mutex<HashSet<String>>,
    /// A build's emitter and this bundle's worker chain: a `new URL(file,
    /// import.meta.url)` site takes its file's built URL as a string, as
    /// Vite's plugins leave it, the worker bundled or the asset written as
    /// the site resolves. Without (dev), the site imports the URL.
    urls: Option<(Arc<super::assets::Emitter>, Vec<PathBuf>)>,
}

impl std::fmt::Debug for StartCodePlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StartCodePlugin")
    }
}

impl StartCodePlugin {
    pub fn new(root: &Path, target: CodeTarget) -> Self {
        Self {
            root: root.to_path_buf(),
            target,
            glob_scopes: None,
            alias: Vec::new(),
            compiled_in_host: false,
            dev: true,
            route_files: super::route_tree::RouteFiles::new(
                root.join("src").join("routeTree.gen.ts"),
            ),
            groupings: None,
            routes_split_in_host: false,
            warned: Mutex::new(HashSet::new()),
            urls: None,
        }
    }

    /// A build: a `new URL(file, import.meta.url)` site takes its file's
    /// built URL as a string (see `urls`).
    pub fn with_built_urls(
        mut self,
        emitter: Arc<super::assets::Emitter>,
        worker_chain: Vec<PathBuf>,
    ) -> Self {
        self.urls = Some((emitter, worker_chain));
        self
    }

    /// The route tree the app's Start generates, when not Start's default.
    pub fn with_route_tree(
        mut self,
        tree: PathBuf,
        add_extensions: oj_route_tree::AddExtensions,
    ) -> Self {
        self.route_files =
            super::route_tree::RouteFiles::new(tree).with_add_extensions(add_extensions);
        self
    }

    /// The groupings `tanstackStart({ router: { codeSplittingOptions: {
    /// defaultBehavior } } })` configures (`StartConfig::split_groupings`).
    pub fn with_groupings(
        mut self,
        groupings: Option<oj_compiler::route_split::Groupings>,
    ) -> Self {
        self.groupings = groupings;
        self
    }

    /// Start's own code splitter runs on the plugin host
    /// (`StartConfig::routes_split_in_host`): oj's stands aside.
    pub fn routes_split_in_host(mut self, yes: bool) -> Self {
        self.routes_split_in_host = yes;
        self
    }

    /// A build's bundle: no refresh pieces, no warnings in the code.
    pub fn for_build(mut self) -> Self {
        self.dev = false;
        self
    }

    pub fn with_alias(mut self, alias: Vec<AliasEntry>) -> Self {
        self.alias = alias;
        self
    }

    pub fn compiled_in_host(mut self, yes: bool) -> Self {
        self.compiled_in_host = yes;
        self
    }

    pub fn recording_globs(mut self, scopes: Arc<Mutex<Vec<GlobScope>>>) -> Self {
        self.glob_scopes = Some(scopes);
        self
    }

    fn warn_once(&self, message: String) {
        if self.warned.lock().unwrap().insert(message.clone()) {
            eprintln!("{message}");
        }
    }
}

/// The script extensions Start's compiler transforms (its TRANSFORM_ID_REGEX,
/// `/\.[cm]?[tj]sx?($|\?)/`): one list for the rewrites, the compile gate
/// and the server-fn manifest scan, so a `.mts` server function is split as
/// a `.ts` one is.
const SCRIPT_EXTS: [&str; 8] = ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"];

/// Whether `ext` (no dot) is one of [`SCRIPT_EXTS`].
pub(crate) fn is_script_ext(ext: &str) -> bool {
    SCRIPT_EXTS.contains(&ext)
}

/// App source the server-fn and glob rewrites own: not a dependency, not a
/// virtual module, a script.
fn is_app_code(id: &str) -> bool {
    !id.contains("/node_modules/") && is_script(id)
}

fn is_script(id: &str) -> bool {
    !id.starts_with('\0')
        && Path::new(id.split('?').next().unwrap_or(id))
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(is_script_ext)
}

/// `file` relative to `root`, as Start's compiler names a module
/// (`path.relative(root, file)`, `/`-separated): `src/fns.ts` under the
/// root, `../shared/fns.ts` for a file outside it. The name feeds a server
/// function's id (the sha256 of `<path>--<handler>`) and the `filename` of
/// its `createServerRpc` meta, so a module outside the root must get the
/// same `../` path, not its absolute one.
pub(crate) fn relative_to(root: &Path, file: &Path) -> String {
    use std::path::Component;
    // The common case, a file under the root with no `..` in its path:
    // the suffix as it is, no component lists.
    if let Ok(rest) = file.strip_prefix(root) {
        let plain = rest.components().all(|c| matches!(c, Component::Normal(_)));
        if plain {
            let rest = rest.to_string_lossy();
            return if std::path::MAIN_SEPARATOR == '/' {
                rest.into_owned()
            } else {
                rest.replace(std::path::MAIN_SEPARATOR, "/")
            };
        }
    }
    let normal = |p: &Path| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for c in p.components() {
            match c {
                Component::Normal(s) => out.push(s.to_string_lossy().into_owned()),
                Component::ParentDir => {
                    out.pop();
                }
                _ => {}
            }
        }
        out
    };
    let (root, file) = (normal(root), normal(file));
    let common = root
        .iter()
        .zip(file.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts: Vec<&str> = vec![".."; root.len() - common];
    parts.extend(file[common..].iter().map(String::as_str));
    parts.join("/")
}

impl Plugin for StartCodePlugin {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:start-code")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::Load | rolldown_plugin::HookUsage::Transform
    }

    /// Rollup's contract for a route's split modules (`route.tsx?tsr-split=
    /// component`, `?tsr-shared=1`): a resolved id no load claims is read
    /// from disk, the file behind its query. The plugin host's plugin does
    /// it where there is one; a bundle without one does it here.
    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        if self.compiled_in_host {
            return Ok(None);
        }
        let id = args.id;
        if oj_compiler::route_split::split_query_of(id).is_none()
            && !oj_compiler::route_split::is_shared_id(id)
        {
            return Ok(None);
        }
        let file = id.split(['?', '#']).next().unwrap_or(id);
        if !Path::new(file).is_absolute() || !is_script(file) {
            return Ok(None);
        }
        let Ok(code) = std::fs::read_to_string(file) else {
            return Ok(None);
        };
        Ok(Some(HookLoadOutput {
            code: code.into(),
            module_type: Some(super::host::file_module_type(file)),
            ..Default::default()
        }))
    }

    async fn transform(
        &self,
        ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        // A lazy boundary's proxy is oj's own one-line module: no transform
        // may read its id as the module it stands for.
        if rolldown_common::is_lazy_proxy(args.id) {
            return Ok(None);
        }
        let id = args.id;
        // A module under a query is a module of its file: an edit to the
        // route updates its split modules too (the host's plugin adds the
        // same dependency where there is one).
        if !self.compiled_in_host {
            if let Some((file, _)) = id.split_once('?') {
                if !id.starts_with('\0')
                    && Path::new(file).is_absolute()
                    && Path::new(file).is_file()
                {
                    ctx.add_watch_file(file);
                }
            }
        }
        // A JSON module becomes a JavaScript one here, with named exports and
        // a default, as Vite's json plugin makes it (plugins/json.ts; under
        // Vite 8 rolldown's `builtin:vite-json`, whose transform returns
        // `moduleType: "js"`). Rolldown would give a `ModuleType::Json`
        // module the same exports itself, but only in its link stage, on the
        // module table a full build consumes; a hot update renders a module
        // from the AST as scanned, where a JSON module is still a bare
        // expression statement with no exports. So a JSON file edited in
        // place, or imported for the first time by an edited component,
        // reached the page as a module exporting nothing, and the patched
        // importer read `undefined.url`.
        if *args.module_type == rolldown_common::ModuleType::Json {
            return crate::build::vite_json_module(id, args.code);
        }
        if !is_script(id) {
            return Ok(None);
        }
        let app = is_app_code(id);
        let file = PathBuf::from(id.split('?').next().unwrap_or(id));
        let original = args.code.as_str();
        let mut code: Cow<str> = Cow::Borrowed(original);

        let rewrites_urls = !matches!(self.target, CodeTarget::Server);
        let mut urls_changed = false;
        if rewrites_urls && code.contains("import.meta.url") {
            let sites =
                meta_glob::scan_import_meta_urls(&code, id).map_err(|e| anyhow::anyhow!("{e}"))?;
            let mut targets = Vec::with_capacity(sites.len());
            for site in &sites {
                let target = match site.kind.file() {
                    None => MetaUrlTarget::Unresolved,
                    Some(spec) => match self.resolve_url_file(&ctx, spec, id).await? {
                        Some(abs) => match &self.target {
                            CodeTarget::Worker { entry, .. } if *entry == abs => {
                                MetaUrlTarget::SelfWorker
                            }
                            _ => match &self.urls {
                                // A build: the worker bundled, the asset
                                // written, and the site given the URL as a
                                // string, as Vite's plugins leave it. A
                                // stylesheet keeps its import (compiled
                                // through the plugins as a `?url` sheet).
                                Some((emitter, chain))
                                    if !super::assets::is_style_path(&abs.to_string_lossy()) =>
                                {
                                    let url = match &site.kind {
                                        meta_glob::MetaUrlKind::Worker { .. } => {
                                            // Vite's worker-import-meta-url plugin
                                            // lists the worker's file among the
                                            // importing chunk's assets.
                                            let url = emitter.worker(&abs, chain).await;
                                            if let Ok(url) = &url {
                                                emitter.note_module_asset(id, url);
                                            }
                                            Some(url)
                                        }
                                        meta_glob::MetaUrlKind::Asset { postfix, .. } => {
                                            let query = if postfix.starts_with('#') {
                                                ""
                                            } else {
                                                postfix.as_str()
                                            };
                                            let asset_id = format!("{}{query}", abs.display());
                                            let url = emitter.asset_url(&abs, &asset_id).await;
                                            // Vite's asset-import-meta-url plugin lists
                                            // the file among the importing chunk's assets.
                                            if let Ok(url) = &url {
                                                emitter.note_module_asset(id, url);
                                            }
                                            // Vite's fileToBuiltUrl keeps the URL's
                                            // whole postfix (`?x=1`, `#frag`) on an
                                            // emitted file's URL and none on a
                                            // data URL. The final string, spliced
                                            // as it is.
                                            Some(url.map(|url| {
                                                if url.starts_with("data:") {
                                                    url
                                                } else {
                                                    format!("{url}{postfix}")
                                                }
                                            }))
                                        }
                                        meta_glob::MetaUrlKind::Template { .. } => None,
                                    };
                                    match url {
                                        Some(url) => MetaUrlTarget::Literal(
                                            url.map_err(|e| anyhow::anyhow!("{id}: {e}"))?,
                                        ),
                                        None => MetaUrlTarget::File(abs),
                                    }
                                }
                                _ => MetaUrlTarget::File(abs),
                            },
                        },
                        // An asset file that is not there (a `/` URL names
                        // a public file, missing too; a scheme names no
                        // file): Vite's asset-import-meta-url plugin warns
                        // and rewrites the call to `new URL("<url>", '' +
                        // import.meta.url)` with the URL as written,
                        // postfix and all (an AST that survives
                        // minification, where the call as written does
                        // not). A missing worker is left as written, as
                        // before.
                        None => match &site.kind {
                            meta_glob::MetaUrlKind::Asset { file, postfix }
                                if !meta_glob::has_scheme(spec) =>
                            {
                                self.warn_once(format!(
                                    "\n{} doesn't exist at build time, it will remain unchanged to be resolved at runtime. If this is intended, you can use the /* @vite-ignore */ comment to suppress this warning.",
                                    &code[site.start..site.end]
                                ));
                                MetaUrlTarget::Expr(super::json(&format!("{file}{postfix}")))
                            }
                            _ => MetaUrlTarget::Unresolved,
                        },
                    },
                };
                targets.push(target);
            }
            let out = meta_glob::apply_import_meta_urls(&code, &sites, &targets);
            if out != code {
                urls_changed = true;
                code = Cow::Owned(out);
            }
        }
        // A classic worker's `import.meta`, as Vite's worker plugin rewrites
        // it after the URL plugins ran (its "post" transform).
        if matches!(self.target, CodeTarget::Worker { classic: true, .. }) {
            if let Some(out) = meta_glob::rewrite_classic_worker_import_meta(&code) {
                urls_changed = true;
                code = Cow::Owned(out);
            }
        }

        // Vite's dynamic-import-vars runs ahead of import-glob: a variable
        // `import(\`./x/${name}.ts\`)` becomes a call of rolldown's helper
        // over the `import.meta.glob` of the files it can name, which the
        // block below expands (the plugin's exclude is node_modules). A
        // build's rewrite alone (the emitter marks one): the dev server has
        // no helper module to serve and expands its globs first.
        if app && self.urls.is_some() && oj_compiler::glob::has_dynamic_import(&code) {
            let out = oj_compiler::glob::expand_dynamic_import_vars_vite_source_aliased(
                &code,
                &file,
                &|id: &str| self.alias.iter().find_map(|e| e.apply(id)),
            );
            if out != code {
                code = Cow::Owned(out);
            }
        }
        // App code always expands its globs; a dependency only the ones a URL
        // rewrite produced (Vite runs the glob plugin on every module, and a
        // dependency's own globs come prebuilt).
        if (app || urls_changed || matches!(self.target, CodeTarget::Worker { .. }))
            && code.contains("import.meta.glob")
        {
            let mut scopes = Vec::new();
            let alias = |id: &str| self.alias.iter().find_map(|e| e.apply(id));
            // A build runs rolldown's native glob plugin; the dev server
            // Vite's JS one, which still reads the deprecated `as`.
            let plugin = if self.urls.is_some() {
                meta_glob::GlobPlugin::Native
            } else {
                meta_glob::GlobPlugin::Dev
            };
            let out =
                meta_glob::transform_glob_as(&code, &file, &self.root, &alias, &mut scopes, plugin)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            // What a glob expands to is read off the disk, not off this
            // module's code: a file created or deleted under a pattern's scan
            // base (every file it can match lives under one) changes the
            // expansion. The directory is this module's watch dependency, as
            // a Rollup plugin's `this.addWatchFile(dir)`: the engine watches
            // it with everything below and re-transforms this module for a
            // change there, which Vite's import-glob plugin does from its
            // `hotUpdate` hook over the watcher of the whole root.
            for base in scopes
                .iter()
                .map(GlobCall::matcher)
                .flat_map(|m| m.bases().map(str::to_string).collect::<Vec<_>>())
            {
                ctx.add_watch_file(&base);
            }
            if let Some(record) = &self.glob_scopes {
                record
                    .lock()
                    .unwrap()
                    .extend(scopes.into_iter().map(|call| GlobScope {
                        importer: file.clone(),
                        call,
                    }));
            }
            if out != code {
                code = Cow::Owned(out);
            }
        }

        if !self.compiled_in_host {
            if let Some(out) = self.compile(&ctx, &code, id).await? {
                code = Cow::Owned(out);
            }
        }

        Ok(match code {
            Cow::Borrowed(_) => None,
            Cow::Owned(out) => {
                // The rewrites keep every line: a line map, as Vite's own
                // (and Start's compiler) return one.
                let map = oj_compiler::line_map(id, original, &out);
                Some(HookTransformOutput {
                    code: Some(out),
                    map: rolldown_plugin::HookTransformOutputMap::Sourcemap(Box::new(map)),
                    ..Default::default()
                })
            }
        })
    }
}

impl StartCodePlugin {
    /// Whether [`StartCodePlugin::compile`] can change `code` at all: its
    /// passes all start from a factory, `createServerFn`, (on the client) a
    /// route factory call or (on the server) `ClientOnly` named in the
    /// source (Start's compiler filters the server's modules on that name
    /// too), so a module naming none takes the plugins' whole chain in one
    /// call.
    pub(crate) fn may_compile(&self, id: &str, code: &str) -> bool {
        is_script(id)
            && (oj_compiler::env_fns::has_factory_name(code)
                || oj_compiler::server_fns::may_declare(code)
                || (matches!(self.target, CodeTarget::Client | CodeTarget::Server)
                    && (oj_compiler::route_options::names_a_route_factory(code)
                        || oj_compiler::route_split::split_query_of(id).is_some()
                        || oj_compiler::route_split::is_shared_id(id)))
                || (matches!(self.target, CodeTarget::Server) && code.contains("ClientOnly")))
    }

    /// TanStack's start-compiler (`tanstack-start-core::server-fn:<env>`, an
    /// `enforce: "pre"` plugin): the environment functions compiled per
    /// environment in every module, its own packages included, so the other
    /// side's code is not bundled (a worker runs in the browser), then the
    /// `createServerFn` split in app code. The rewritten code, or None.
    pub(crate) async fn compile(
        &self,
        ctx: &SharedTransformPluginContext,
        code: &str,
        id: &str,
    ) -> anyhow::Result<Option<String>> {
        if !is_script(id) {
            return Ok(None);
        }
        let file = PathBuf::from(id.split('?').next().unwrap_or(id));
        let mut code: Cow<str> = Cow::Borrowed(code);
        let env = match self.target {
            CodeTarget::Server => oj_compiler::env_fns::Env::Server,
            CodeTarget::Client | CodeTarget::Worker { .. } => oj_compiler::env_fns::Env::Client,
        };
        let path = file.to_string_lossy();
        // Start's `<ClientOnly>` pruning, a server-only lookup kind of its
        // compiler: the element's children leave the server bundle, and
        // what only they used with them.
        if matches!(self.target, CodeTarget::Server) {
            if let Some(out) = oj_compiler::client_only_jsx::prune_client_only_jsx(&code, &path) {
                code = Cow::Owned(out);
            }
        }
        let reexported = self.reexported_factories(ctx, &code, &path, id).await?;
        let instances = self.start_instances(ctx, &code, &path, id).await?;
        let app = is_app_code(id);
        let rel = relative_to(&self.root, &file);
        let modules = oj_compiler::server_fns::FsModules::new(&self.root);
        let provider =
            matches!(self.target, CodeTarget::Server) && id.contains("tss-serverfn-split");
        let env_rewritten = if provider && app && oj_compiler::server_fns::may_declare(&code) {
            rewrite_provider_env_fns(&code, &path, &rel, &modules, &reexported, &instances)
        } else {
            oj_compiler::env_fns::rewrite_env_fns_with(&code, &path, env, &reexported, &instances)
        }
        .map_err(|e| anyhow::anyhow!("{id}: {e}"))?;
        if let Some(out) = env_rewritten {
            code = Cow::Owned(out);
        }

        if app && oj_compiler::server_fns::may_declare(&code) {
            let rewritten = match self.target {
                CodeTarget::Client => {
                    oj_compiler::server_fns::rewrite_client(&code, &rel, &modules)
                        .map_err(|e| anyhow::anyhow!("{e}"))?
                }
                // Start's build splits a server module: the provider
                // (`?tss-serverfn-split`, what the resolver imports) keeps
                // the handlers, the module itself calls them through
                // `createSsrRpc`.
                CodeTarget::Server if provider => {
                    oj_compiler::server_fns::rewrite_server_provider(&code, &rel, &modules)
                        .map_err(|e| anyhow::anyhow!("{e}"))?
                }
                CodeTarget::Server => {
                    oj_compiler::server_fns::rewrite_ssr_caller(&code, &rel, &modules)
                        .map_err(|e| anyhow::anyhow!("{e}"))?
                }
                CodeTarget::Worker { .. } => None,
            };
            if let Some(out) = rewritten {
                code = Cow::Owned(out);
            }
        }

        // Start's router plugin then runs its code splitter, one per
        // environment, after the compiler: a route file the generator lists
        // imports its component (and the other options of its groupings)
        // lazily from the split module cut out of the same file
        // (`route.tsx?tsr-split=component`), what both use from the shared
        // one (`?tsr-shared=1`). The client's deletes the route's `ssr`,
        // `server` and `headers` options once it has counted what they
        // share with the component, so a route's server handlers, and what
        // only they used, never reach the browser; in dev it adds the
        // route's refresh pieces. Where the host runs Start's own splitter
        // (`routes_split_in_host`), its plugins do all of this after the
        // compile, with the route whole.
        if app
            && !self.routes_split_in_host
            && matches!(self.target, CodeTarget::Client | CodeTarget::Server)
        {
            let side = match self.target {
                CodeTarget::Server => oj_compiler::route_split::Side::Server,
                _ => oj_compiler::route_split::Side::Client,
            };
            let module = oj_compiler::route_split::Module {
                side,
                dev: self.dev,
                // The tree is read only for a module that can be a route
                // (one naming a route factory): the split needs both.
                is_route: !id.contains('?')
                    && oj_compiler::route_options::names_a_route_factory(&code)
                    && self.route_files.contains(&file),
                groupings: self.groupings.as_ref(),
            };
            if let Some(out) = oj_compiler::route_split::split_module(&code, id, module)
                .map_err(|e| anyhow::anyhow!("{id}: {e}"))?
            {
                code = Cow::Owned(out);
            }
        }
        Ok(match code {
            Cow::Borrowed(_) => None,
            Cow::Owned(out) => Some(out),
        })
    }

    /// Vite's resolution of a URL's file: a relative one through the bundler
    /// from the importer; a `/` one from the project root (else a public file,
    /// left as written); any other with preferRelative, the importer's
    /// directory before a package.
    async fn resolve_url_file(
        &self,
        ctx: &SharedTransformPluginContext,
        file: &str,
        importer: &str,
    ) -> anyhow::Result<Option<PathBuf>> {
        if meta_glob::has_scheme(file) {
            return Ok(None);
        }
        if let Some(rest) = file.strip_prefix('/') {
            let abs = self.root.join(rest);
            return Ok(abs.is_file().then_some(abs));
        }
        let resolve = |spec: String| self.resolve_file(ctx, spec, importer);
        if file.starts_with('.') {
            return resolve(file.to_string()).await;
        }
        if let Some(found) = resolve(format!("./{file}")).await? {
            return Ok(Some(found));
        }
        resolve(file.to_string()).await
    }

    /// The file `spec` resolves to from `importer`, when it is one on disk.
    async fn resolve_file(
        &self,
        ctx: &SharedTransformPluginContext,
        spec: String,
        importer: &str,
    ) -> anyhow::Result<Option<PathBuf>> {
        let r = ctx
            .inner
            .resolve(
                &spec,
                Some(importer),
                Some(PluginContextResolveOptions {
                    skip_self: true,
                    ..Default::default()
                }),
            )
            .await?;
        Ok(r.ok().and_then(|r| {
            let id = r.id.as_str();
            (!id.starts_with('\0')
                && matches!(r.external, rolldown_common::ResolvedExternal::Bool(false)))
            .then(|| PathBuf::from(id.split(['?', '#']).next().unwrap_or(id)))
        }))
    }

    /// The imports of a factory name from outside `@tanstack/*` whose module
    /// re-exports TanStack's, followed module to module as TanStack resolves
    /// them.
    async fn reexported_factories(
        &self,
        ctx: &SharedTransformPluginContext,
        code: &str,
        file: &str,
        importer: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        use oj_compiler::env_fns::foreign_factory_imports;
        self.imports_declaring(
            ctx,
            foreign_factory_imports(code, file),
            importer,
            reexports_a_factory,
        )
        .await
    }

    /// The imports the module calls `createMiddleware` on whose module
    /// declares the app's Start instance (`createStart(..)`), followed the
    /// same way: TanStack's compiler resolves `startInstance.createMiddleware()`
    /// through the binding to `createStart`.
    async fn start_instances(
        &self,
        ctx: &SharedTransformPluginContext,
        code: &str,
        file: &str,
        importer: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        use oj_compiler::env_fns::{
            declares_start_instance, foreign_factory_imports, instance_imports, reexport_of,
            ReExport,
        };
        self.imports_declaring(
            ctx,
            instance_imports(code, file),
            importer,
            |text, path, export| {
                if declares_start_instance(text, path, export, &[]) {
                    return Declares::Yes;
                }
                // `createStart` from a module of the app: an instance when
                // that module re-exports TanStack's.
                let mut foreign = foreign_factory_imports(text, path);
                foreign.retain(|(_, name)| name == "createStart");
                if !foreign.is_empty() && declares_start_instance(text, path, export, &foreign) {
                    return Declares::IfFactories(foreign);
                }
                match reexport_of(text, path, export) {
                    Some(ReExport::TanStack) | None => Declares::No,
                    Some(via) => Declares::Via(via),
                }
            },
        )
        .await
    }

    /// The `(source, name)` imports among `imports` whose module `declares`
    /// the name, directly or through the modules it re-exports it from.
    async fn imports_declaring(
        &self,
        ctx: &SharedTransformPluginContext,
        imports: Vec<(String, String)>,
        importer: &str,
        declares: impl Fn(&str, &str, &str) -> Declares,
    ) -> anyhow::Result<Vec<(String, String)>> {
        use oj_compiler::env_fns::ReExport;
        let mut out = Vec::new();
        for (source, name) in imports {
            let mut queue = vec![(source.clone(), name.clone(), importer.to_string())];
            let mut seen = HashSet::new();
            while let Some((spec, export, from)) = queue.pop() {
                if seen.len() >= 32 || !seen.insert((spec.clone(), export.clone(), from.clone())) {
                    continue;
                }
                let Some(path) = self.resolve_file(ctx, spec, &from).await? else {
                    continue;
                };
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let path = path.to_string_lossy().into_owned();
                match declares(&text, &path, &export) {
                    Declares::Yes => {
                        out.push((source, name));
                        break;
                    }
                    Declares::IfFactories(factories) => {
                        let found = Box::pin(self.imports_declaring(
                            ctx,
                            factories,
                            &path,
                            reexports_a_factory,
                        ))
                        .await?;
                        if !found.is_empty() {
                            out.push((source, name));
                            break;
                        }
                    }
                    Declares::Via(ReExport::From { source, name }) => {
                        queue.push((source, name, path))
                    }
                    Declares::Via(ReExport::Stars(sources)) => queue.extend(
                        sources
                            .into_iter()
                            .map(|s| (s, export.clone(), path.clone())),
                    ),
                    Declares::Via(ReExport::TanStack) | Declares::No => {}
                }
            }
        }
        Ok(out)
    }
}

/// The provider module's (`?tss-serverfn-split`) environment functions,
/// compiled as Start's compiler compiles them there: its ServerFn handler
/// runs first and clones each handler into the kept argument list
/// (`.handler(fn_createServerFn_handler, <clone>)`), then the env-fn
/// handlers replace paths in the detached originals, so a factory call
/// inside a handler (`createServerOnlyFn(f)`, `createIsomorphicFn()
/// .server(s).client(c)`) stays as written in the provider, its imports
/// with it (the runtime's factories are identities on the server), while a
/// call at module level compiles. oj's env-fns pass walks the whole module,
/// so each handler argument naming a factory is masked for it by an
/// expression that references what the argument references (the pass's
/// dead-binding drop then sees those bindings used, as the clone keeps them
/// used under Start) and restored after.
fn rewrite_provider_env_fns(
    code: &str,
    path: &str,
    rel: &str,
    modules: &dyn oj_compiler::server_fns::Modules,
    reexported: &[(String, String)],
    instances: &[(String, String)],
) -> Result<Option<String>, String> {
    use oj_compiler::env_fns::{has_factory_name, rewrite_env_fns_with, Env};
    let plain = |code: &str| rewrite_env_fns_with(code, path, Env::Server, reexported, instances);
    if !has_factory_name(code) {
        return Ok(None);
    }
    let fns = oj_compiler::server_fns::find_server_fns_for(code, rel, modules, Env::Server);
    let args_at: Vec<usize> = fns.iter().map(|f| f.args_at).collect();
    let handlers: Vec<HandlerArg> = handler_args(code, path, &args_at)
        .into_iter()
        .filter(|h| has_factory_name(&code[h.start..h.end]))
        .collect();
    if handlers.is_empty() {
        return plain(code);
    }
    let mut masked = String::with_capacity(code.len());
    let mut placeholders: Vec<(String, &str)> = Vec::new();
    let mut last = 0;
    for (i, h) in handlers.iter().enumerate() {
        let text = &code[h.start..h.end];
        let mut placeholder = format!("(0/*oj-handler-{i}*/");
        for name in &h.references {
            placeholder.push(',');
            placeholder.push_str(name);
        }
        placeholder.push_str(&"\n".repeat(text.matches('\n').count()));
        placeholder.push(')');
        masked.push_str(&code[last..h.start]);
        masked.push_str(&placeholder);
        placeholders.push((placeholder, text));
        last = h.end;
    }
    masked.push_str(&code[last..]);
    let Some(mut out) = plain(&masked)? else {
        return Ok(None);
    };
    for (placeholder, text) in placeholders {
        out = out.replacen(&placeholder, text, 1);
    }
    Ok(Some(out))
}

/// A server function's handler argument (`.handler(<arg>)`): its span and
/// the identifiers it references (its own bindings among them, which cost
/// nothing: a name the module declares stays referenced, as under Start).
struct HandlerArg {
    start: usize,
    end: usize,
    references: Vec<String>,
}

/// The first arguments of the `.handler(` calls whose argument list opens at
/// one of `args_at` (`ServerFn::args_at`, just past the `(`).
fn handler_args(code: &str, path: &str, args_at: &[usize]) -> Vec<HandlerArg> {
    use oxc_ast::ast::{CallExpression, Expression, IdentifierReference};
    use oxc_ast_visit::{walk, Visit};
    use oxc_span::GetSpan;

    struct Handlers<'c> {
        code: &'c str,
        args_at: &'c [usize],
        out: Vec<HandlerArg>,
    }
    struct Names(Vec<String>);
    impl<'a> Visit<'a> for Names {
        fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
            let name = it.name.to_string();
            if !self.0.contains(&name) {
                self.0.push(name);
            }
        }
    }
    impl<'a> Visit<'a> for Handlers<'_> {
        fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
            if let Expression::StaticMemberExpression(m) = it.callee.without_parentheses() {
                if m.property.name == "handler" {
                    let callee_end = it.callee.span().end as usize;
                    let paren = self.code[callee_end..]
                        .find('(')
                        .map(|at| callee_end + at + 1);
                    if let (Some(at), Some(arg)) = (paren, it.arguments.first()) {
                        if self.args_at.contains(&at) {
                            let span = arg.span();
                            let mut names = Names(Vec::new());
                            if let Some(expr) = arg.as_expression() {
                                names.visit_expression(expr);
                            }
                            self.out.push(HandlerArg {
                                start: span.start as usize,
                                end: span.end as usize,
                                references: names.0,
                            });
                        }
                    }
                }
            }
            walk::walk_call_expression(self, it);
        }
    }

    let allocator = oxc_allocator::Allocator::default();
    let source_type =
        oxc_span::SourceType::from_path(path).unwrap_or_else(|_| oxc_span::SourceType::tsx());
    let parsed = oxc_parser::Parser::new(&allocator, code, source_type).parse();
    if parsed.fatal_error {
        return Vec::new();
    }
    let mut visitor = Handlers {
        code,
        args_at,
        out: Vec::new(),
    };
    visitor.visit_program(&parsed.program);
    visitor.out.sort_by_key(|h| h.start);
    visitor.out
}

/// Whether a module declares what an import asks of it, or where it
/// re-exports it from.
enum Declares {
    Yes,
    No,
    Via(oj_compiler::env_fns::ReExport),
    /// It does if one of these `(source, name)` imports of its own is
    /// TanStack's factory.
    IfFactories(Vec<(String, String)>),
}

/// Whether a module's export `name` is TanStack's factory, re-exported.
fn reexports_a_factory(text: &str, path: &str, name: &str) -> Declares {
    use oj_compiler::env_fns::{reexport_of, ReExport};
    match reexport_of(text, path, name) {
        Some(ReExport::TanStack) => Declares::Yes,
        Some(via) => Declares::Via(via),
        None => Declares::No,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_code_is_the_apps_scripts() {
        assert!(is_app_code("/app/src/a.tsx"));
        assert!(is_app_code("/app/src/a.ts?tsr-split=x"));
        assert!(!is_app_code("/app/node_modules/x/a.js"));
        assert!(!is_app_code("\0virtual"));
        assert!(!is_app_code("/app/src/a.css"));
        assert!(is_script("/app/node_modules/x/a.cjs"));
    }
}

#[cfg(test)]
mod provider_tests {
    use super::*;

    #[test]
    fn a_relative_path_is_starts_path_relative() {
        let root = Path::new("/w/app");
        assert_eq!(
            relative_to(root, Path::new("/w/app/src/fns.ts")),
            "src/fns.ts"
        );
        assert_eq!(
            relative_to(root, Path::new("/w/shared/fns.ts")),
            "../shared/fns.ts"
        );
        assert_eq!(relative_to(root, Path::new("/x/y/a.ts")), "../../x/y/a.ts");
        assert_eq!(
            relative_to(root, Path::new("/w/app/src/../lib/a.mts")),
            "lib/a.mts"
        );
    }

    #[test]
    fn one_extension_list_for_the_rewrites_and_the_scan() {
        for ext in ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"] {
            assert!(is_script_ext(ext), "{ext}");
            assert!(is_app_code(&format!("/app/src/a.{ext}")), "{ext}");
        }
        assert!(!is_script_ext("css"));
        assert!(!is_app_code("/app/src/a.json"));
    }

    /// The provider keeps a factory call inside a handler (Start clones the
    /// handler before its env-fn handlers run on the detached original),
    /// imports and all, while a module-level call compiles for the server.
    #[test]
    fn provider_env_fns_stay_inside_handlers_and_compile_outside() {
        let dir = std::env::temp_dir().join(format!("oj-provider-env-fns-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/helper.ts"),
            "export const helper = (n: number) => n;\n",
        )
        .unwrap();
        let code = r#"import { createServerFn, createServerOnlyFn, createIsomorphicFn } from '@tanstack/react-start';
import { helper } from './helper';
const only = createServerOnlyFn(() => helper(1));
export const fn = createServerFn().handler(() => only());
export const fn2 = createServerFn().handler(() => {
  const inner = createServerOnlyFn(() => helper(2));
  const iso = createIsomorphicFn().server(() => 's').client(() => 'c');
  return inner() + iso();
});
"#;
        let modules = oj_compiler::server_fns::FsModules::new(&dir);
        let out = rewrite_provider_env_fns(code, "/w/src/fns.ts", "src/fns.ts", &modules, &[], &[])
            .unwrap()
            .expect("the module-level call compiles");
        assert!(
            out.contains("const only = () => helper(1);"),
            "the module-level call compiles:\n{out}"
        );
        assert!(
            out.contains("const inner = createServerOnlyFn(() => helper(2));")
                && out.contains("createIsomorphicFn().server(() => 's').client(() => 'c')"),
            "the handler's calls stay as written:\n{out}"
        );
        assert!(
            out.contains("createServerOnlyFn, createIsomorphicFn }"),
            "the factories' imports stay:\n{out}"
        );
        assert_eq!(out.lines().count(), code.lines().count(), "lines kept");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
