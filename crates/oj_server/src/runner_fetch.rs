// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The module fetch of a server environment the plugin host creates from the
//! app's Vite (a worker runtime's `ssr`, whose module runner asks the host
//! for each module over `fetchModule`), answered by the dev server's own
//! pipeline for a module no plugin of the environment's own claims: the file
//! read, compiled and rewritten for the runner here, its relative imports
//! resolved here and written as the urls the runner fetches next, where
//! Vite's `transformRequest` ran the environment's whole plugin chain over it
//! (vite:oxc, vite:json, vite:define, vite:import-analysis and the rest)
//! on the host's one thread. plugin-host.mjs `installNativeRunnerFetch` is
//! the other half: it keeps the gate's plan, the module graph and the
//! imports Vite's own resolver must answer (a bare specifier, whose answer
//! may be the optimizer's pre-bundle and may need its CommonJS interop).
//!
//! Two answers per module over the host's synchronous ctx RPC:
//! `runnerFetch(env, url)` reads, gates and compiles, resolves the relative
//! imports and names the rest; `runnerFetchCode(token, resolutions)` takes
//! the host's answers for those, writes the interop and the runner form and
//! returns the code and its map. Null from either sends the host to Vite's
//! `fetchModule`, so the fast path never answers what it is unsure of: a
//! module a plugin's filter names, a file outside the allow list, a
//! specifier the resolver cannot place, a compile error (Vite's pipeline
//! then reports it as it does).
//!
//! The RPC is the synchronous one because the worker boots while the host's
//! own module still evaluates (the Cloudflare plugin reads the worker's
//! export types from its `configureServer`, which imports the entry's whole
//! graph), when no export of the host can be called and no asynchronous
//! answer would reach it. So the [`Service`] stands before the host spawns,
//! on the boot's config, and takes the dev server's own values once the
//! server stands ([`Service::set_base`]).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use oj_compiler::interop::{InteropKind, InteropTarget, LaterTransforms};
use oj_compiler::ssr::Specifiers;
use oj_resolver::OjResolver;
use serde_json::{json, Value};

use crate::import_protection::{hosted, ImportProtection};
use crate::plugin_routes::ImporterFormats;
use crate::plugins::{BuildHookPlan, EnvResolverSlot, HookFilterPlan, ImportCheck, RouteSplitter};
use crate::ssr::Builtin;

/// The dev server's compile inputs the fetch shares with its own pipeline:
/// the boot's config's until the server stands, then the server's.
#[derive(Clone)]
pub(crate) struct Base {
    pub(crate) jsx: oj_compiler::JsxConfig,
    pub(crate) env: Arc<oj_compiler::ImportMetaEnv>,
    pub(crate) glob_alias: Arc<[(String, String)]>,
    pub(crate) source_tags: Option<Arc<oj_compiler::source_tags::SourceTags>>,
    pub(crate) fs_strict: bool,
    pub(crate) fs_deny: Vec<(glob::Pattern, bool)>,
    /// `resolve.alias` finds: a path specifier one covers is the host's.
    pub(crate) alias_finds: Vec<String>,
}

/// The fetch's state across the host's generations.
pub struct Service {
    root: PathBuf,
    /// The boot's config, for an environment's resolver before the dev
    /// server set the host's ([`EnvResolverSlot`]).
    config: Arc<oj_config::OjConfig>,
    stylex: Option<Arc<oj_stylex::plugin::StylexPlugin>>,
    /// The server's `server.fs.allow` roots, grown as modules resolve.
    fs_allow: Arc<Mutex<HashSet<PathBuf>>>,
    importer_formats: Arc<ImporterFormats>,
    /// The boot's import.meta.env from the env the host's config run wrote
    /// and the defines its config hooks returned (`runnerFetchDefines`);
    /// None where the boot folds none.
    env_builder: Option<EnvBuilder>,
    /// `resolve.preserveSymlinks`: a module's id is the path as resolved,
    /// not the real one.
    preserve_symlinks: bool,
    base: RwLock<Arc<Base>>,
    /// Whether the base is the server's (`set_base` ran): a host generation
    /// that starts after it (a revive, an init past the boot deadlines)
    /// pushes its defines too, and they must not replace the server's env.
    settled: AtomicBool,
    envs: Mutex<HashMap<String, Arc<EnvFetch>>>,
    pending: Mutex<HashMap<u64, Pending>>,
    next: AtomicU64,
    boot_resolvers: Mutex<HashMap<String, Arc<OjResolver>>>,
}

/// What folds the host's env delta and config-hook defines into the client
/// defines as the dev server does once it stands (lib.rs `fold_defines`),
/// for the fetches made under the host's init.
pub(crate) type EnvBuilder = Box<
    dyn Fn(&[(String, String)], &[(String, String)]) -> Arc<oj_compiler::ImportMetaEnv>
        + Send
        + Sync,
>;

/// One environment the host fetches through here.
struct EnvFetch {
    /// The environment's plugins the dev server does not stand in for, by
    /// their hook filters (plugin-host.mjs `runnerFetchPlan`): a module one
    /// of them may claim takes Vite's path.
    plan: BuildHookPlan,
    /// The environment's `resolve.builtins`: a specifier they name stays as
    /// written, for the runner to externalize.
    builtins: Vec<Builtin>,
    /// Whether the host stands in for the route splitter plugins here: their
    /// modules are the package's until a Start boot sets the splitter.
    route_split_stand_in: bool,
    /// The files an answered module's imports resolved to, here or in the
    /// host: Vite's `safeModulePaths`, which lets a resolved import load from
    /// outside `server.fs.allow`.
    safe: Mutex<HashSet<PathBuf>>,
}

impl EnvFetch {
    /// Vite's `safeModulePaths.addId`: the file an import resolved to, by
    /// the spellings `fetch` looks a module up by (no query or hash, the
    /// path as given and its real one).
    fn admit(&self, file: &Path) {
        let given = file.to_string_lossy();
        let clean = PathBuf::from(given.split(['?', '#']).next().unwrap_or(&given));
        let mut safe = self.safe.lock().unwrap();
        if let Ok(real) = std::fs::canonicalize(&clean) {
            if real != clean {
                safe.insert(real);
            }
        }
        safe.insert(clean);
    }
}

/// A module between `runnerFetch` and `runnerFetchCode`.
struct Pending {
    env: Arc<EnvFetch>,
    id: String,
    /// The compiled module, Vite's import analysis still to do.
    code: String,
    map_json: Option<String>,
    /// The imports resolved here: specifier to the url the runner fetches.
    urls: HashMap<String, String>,
    started: Instant,
}

/// How long the host has to come back for a module's code before the
/// pending entry is dropped (the host drops it itself when it falls back).
const PENDING_TTL: Duration = Duration::from_secs(120);

impl Service {
    pub(crate) fn new(
        root: PathBuf,
        config: Arc<oj_config::OjConfig>,
        stylex: Option<Arc<oj_stylex::plugin::StylexPlugin>>,
        fs_allow: Arc<Mutex<HashSet<PathBuf>>>,
        importer_formats: Arc<ImporterFormats>,
        env_builder: Option<EnvBuilder>,
        base: Base,
    ) -> Self {
        let preserve_symlinks = oj_config::resolve_preserve_symlinks(&config);
        Self {
            root,
            config,
            stylex,
            fs_allow,
            importer_formats,
            env_builder,
            preserve_symlinks,
            base: RwLock::new(Arc::new(base)),
            settled: AtomicBool::new(false),
            envs: Mutex::default(),
            pending: Mutex::default(),
            next: AtomicU64::new(0),
            boot_resolvers: Mutex::default(),
        }
    }

    /// The dev server's own compile inputs, once it stands (its config may
    /// be the one the plugins' config hooks resolved).
    pub(crate) fn set_base(&self, base: Base) {
        let mut guard = self.base.write().unwrap_or_else(|e| e.into_inner());
        *guard = Arc::new(base);
        self.settled.store(true, Ordering::Release);
    }

    /// `runnerFetchDefines`: the env the host's config run wrote and the
    /// `define` entries its config hooks returned, folded into the boot
    /// Base's import.meta.env as the dev server folds them once it stands,
    /// so a module compiled under the host's init reads what one compiled
    /// after does (the extraction's cached delta stood in until now). Once
    /// the server's base stands its env is the one, with what the boot's
    /// fold has not (the runtime env's redirect, Start's dev-styles define):
    /// a later host generation's push is acknowledged and kept out.
    fn set_defines(&self, env_delta: Option<&Value>, defines: Option<&Value>) -> Value {
        let Some(build) = &self.env_builder else {
            return json!({ "ok": false });
        };
        let pairs = |v: Option<&Value>| -> Vec<(String, String)> {
            v.and_then(Value::as_object)
                .map(|o| {
                    o.iter()
                        .map(|(k, v)| {
                            let expr = match v {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            };
                            (k.clone(), expr)
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut guard = self.base.write().unwrap_or_else(|e| e.into_inner());
        if self.settled.load(Ordering::Acquire) {
            return json!({ "ok": true, "kept": "server" });
        }
        let env = build(&pairs(env_delta), &pairs(defines));
        let mut next = Base::clone(&guard);
        next.env = env;
        *guard = Arc::new(next);
        json!({ "ok": true })
    }

    fn base(&self) -> Arc<Base> {
        Arc::clone(&self.base.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Answers the `runnerFetch*` ctx RPCs; None for another method.
    pub(crate) fn answer(
        &self,
        method: &str,
        args: &[Value],
        resolvers: &EnvResolverSlot,
        import_protection: Option<&ImportCheck>,
        route_splitter: Option<&Arc<dyn RouteSplitter>>,
        start_compile: bool,
    ) -> Option<Result<Value, String>> {
        let arg = |i: usize| args.get(i).and_then(Value::as_str).unwrap_or("");
        let ip = import_protection
            .filter(|check| check.runner_environments)
            .map(|check| &*check.ip);
        let passes = Passes {
            splitter: route_splitter,
            start_compile,
        };
        Some(Ok(match method {
            "runnerFetchPlan" => self.register(arg(0), args.get(1)),
            "runnerFetchDefines" => self.set_defines(args.first(), args.get(1)),
            "runnerFetch" => self.fetch(arg(0), arg(1), resolvers, ip, &passes),
            "runnerFetchCode" => self.code(args.first().and_then(Value::as_u64), args.get(1)),
            "runnerFetchDrop" => {
                if let Some(token) = args.first().and_then(Value::as_u64) {
                    self.pending.lock().unwrap().remove(&token);
                }
                Value::Null
            }
            _ => return None,
        }))
    }

    /// `runnerFetchPlan`: the environment's gate plan and builtins.
    fn register(&self, name: &str, plan: Option<&Value>) -> Value {
        let Some(v) = plan.filter(|v| v.is_object()) else {
            return json!({ "ok": false });
        };
        let env = EnvFetch {
            plan: BuildHookPlan {
                transform: HookFilterPlan::from_json(v.get("transform")),
                load: HookFilterPlan::from_json(v.get("load")),
                resolve_id: HookFilterPlan::from_json(v.get("resolveId")),
            },
            builtins: Builtin::list_from_json(v.get("builtins")),
            route_split_stand_in: v
                .get("standIns")
                .and_then(|s| s.get("routeSplit"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            safe: Mutex::default(),
        };
        self.envs
            .lock()
            .unwrap()
            .insert(name.to_string(), Arc::new(env));
        json!({ "ok": true })
    }

    /// The environment's resolver: the host's, as its plugins' `this.resolve`
    /// ends, once the dev server set them; before, one on the boot's config.
    fn resolver(&self, env: &str, resolvers: &EnvResolverSlot) -> Arc<OjResolver> {
        if let Some(r) = resolvers.for_environment(env, resolvers.is_server(env)) {
            return r;
        }
        let mut boot = self.boot_resolvers.lock().unwrap();
        if let Some(r) = boot.get(env) {
            return Arc::clone(r);
        }
        let r = Arc::new(crate::environment_resolver(
            &self.root,
            &self.config,
            env,
            true,
            true,
            None,
        ));
        boot.insert(env.to_string(), Arc::clone(&r));
        r
    }

    /// Vite's isFileLoadingAllowed, as the ssr pipeline applies it
    /// (`ssr::ssr_module_allowed`): the deny list under `strict: false` too.
    fn allowed(&self, base: &Base, path: &Path) -> bool {
        let real = std::fs::canonicalize(path).ok();
        if [Some(path), real.as_deref()]
            .into_iter()
            .flatten()
            .any(|p| crate::module_pipeline::path_is_denied(p, &self.root, &base.fs_deny))
        {
            return false;
        }
        if !base.fs_strict {
            return true;
        }
        let allow = self.fs_allow.lock().unwrap().clone();
        crate::ssr::module_read_allowed(&self.root, &allow, path)
    }

    /// `runnerFetch`: `{ skip }` names why a module takes Vite's path.
    fn fetch(
        &self,
        env_name: &str,
        url: &str,
        resolvers: &EnvResolverSlot,
        ip: Option<&ImportProtection>,
        passes: &Passes<'_>,
    ) -> Value {
        let env = self.envs.lock().unwrap().get(env_name).cloned();
        let Some(env) = env else {
            return skip("environment not planned");
        };
        let Some(path) = module_path(&self.root, url) else {
            return skip("no file for the url");
        };
        let Some(ext) = script_ext(&path).map(str::to_string) else {
            return skip("not a script");
        };
        // Vite's resolver answers a file by its real path (`preserveSymlinks`
        // off), and the module graph is keyed by that id.
        let path = if self.preserve_symlinks {
            path
        } else {
            std::fs::canonicalize(&path).unwrap_or(path)
        };
        let id = path.to_string_lossy().into_owned();
        let base = self.base();
        // Vite resolves the url through its alias plugin too.
        if crate::ssr::matches_alias(&base.alias_finds, url) {
            return skip("an alias");
        }
        if !(self.allowed(&base, &path) || env.safe.lock().unwrap().contains(&path)) {
            return skip("outside server.fs.allow");
        }
        if env.plan.load.wants(&id, None) {
            return skip("a plugin's load filter");
        }
        // Vite resolves a fetched url through the resolveId hooks too, for a
        // module not yet in the graph (doTransform).
        if env.plan.resolve_id.wants(url, None) || env.plan.resolve_id.wants(&id, None) {
            return skip("a plugin's resolveId filter");
        }
        let Ok(source) = std::fs::read_to_string(&path) else {
            return skip("unreadable");
        };
        // vite:import-glob's hotUpdate invalidates a glob's importer when a
        // file the glob matches is added or removed, from what its transform
        // recorded: Vite's path records it.
        if source.contains("import.meta.glob") {
            return skip("import.meta.glob");
        }
        // vite:import-analysis records a module's `import.meta.hot.accept`
        // boundaries in the graph, where a hot update's walk stops: Vite's
        // path records them.
        if source.contains("import.meta.hot") {
            return skip("import.meta.hot");
        }
        // A Start boot sets its route splitter once the tree is generated,
        // after the host's init: until then a route module is the package's
        // splitter's (the stand-in's handler falls back to it on Vite's path).
        if env.route_split_stand_in
            && passes.splitter.is_none()
            && oj_compiler::route_options::names_a_route_factory(&source)
        {
            return skip("a route before the splitter");
        }
        if env.plan.transform.wants(&id, Some(&source)) {
            return skip("a plugin's transform filter");
        }
        // Start's self-denial transform (plugin-host.mjs
        // `runnerImportSelfDenial`): a module the rules deny this side is
        // its mock.
        let source = match ip {
            Some(ip) => match self_denial(ip, &id, source) {
                Ok(source) => source,
                Err(()) => return skip("import protection"),
            },
            None => source,
        };
        let resolver = self.resolver(env_name, resolvers);
        let compiled = if ext == "json" {
            match oj_compiler::json::to_esm(&source, &id) {
                Ok(code) => Compiled {
                    code,
                    map_json: None,
                    imports: Vec::new(),
                    dynamic_imports: Vec::new(),
                },
                Err(_) => return skip("json"),
            }
        } else {
            match self.compile(&base, &resolver, &id, &path, source, passes) {
                Ok(compiled) => compiled,
                Err(reason) => return skip(reason),
            }
        };
        // A code filter Vite tests after its vite:oxc slot sees the compiled
        // text: the gate asks on both, so it over-matches at most.
        if env.plan.transform.wants(&id, Some(&compiled.code)) {
            return skip("a plugin's code filter");
        }
        let mut specifiers = Vec::new();
        let mut urls = HashMap::new();
        let mut seen = HashSet::new();
        let imports = compiled
            .imports
            .iter()
            .map(|s| (s, true))
            .chain(compiled.dynamic_imports.iter().map(|s| (s, false)));
        for (spec, is_static) in imports {
            if !seen.insert(spec.clone()) {
                continue;
            }
            let mut entry = json!({ "spec": spec, "static": is_static });
            let external = env.builtins.iter().any(|b| b.matches(spec))
                || spec.starts_with("data:")
                || crate::module_pipeline::is_external_url(spec);
            if external {
                entry["external"] = Value::Bool(true);
            } else if is_path_specifier(spec)
                && !crate::ssr::matches_alias(&base.alias_finds, spec)
                && !env.plan.resolve_id.wants(spec, None)
            {
                match self.resolve_here(&env, &resolver, ip, &id, &path, spec) {
                    Ok(Some((dep_url, dep_id))) => {
                        urls.insert(spec.clone(), dep_url.clone());
                        entry["url"] = Value::String(dep_url);
                        entry["id"] = Value::String(dep_id);
                    }
                    Ok(None) => {}
                    Err(()) => return skip("an import did not resolve"),
                }
            }
            specifiers.push(entry);
        }
        let token = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut pending = self.pending.lock().unwrap();
            pending.retain(|_, p| p.started.elapsed() < PENDING_TTL);
            pending.insert(
                token,
                Pending {
                    env: Arc::clone(&env),
                    id: id.clone(),
                    code: compiled.code,
                    map_json: compiled.map_json,
                    urls,
                    started: Instant::now(),
                },
            );
        }
        json!({ "token": token, "id": id, "file": id, "specifiers": specifiers })
    }

    /// The dev-ssr compile of `ssr::compile_ssr`, for a file on disk: the
    /// stand-ins the host installed for the environment ahead of it, in the
    /// plugins' order (Start's compiler, the route splitter, then StyleX as
    /// the client path runs it), the source tags in the compile, Fast
    /// Refresh off, `import.meta.env.SSR` true. Err names why the module
    /// goes to Vite's path: a compile that fails, which Vite's pipeline then
    /// reports as it does, or a module the host keeps for a package's own
    /// handler.
    fn compile(
        &self,
        base: &Base,
        resolver: &Arc<OjResolver>,
        id: &str,
        path: &Path,
        source: String,
        passes: &Passes<'_>,
    ) -> Result<Compiled, &'static str> {
        let mut source = source;
        if passes.start_compile {
            // plugin-host.mjs runnerStartCompile keeps the package's handler
            // for a <Hydrate> boundary, and for a module its passes do not
            // read (`fallback`) or fail over (`error`).
            if source.contains("@tanstack/react-start") && has_word(&source, "Hydrate") {
                return Err("a hydrate boundary");
            }
            match crate::plugins::start_compile::transform(&self.root, id, &source) {
                Ok(Value::Null) => {}
                Ok(out) => match out.get("code").and_then(Value::as_str) {
                    Some(code) => source = code.to_string(),
                    None => return Err("start compile"),
                },
                Err(_) => return Err("start compile"),
            }
        }
        if let Some(splitter) = passes.splitter {
            match splitter.split(id, &source, false) {
                Ok(Some(code)) => source = code,
                Ok(None) => {}
                Err(_) => return Err("route split"),
            }
        }
        let (source, stylex_rules) = match &self.stylex {
            Some(plugin) if plugin.handles(id, &source) => {
                let file = Path::new(id.split('?').next().unwrap_or(id));
                match plugin
                    .transform_source_mapped(file, &source, false)
                    .map_err(|_| "compile")?
                {
                    Some(out) => (out.code, Some(out.rules)),
                    None => (source, Some(Vec::new())),
                }
            }
            _ => (source, None),
        };
        let mut opts = oj_compiler::CompileOptions::dev();
        opts.jsx = base.jsx.clone();
        opts.env = Some(Arc::clone(&base.env));
        opts.root = Some(self.root.clone());
        opts.alias = Arc::clone(&base.glob_alias);
        let glob_resolver = Arc::clone(resolver);
        opts.glob_paths = Some(oj_compiler::GlobPaths(Arc::new(
            move |importer, pattern| glob_resolver.glob_mapped(importer, pattern),
        )));
        opts.source_tags = base.source_tags.clone();
        opts.refresh = false;
        opts.ssr = true;
        if stylex_rules.is_none() {
            opts.stylex = self.stylex.clone();
        }
        let out = oj_compiler::compile(path, &source, &opts).map_err(|_| "compile")?;
        // The plugin collects every environment's rules into the one sheet,
        // by module id, as the runner stand-in records them.
        if let Some(plugin) = &self.stylex {
            plugin.record_module_rules(id, stylex_rules.as_deref().unwrap_or(&out.stylex_rules));
        }
        Ok(Compiled {
            code: out.code,
            map_json: out.map_json,
            imports: out.imports,
            dynamic_imports: out.dynamic_imports,
        })
    }

    /// A path specifier resolved here, through Start's import protection
    /// where the environment checks through it (plugin-host.mjs
    /// `runnerImportResolve`, the same operations): the url the runner
    /// fetches and the module graph's id for it. Err sends the whole module
    /// to Vite's path, which raises the import's error as Vite does.
    fn resolve_here(
        &self,
        env: &EnvFetch,
        resolver: &OjResolver,
        ip: Option<&ImportProtection>,
        importer: &str,
        importer_path: &Path,
        spec: &str,
    ) -> Result<Option<(String, String)>, ()> {
        let mut check = false;
        if let Some(ip) = ip {
            let before = hosted::rpc(ip, &rpc_args(&["resolve", "server", importer, spec, ""]))
                .map_err(|_| ())?;
            if before.get("error").is_some() {
                return Err(());
            }
            if let Some(id) = before.get("id").and_then(Value::as_str) {
                return Ok(Some((id_url(id), id.to_string())));
            }
            check = before.get("check").is_some();
        }
        let file = resolver.resolve_from(importer_path, spec).map_err(|_| ())?;
        if check {
            let resolved = file.to_string_lossy();
            let after = hosted::rpc(
                ip.ok_or(())?,
                &rpc_args(&["after", "server", importer, spec, &resolved, ""]),
            )
            .map_err(|_| ())?;
            if after.get("error").is_some() {
                return Err(());
            }
            if let Some(id) = after.get("id").and_then(Value::as_str) {
                return Ok(Some((id_url(id), id.to_string())));
            }
        }
        let dep_url = url_of(&self.root, &file);
        let dep_id = file.to_string_lossy().into_owned();
        env.admit(&file);
        Ok(Some((dep_url, dep_id)))
    }

    /// `runnerFetchCode`: Null sends the host to Vite's fetchModule.
    fn code(&self, token: Option<u64>, resolutions: Option<&Value>) -> Value {
        let pending = token.and_then(|t| self.pending.lock().unwrap().remove(&t));
        let Some(pending) = pending else {
            return skip("no pending module");
        };
        let mut urls = pending.urls;
        let mut interop = HashMap::new();
        if let Some(answers) = resolutions.and_then(Value::as_object) {
            for (spec, answer) in answers {
                let Some(url) = answer.get("url").and_then(Value::as_str) else {
                    continue;
                };
                if answer.get("interop").and_then(Value::as_bool) == Some(true) {
                    interop.insert(spec.clone(), url.to_string());
                }
                urls.insert(spec.clone(), url.to_string());
                if let Some(id) = answer.get("id").and_then(Value::as_str) {
                    let file = Path::new(id);
                    if file.is_absolute() {
                        pending.env.admit(file);
                    }
                }
            }
        }
        // The compiled module is JavaScript, whatever the file's extension:
        // the passes below read it as such, so no import is dropped as
        // TypeScript's compile drops an unused one.
        let js_path = Path::new(&pending.id).with_extension("js");
        let mut code = pending.code;
        // Vite's import analysis interops a named import of an optimized
        // CommonJS dependency ahead of its ssrTransform: the same rewrite,
        // the one the client path runs.
        if !interop.is_empty() {
            let format = crate::plugin_routes::importer_format(&self.importer_formats, &pending.id);
            let target = |spec: &str| {
                interop
                    .get(spec)
                    .map(|url| InteropTarget::new(url.clone(), InteropKind::PreBundle))
            };
            if let Some(rewritten) = oj_compiler::interop::rewrite_cjs_interop_logged(
                &code,
                &js_path,
                format,
                &LaterTransforms::default(),
                &|spec: &str| interop.contains_key(spec),
                &target,
                &mut crate::module_pipeline::warn_interop_once,
            ) {
                code = rewritten;
            }
        }
        let Ok(code) =
            oj_compiler::ssr::ssr_transform_specifiers(&code, &js_path, &mut Urls(&urls))
        else {
            return skip("runner rewrite");
        };
        let map = pending
            .map_json
            .as_deref()
            .and_then(|m| serde_json::from_str::<Value>(m).ok())
            .unwrap_or(Value::Null);
        json!({ "code": code, "map": map })
    }
}

/// The stand-ins the host installed for the environment, whose work the
/// fetch here does too (plugin-host.mjs marks them `runnerFetchStandIns`,
/// so the gate leaves their modules to this path).
pub(crate) struct Passes<'a> {
    /// The dev server's route splitter, when a Start boot set one.
    pub(crate) splitter: Option<&'a Arc<dyn RouteSplitter>>,
    /// Whether the server environments compile Start's functions through
    /// the dev server (`plugins::start_compile`).
    pub(crate) start_compile: bool,
}

/// Whether `code` has `word` outside a longer word (JavaScript's
/// `\bword\b`: letters, digits and `_` are word characters).
fn has_word(code: &str, word: &str) -> bool {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut from = 0;
    while let Some(at) = code[from..].find(word) {
        let start = from + at;
        let end = start + word.len();
        let before = code[..start].chars().next_back().is_some_and(ident);
        let after = code[end..].chars().next().is_some_and(ident);
        if !before && !after {
            return true;
        }
        from = end;
    }
    false
}

struct Compiled {
    code: String,
    map_json: Option<String>,
    imports: Vec<String>,
    dynamic_imports: Vec<String>,
}

/// What the runner transform writes for each specifier: its url where one
/// was resolved, the specifier itself otherwise (a builtin, an external url).
struct Urls<'a>(&'a HashMap<String, String>);

impl Specifiers for Urls<'_> {
    fn specifier(&mut self, spec: &str, _is_static: bool) -> String {
        self.0
            .get(spec)
            .cloned()
            .unwrap_or_else(|| spec.to_string())
    }
}

/// Start's self-denial transform over the module's source: the code goes
/// over only when it names a marker or the check asks for it.
fn self_denial(ip: &ImportProtection, id: &str, source: String) -> Result<String, ()> {
    let marked = source.contains("-start/server-only") || source.contains("-start/client-only");
    let ask =
        |code: &str| hosted::rpc(ip, &rpc_args(&["transform", "server", id, code])).map_err(|_| ());
    let mut out = ask(if marked { &source } else { "" })?;
    if out.get("needCode").is_some() {
        out = ask(&source)?;
    }
    Ok(match out.get("code").and_then(Value::as_str) {
        Some(code) => code.to_string(),
        None => source,
    })
}

/// The file a runner url names, Vite's `moduleUrlToFilePath`: `/@fs/<path>`,
/// else the root-relative path, else (the worker's entry, which the runner
/// asks for by its absolute path) the url as a path. None for a url with a
/// query or hash (`?v=` of a pre-bundle, `?url`, a route's `?tsr-split`),
/// another `/@` namespace or no such file.
fn module_path(root: &Path, url: &str) -> Option<PathBuf> {
    if !url.starts_with('/') || url.contains(['?', '#']) {
        return None;
    }
    if let Some(rest) = url.strip_prefix("/@fs/") {
        let path = PathBuf::from(format!("/{}", rest.trim_start_matches('/')));
        return path.is_file().then_some(path);
    }
    if url.starts_with("/@") {
        return None;
    }
    let under_root = root.join(&url[1..]);
    if under_root.is_file() {
        return Some(under_root);
    }
    let absolute = PathBuf::from(url);
    absolute.is_file().then_some(absolute)
}

/// The url the runner fetches a file by, Vite's `fileToModuleUrl`: root
/// relative under the root, `/@fs/<path>` elsewhere.
fn url_of(root: &Path, file: &Path) -> String {
    let file = file.to_string_lossy();
    let root = root.to_string_lossy();
    if *file == *root {
        return "/".to_string();
    }
    let root_slash = format!("{}/", root.trim_end_matches('/'));
    match file.strip_prefix(root_slash.as_str()) {
        Some(rel) => format!("/{rel}"),
        None => format!("/@fs/{}", file.trim_start_matches('/')),
    }
}

/// The url the runner fetches a plugin's id by, Vite's `moduleUrlToBrowserUrl`:
/// wrapped in `/@id/`, its null byte spelled, unless it already reads as a url.
fn id_url(id: &str) -> String {
    if id.starts_with('.') || id.starts_with('/') {
        return id.to_string();
    }
    format!("/@id/{}", id.replacen('\0', "__x00__", 1))
}

/// Whether a specifier names a file by path, which the resolver here places
/// (the rest, a bare or aliased specifier, is the host's resolver's).
fn is_path_specifier(spec: &str) -> bool {
    spec.starts_with("./")
        || spec.starts_with("../")
        || spec.starts_with('/')
        || spec == "."
        || spec == ".."
}

/// The extensions the fast path compiles: what `oj_compiler::compile` reads
/// as a script, and JSON. A stylesheet, an asset or a CommonJS file takes
/// Vite's path, as a file under a query does.
fn script_ext(path: &Path) -> Option<&str> {
    path.extension()
        .and_then(|e| e.to_str())
        .filter(|ext| matches!(*ext, "js" | "jsx" | "ts" | "tsx" | "mjs" | "mts" | "json"))
}

/// Why a module takes Vite's path, for the host's `DEBUG=oj:boot` lines.
fn skip(reason: &str) -> Value {
    json!({ "skip": reason })
}

fn rpc_args(items: &[&str]) -> Vec<Value> {
    items
        .iter()
        .map(|s| Value::String((*s).to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_follow_vites_file_to_module_url() {
        let root = Path::new("/app");
        assert_eq!(url_of(root, Path::new("/app/src/a.ts")), "/src/a.ts");
        assert_eq!(url_of(root, Path::new("/app")), "/");
        assert_eq!(
            url_of(root, Path::new("/deps/node_modules/x/index.js")),
            "/@fs/deps/node_modules/x/index.js"
        );
        // A root that is a prefix of another directory's name is no parent.
        assert_eq!(url_of(root, Path::new("/apple/a.ts")), "/@fs/apple/a.ts");
    }

    #[test]
    fn plugin_ids_wrap_as_vites_browser_urls() {
        assert_eq!(id_url("\0virtual:x"), "/@id/__x00__virtual:x");
        assert_eq!(id_url("virtual:x"), "/@id/virtual:x");
        assert_eq!(id_url("/src/a.ts"), "/src/a.ts");
        assert_eq!(id_url("./a"), "./a");
    }

    #[test]
    fn a_runner_url_names_a_file_or_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.ts"), "export {}").unwrap();
        assert_eq!(module_path(root, "/src/a.ts"), Some(root.join("src/a.ts")));
        let by_fs = format!("/@fs{}", root.join("src/a.ts").display());
        assert_eq!(module_path(root, &by_fs), Some(root.join("src/a.ts")));
        let absolute = root.join("src/a.ts").display().to_string();
        assert_eq!(module_path(root, &absolute), Some(root.join("src/a.ts")));
        assert_eq!(module_path(root, "/src/a.ts?v=abc"), None);
        assert_eq!(module_path(root, "/src/a.ts?tsr-split=component"), None);
        assert_eq!(module_path(root, "/@id/__x00__virtual:x"), None);
        assert_eq!(module_path(root, "/src/missing.ts"), None);
        assert_eq!(module_path(root, "react"), None);
    }

    #[test]
    fn only_scripts_and_json_compile_here() {
        assert_eq!(script_ext(Path::new("/a/b.tsx")), Some("tsx"));
        assert_eq!(script_ext(Path::new("/a/b.json")), Some("json"));
        assert_eq!(script_ext(Path::new("/a/b.css")), None);
        assert_eq!(script_ext(Path::new("/a/b.cjs")), None);
        assert_eq!(script_ext(Path::new("/a/b.svg")), None);
    }

    #[test]
    fn a_word_is_found_outside_longer_identifiers() {
        assert!(has_word("import { Hydrate } from \"x\";", "Hydrate"));
        assert!(has_word("<Hydrate>", "Hydrate"));
        assert!(has_word("$Hydrate", "Hydrate"));
        assert!(!has_word("const useHydrate = 1; Hydrated()", "Hydrate"));
        assert!(!has_word("", "Hydrate"));
    }

    fn service_at(root: &Path, env_builder: Option<EnvBuilder>) -> Service {
        Service::new(
            root.to_path_buf(),
            Arc::new(oj_config::OjConfig::default()),
            None,
            Arc::new(Mutex::new(HashSet::new())),
            Arc::new(ImporterFormats::new(false)),
            env_builder,
            Base {
                jsx: oj_compiler::JsxConfig::default(),
                env: Arc::new(oj_compiler::ImportMetaEnv::new(Vec::new(), Vec::new())),
                glob_alias: Arc::from(Vec::<(String, String)>::new()),
                source_tags: None,
                fs_strict: false,
                fs_deny: Vec::new(),
                alias_finds: Vec::new(),
            },
        )
    }

    /// A plan with no plugin on any hook (a missing hook reads fail-open).
    fn plan(stand_ins: Value) -> Value {
        let none = json!({ "present": false, "unfiltered": false, "plugins": [] });
        json!({ "transform": none, "load": none, "resolveId": none, "standIns": stand_ins })
    }

    fn fetch(service: &Service, env: &str, url: &str) -> Value {
        service
            .answer(
                "runnerFetch",
                &[json!(env), json!(url)],
                &EnvResolverSlot::default(),
                None,
                None,
                false,
            )
            .unwrap()
            .unwrap()
    }

    // A route module of an environment the host stands in for the splitter
    // in takes Vite's path until a splitter is set; one of an environment
    // without the stand-in compiles here; a module with `import.meta.hot`
    // takes Vite's path, which records its boundaries.
    #[test]
    fn the_gates_hold_a_route_before_the_splitter_and_a_hot_module() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src/routes")).unwrap();
        std::fs::write(
            root.join("src/routes/a.tsx"),
            "import { createFileRoute } from \"@tanstack/react-router\";\nexport const Route = createFileRoute(\"/a\")({ component: () => null });\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/hot.ts"),
            "export const a = 1;\nif (import.meta.hot) import.meta.hot.accept();\n",
        )
        .unwrap();
        let service = service_at(&root, None);
        assert_eq!(
            service.register("ssr", Some(&plan(json!({ "routeSplit": true })))),
            json!({ "ok": true })
        );
        assert_eq!(
            service.register("plain", Some(&plan(json!({})))),
            json!({ "ok": true })
        );
        assert_eq!(
            fetch(&service, "ssr", "/src/routes/a.tsx"),
            json!({ "skip": "a route before the splitter" })
        );
        let answered = fetch(&service, "plain", "/src/routes/a.tsx");
        assert!(answered.get("token").is_some(), "{answered}");
        assert_eq!(
            answered.get("id").and_then(Value::as_str),
            Some(root.join("src/routes/a.tsx").to_string_lossy().as_ref())
        );
        assert_eq!(
            fetch(&service, "plain", "/src/hot.ts"),
            json!({ "skip": "import.meta.hot" })
        );
    }

    // `runnerFetchDefines` folds the host's env delta and config-hook defines
    // into the Base's env through the boot's builder, the rest of the Base
    // kept; a service without a builder says so.
    #[test]
    fn the_hosts_defines_replace_the_boot_env() {
        let dir = tempfile::tempdir().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let built = Arc::new(oj_compiler::ImportMetaEnv::new(Vec::new(), Vec::new()));
        let builder: EnvBuilder = {
            let seen = Arc::clone(&seen);
            let built = Arc::clone(&built);
            Box::new(move |delta, defines| {
                seen.lock()
                    .unwrap()
                    .push((delta.to_vec(), defines.to_vec()));
                Arc::clone(&built)
            })
        };
        let service = service_at(dir.path(), Some(builder));
        let before = service.base();
        let out = service
            .answer(
                "runnerFetchDefines",
                &[
                    json!({ "VITE_X": "1" }),
                    json!({ "__Y__": "2", "__N__": 3 }),
                ],
                &EnvResolverSlot::default(),
                None,
                None,
                false,
            )
            .unwrap()
            .unwrap();
        assert_eq!(out, json!({ "ok": true }));
        let after = service.base();
        assert!(Arc::ptr_eq(&after.env, &built));
        assert!(!Arc::ptr_eq(&before.env, &after.env));
        assert_eq!(before.fs_strict, after.fs_strict);
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, vec![("VITE_X".to_string(), "1".to_string())]);
        let mut defines = calls[0].1.clone();
        defines.sort();
        assert_eq!(
            defines,
            vec![
                ("__N__".to_string(), "3".to_string()),
                ("__Y__".to_string(), "2".to_string())
            ]
        );
        drop(calls);

        // The server stands: a later generation's push (a revive) keeps its env.
        let servers = Arc::new(oj_compiler::ImportMetaEnv::new(Vec::new(), Vec::new()));
        let mut base = Base::clone(&service.base());
        base.env = Arc::clone(&servers);
        service.set_base(base);
        let out = service
            .answer(
                "runnerFetchDefines",
                &[json!({ "VITE_X": "2" }), json!({})],
                &EnvResolverSlot::default(),
                None,
                None,
                false,
            )
            .unwrap()
            .unwrap();
        assert_eq!(out, json!({ "ok": true, "kept": "server" }));
        assert!(Arc::ptr_eq(&service.base().env, &servers));
        assert_eq!(seen.lock().unwrap().len(), 1);

        let without = service_at(dir.path(), None);
        assert_eq!(
            without
                .answer(
                    "runnerFetchDefines",
                    &[json!({}), json!({})],
                    &EnvResolverSlot::default(),
                    None,
                    None,
                    false
                )
                .unwrap()
                .unwrap(),
            json!({ "ok": false })
        );
    }

    #[test]
    fn path_specifiers_resolve_here_and_bare_ones_in_the_host() {
        assert!(is_path_specifier("./a"));
        assert!(is_path_specifier("../a"));
        assert!(is_path_specifier("/src/a"));
        assert!(!is_path_specifier("react"));
        assert!(!is_path_specifier("@scope/pkg"));
        assert!(!is_path_specifier("#internal"));
    }
}
