// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! TanStack Start's bundles on oj's own rolldown: the production client,
//! server and Cloudflare Worker builds, and the dev client bundle with its
//! hot updates. The bundler is the rolldown oj links (`BundlerBuilder` for a
//! build, `rolldown_dev`'s `DevEngine` for hot updates), the same one
//! `oj build` drives for any other app. The app's Vite plugins run in plugin
//! hosts (one per environment) behind [`host::StartHostPlugin`]; what the
//! TanStack Vite plugin would inject (the framework's entry aliases, the
//! client side of `createServerFn`, the asset and stylesheet conventions)
//! comes from the plugins in this module.

pub(crate) mod alias;
pub(crate) mod assets;
pub(crate) mod chunks;
pub(crate) mod cloudflare;
pub(crate) mod code;
pub(crate) mod dev;
pub(crate) mod errors;
pub(crate) mod facts;
pub(crate) mod host;
pub(crate) mod hosts;
pub(crate) mod hot;
pub(crate) mod import_protection;
pub(crate) mod inputs;
pub(crate) mod lazy;
pub(crate) mod prod;
pub(crate) mod refresh;
pub(crate) mod route_tree;
pub(crate) mod server_fn_provider;
pub(crate) mod shims;
pub(crate) mod side_effects;
pub(crate) mod vite_transform;

use std::path::{Path, PathBuf};

/// Which command a bundle serves: the dev server's client bundle, or `oj build`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    Serve,
    Build,
}

/// What every Start bundle of one command is configured from.
pub(crate) struct StartConfig {
    pub root: PathBuf,
    /// `.oj-cache/v1/start`: the framework entries oj writes (client-entry,
    /// manifest, plugin adapters, ...) and the dev bundle's outputs.
    pub cache: PathBuf,
    pub command: Command,
    /// Vite's `--mode`.
    pub mode: String,
    pub config: oj_config::OjConfig,
    pub app_env: oj_env::AppEnv,
    /// Vite's `base`, normalized (`/`, `/x/` or `./`).
    pub base: String,
    /// The config's `@stylexjs/unplugin`, run natively in every app bundle.
    pub stylex: Option<std::sync::Arc<oj_stylex::plugin::StylexPlugin>>,
    /// Tag every JSX element of an app module with its source in the dev
    /// client bundle (see `oj_compiler::source_tags`).
    pub source_tags: Option<std::sync::Arc<oj_compiler::source_tags::SourceTags>>,
    /// Start's import protection where a dev server checks the imports
    /// itself (`oj_server::import_protection`): what a dev bundle on no
    /// plugin host checks with, the same object as the server render's (one
    /// on the dev server's host shares the host's). None for a build, whose
    /// host runs Start's plugin.
    pub import_protection: Option<std::sync::Arc<oj_server::import_protection::ImportProtection>>,
    /// The runtime the bundles run on (see `oj_server::rolldown_runtime`).
    pub rolldown: tokio::runtime::Handle,
}

/// TanStack Start's load-env plugin: `Object.assign(process.env,
/// loadEnv(mode, root, ""))`, so server code sees every var of the mode's
/// `.env` files, not only `envPrefix` ones. A var the shell sets keeps the
/// shell's value.
pub(crate) fn dotenv_process_vars(
    env: &oj_env::Env,
    app_env: &oj_env::AppEnv,
) -> Vec<(String, String)> {
    app_env
        .loaded()
        .iter()
        .filter(|(k, _)| env.var_os(k).is_none())
        .cloned()
        .collect()
}

impl StartConfig {
    /// The prefix the dev server's urls take under `base` (see
    /// [`oj_server::start_dev_url_base`]).
    pub fn dev_url_base(&self) -> String {
        oj_server::start_dev_url_base(&self.base)
    }

    pub fn node_env(&self) -> &str {
        self.app_env.node_env()
    }

    pub fn is_production(&self) -> bool {
        self.app_env.is_production()
    }

    /// The app's router entry (`#tanstack-router-entry`) as Start resolved
    /// it (see [`StartEntries`]).
    pub fn router_entry(&self) -> PathBuf {
        StartEntries::resolve(&self.config, &self.root).router
    }

    /// `#tanstack-start-entry`: the app's start entry as Start resolved it
    /// (see [`StartEntries`]); without one, a build enters the framework's
    /// default entry file where the extracted alias points
    /// (`@tanstack/react-start/dist/plugin/default-entry/start.ts`), as
    /// `vite build` bundles it: the server's chunk is `assets/start-<hash>.js`,
    /// keyed in the manifest by that file. The dev bundle (and a build with
    /// no extracted alias) takes oj's stub of the same default (`export
    /// const startInstance = undefined`). The client needs the real file
    /// too: `functionMiddleware` wraps server-fn calls in the browser.
    pub fn start_entry(&self) -> PathBuf {
        StartEntries::resolve(&self.config, &self.root)
            .start
            .or_else(|| match self.command {
                Command::Build => {
                    start_alias_file(&self.config, &self.root, "#tanstack-start-entry")
                }
                Command::Serve => None,
            })
            .unwrap_or_else(|| self.cache.join("start-entry.ts"))
    }

    /// Start's generated route tree (`tanstackStart`'s `srcDirectory` and
    /// `router.generatedRouteTree`; see `oj_config::start_route_tree`).
    pub fn route_tree(&self) -> PathBuf {
        oj_config::start_route_tree(&self.config, &self.root)
    }

    /// How the generated tree spells a route file's import
    /// (`tanstackStart({ router: { addExtensions } })`): what tells the
    /// splitter a file is a route (`route_tree::RouteFiles`).
    pub fn route_import_extensions(&self) -> oj_route_tree::AddExtensions {
        route_tree::configured_add_extensions(&self.config)
    }

    /// The route splitter's configured groupings
    /// (`tanstackStart({ router: { codeSplittingOptions: { defaultBehavior } } })`),
    /// None for its default.
    pub fn split_groupings(&self) -> Option<oj_compiler::route_split::Groupings> {
        route_tree::configured_groupings(&self.config)
    }

    /// Whether the routes are split by Start's own splitter plugins on the
    /// plugin host rather than by oj's: the config sets a splitter option
    /// only they run (`codeSplittingOptions.splitBehavior`, a function, or
    /// `compilerPlugins`), or the installed router-plugin is one oj's
    /// splitter does not follow (`oj_server::plugins::start_routes_split_in_host`).
    /// A host told so keeps those plugins and the router generator in
    /// (plugin-host.mjs `startLeavesOut`); a bundle on no host splits with
    /// oj's whatever this says.
    pub fn routes_split_in_host(&self) -> bool {
        oj_server::plugins::start_routes_split_in_host(&self.root, &self.config).is_some()
    }

    /// The app's own Start server entry (`tanstackStart({ server: { entry } })`),
    /// when it configures one; else the bundle enters at oj's.
    pub fn server_entry(&self) -> Option<PathBuf> {
        crate::start_dev::configured_start_server_entry(&self.config, &self.root)
    }

    /// The client bundle's entry: the app's own Start client entry
    /// (`tanstackStart({ client: { entry } })`, or `<srcDirectory>/client.*`
    /// by convention), as `virtual:tanstack-start-client-entry` resolves
    /// under Vite. Without one, a build enters at the framework's default
    /// entry file (`@tanstack/react-start/dist/plugin/default-entry/client.tsx`,
    /// where the extracted alias points): the entry is the chunk's facade,
    /// so `vite build`'s manifest keys the row by that file, root-relative.
    /// The dev bundle (and a build with no extracted alias) enters at oj's
    /// stub of the same default (hydrateRoot of StartClient).
    pub fn client_entry(&self) -> PathBuf {
        crate::start_dev::configured_start_client_entry(&self.config, &self.root)
            .or_else(|| match self.command {
                Command::Build => start_alias_file(
                    &self.config,
                    &self.root,
                    "virtual:tanstack-start-client-entry",
                ),
                Command::Serve => None,
            })
            .unwrap_or_else(|| self.cache.join("client-entry.tsx"))
    }

    /// The client environment's output directory, as Start's config hook
    /// declares it (`vite/output-directory.ts`): the config's own
    /// `environments.client.build.outDir` first, else `<outDir>/client`
    /// (`dist` is the `--out`/`build.outDir` the caller resolved).
    pub fn client_out_dir(&self, dist: &Path) -> PathBuf {
        match environment_build_str(&self.config, "client", "outDir") {
            Some(dir) => self.root.join(dir),
            None => dist.join("client"),
        }
    }

    /// Whether the client build copies `publicDir` into its output: Vite's
    /// prepareOutDir copies only when the environment's `build.copyPublicDir`
    /// (default true) and `publicDir` are both on.
    pub fn client_copies_public_dir(&self) -> bool {
        oj_config::environment_build_bool(&self.config, "client", "copyPublicDir")
            .or_else(|| self.config.build.as_ref().and_then(|b| b.copy_public_dir))
            .unwrap_or(true)
    }

    /// `build.assetsDir` of the `env_name` environment (its own before the
    /// top level's, Vite's default `assets`), normalized to an outDir-relative
    /// directory with no surrounding slashes.
    pub fn assets_dir(&self, env_name: &str) -> String {
        environment_assets_dir(&self.config, env_name)
    }

    /// `tail` under the environment's assets directory, as Vite spells its
    /// default output patterns (`<assetsDir>/[name]-[hash].js`).
    pub fn assets_path(&self, env_name: &str, tail: &str) -> String {
        oj_config::assets_dir_path(&self.assets_dir(env_name), tail)
    }

    /// The framework seam every client bundle fills in (what TanStack's Vite
    /// plugin resolves): the router, the start instance, the plugin adapter
    /// list, the manifest, the injected head scripts and the fn stubs.
    pub fn client_aliases(&self) -> Vec<(String, PathBuf)> {
        vec![
            ("#tanstack-router-entry".into(), self.router_entry()),
            ("#tanstack-start-entry".into(), self.start_entry()),
            (
                "#tanstack-start-plugin-adapters".into(),
                self.cache.join("empty-plugin-adapters.ts"),
            ),
            (
                "tanstack-start-manifest:v".into(),
                self.cache.join("manifest.ts"),
            ),
            (
                "tanstack-start-injected-head-scripts:v".into(),
                self.cache.join("injected-head-scripts.ts"),
            ),
            (
                "@tanstack/start-fn-stubs".into(),
                self.cache.join("fn-stubs.mjs"),
            ),
        ]
    }

    /// The server bundle's seam: the client's, plus the server-fn resolver
    /// and oj's handler as `@tanstack/react-start/server-entry` (so an app's
    /// own server entry wrapping it composes as under Vite).
    pub fn server_aliases(&self) -> Vec<(String, PathBuf)> {
        let mut out = self.client_aliases();
        out.push((
            "#tanstack-start-server-fn-resolver".into(),
            self.cache.join(server_fn_resolver_file(false)),
        ));
        out.push((
            "@tanstack/react-start/server-entry".into(),
            self.cache.join("server-entry.tsx"),
        ));
        out
    }

    /// The client environment's export conditions: Vite's defaults with the
    /// user's `resolve.conditions`, the `development|production` placeholder
    /// by NODE_ENV (Vite's `isProduction`): a build under `.env`
    /// `NODE_ENV=development` resolves the development condition too.
    pub fn client_conditions(&self) -> Vec<String> {
        oj_config::resolve_conditions_for(&self.config, "client", !self.is_production())
    }

    /// Vite's define plugin's `process.env.NODE_ENV` for a bundle (under
    /// `global` and `globalThis` too for the client): the app env's NODE_ENV
    /// (the shell's, else `.env`'s `development`, else production). Applied
    /// after the plugins' defines: Start's config hook defines the key from
    /// `process.env.NODE_ENV` as the hook sees it, which under Vite is the
    /// app env's already, while oj's plugin host resolves the config under
    /// production, so its value would make a development build production.
    fn node_env_defines(&self, client: bool) -> Vec<(String, String)> {
        let node_env = serde_json::Value::String(self.node_env().to_string()).to_string();
        let mut out = vec![("process.env.NODE_ENV".to_string(), node_env.clone())];
        if client {
            out.push(("global.process.env.NODE_ENV".to_string(), node_env.clone()));
            out.push(("globalThis.process.env.NODE_ENV".to_string(), node_env));
        }
        out
    }

    /// The defines of a client bundle, in application order (a later key
    /// wins): Vite's define plugin's `process.env` (an empty object, under
    /// `global` and `globalThis` too), the server-fn base Start's plugin
    /// defines, `import.meta.env`, then the config's `define`, the client
    /// environment's own and what plugin config hooks added, as Vite's
    /// define plugin layers them, and last NODE_ENV from the app env (see
    /// [`StartConfig::node_env_defines`]). No `global` alias and no banner:
    /// a chunk of `vite build` carries neither.
    pub fn client_defines(
        &self,
        env_delta: &[(String, String)],
        plugin_defines: &[(String, String)],
    ) -> Vec<(String, String)> {
        let fn_base = serde_json::Value::String(SERVER_FN_BASE.to_string()).to_string();
        let mut out = vec![
            ("process.env".to_string(), "{}".to_string()),
            ("global.process.env".to_string(), "{}".to_string()),
            ("globalThis.process.env".to_string(), "{}".to_string()),
            (
                "process.env.TSS_SERVER_FN_BASE".to_string(),
                fn_base.clone(),
            ),
            ("import.meta.env.TSS_SERVER_FN_BASE".to_string(), fn_base),
        ];
        out.extend(self.app_env.import_meta_env_defines(
            oj_env::get(),
            env_delta,
            &self.base,
            false,
        ));
        if self.command == Command::Build {
            out.push(("import.meta.hot".into(), "undefined".into()));
            // Vite's define for a bundled environment: a key the env has
            // not is `undefined`, so a branch on `import.meta.env.VITE_X`
            // the build has no value for is dead, its `import()` with it.
            out.push(("import.meta.env.*".into(), "undefined".into()));
        }
        out.extend(oj_config::config_defines(&self.config));
        out.extend(oj_config::environment_defines(&self.config, "client"));
        out.extend(plugin_defines.iter().cloned());
        out.extend(self.node_env_defines(true));
        // Later layers win, and an `import.meta.env.X` they define joins the
        // `import.meta.env` object, as Vite's define plugin folds the user's
        // env defines into the object it replaces `import.meta.env` with.
        oj_env::fold_env_keys_into_object(out)
    }

    /// The server bundle's defines: the server-fn base the framework reads,
    /// `import.meta.env` for the server, then the config's, and last NODE_ENV
    /// from the app env (see [`StartConfig::node_env_defines`]).
    pub fn server_defines(
        &self,
        env_name: &str,
        env_delta: &[(String, String)],
        plugin_defines: &[(String, String)],
    ) -> Vec<(String, String)> {
        let mut out = vec![
            (
                "process.env.TSS_SERVER_FN_BASE".to_string(),
                serde_json::Value::String(SERVER_FN_BASE.to_string()).to_string(),
            ),
            (
                "import.meta.env.TSS_SERVER_FN_BASE".to_string(),
                serde_json::Value::String(SERVER_FN_BASE.to_string()).to_string(),
            ),
            ("import.meta.hot".to_string(), "undefined".to_string()),
        ];
        out.extend(self.app_env.import_meta_env_defines(
            oj_env::get(),
            env_delta,
            &self.base,
            true,
        ));
        out.push(("import.meta.env.*".into(), "undefined".into()));
        out.extend(oj_config::config_defines(&self.config));
        out.extend(oj_config::environment_defines(&self.config, env_name));
        out.extend(plugin_defines.iter().cloned());
        out.extend(self.node_env_defines(false));
        oj_env::fold_env_keys_into_object(out)
    }

    /// The client bundle's banner: the `process` / `global` globals the
    /// framework and its dependencies read at module scope.
    pub fn client_banner(&self) -> String {
        let env = serde_json::json!({
            "NODE_ENV": self.node_env(),
            "TSS_SERVER_FN_BASE": SERVER_FN_BASE,
        });
        format!(
            "globalThis.process=globalThis.process||{{env:{env}}};globalThis.global=globalThis.global||globalThis;"
        )
    }

    /// The app's JSX settings for oj's own TS and JSX lowering.
    pub fn jsx_config(&self) -> oj_compiler::JsxConfig {
        crate::build::bundle_graph::jsx_config(&self.config)
    }

    /// rolldown's transform options as Vite's buildEnvironment passes them:
    /// `target` is `build.target` (the baseline browsers by default), which
    /// the lowering and rolldown's own passes read (a `new RegExp` of a
    /// lookbehind folds to a literal only where the target supports it, so
    /// `marked`'s `!!new RegExp("(?<=1)(?<!1)")` is `true` under Vite); the
    /// JSX transform is automatic by default, the config's runtime, import
    /// source and pragmas, `development` following NODE_ENV.
    pub fn transform_options(&self, env: &str) -> rolldown_common::BundlerTransformOptions {
        let jsx = oj_config::jsx_settings(&self.config);
        let classic = jsx.runtime.as_deref() == Some("classic");
        rolldown_common::BundlerTransformOptions {
            // The `env` environment's own `build.target`, else the top
            // level's; `false` hands rolldown no target, as Vite does.
            target: oj_config::environment_build_targets_opt(&self.config, env)
                .map(rolldown_common::Either::Right),
            jsx: Some(rolldown_common::Either::Right(
                rolldown_common::JsxOptions {
                    runtime: Some(if classic { "classic" } else { "automatic" }.to_string()),
                    development: Some(!self.is_production()),
                    import_source: if classic { None } else { jsx.import_source },
                    pragma: if classic { jsx.pragma } else { None },
                    pragma_frag: if classic { jsx.pragma_frag } else { None },
                    ..Default::default()
                },
            )),
            ..Default::default()
        }
    }

    /// The client bundle's main fields: the top-level `resolve.mainFields`
    /// (Vite's client environment takes them; the default is browser-first).
    pub fn client_main_fields(&self) -> Option<Vec<String>> {
        oj_config::resolve_main_fields(&self.config)
    }

    /// A server bundle's main fields: the ssr environment's own list, else
    /// Vite's server default. The top-level list is the client's and never
    /// applies (Vite drops it from what other environments inherit), or a
    /// package's `browser` build would land in the server bundle.
    pub fn server_main_fields(&self) -> Vec<String> {
        oj_config::ssr_resolve_main_fields(&self.config)
            .unwrap_or_else(oj_resolver::default_server_main_fields)
    }

    /// rolldown's resolver for a Start bundle: the framework seam as aliases
    /// (the app's own `resolve.alias` runs as a plugin ahead of the app's
    /// plugins, as Vite's alias plugin does), the config's extensions, and the
    /// environment's main fields and export conditions.
    pub fn resolve_options(
        &self,
        aliases: &[(String, PathBuf)],
        main_fields: Option<Vec<String>>,
        conditions: Option<Vec<String>>,
    ) -> rolldown_common::ResolveOptions {
        let alias: Vec<(String, Vec<Option<String>>)> = aliases
            .iter()
            .map(|(find, target)| {
                (
                    find.clone(),
                    vec![Some(target.to_string_lossy().into_owned())],
                )
            })
            .collect();
        let symlinks = self
            .config
            .resolve
            .as_ref()
            .and_then(|r| r.preserve_symlinks)
            .map(|preserve| !preserve);
        rolldown_common::ResolveOptions {
            alias: Some(alias),
            extensions: oj_config::resolve_extensions(&self.config),
            main_fields: main_fields.map(oj_resolver::with_main_fallback),
            condition_names: conditions.map(oj_resolver::rolldown_conditions),
            symlinks,
            extension_alias: Some(oj_resolver::default_extension_alias()),
            ..Default::default()
        }
    }
}

/// Writes `<cache>/server-fn-resolver.mjs`, the module behind
/// `#tanstack-start-server-fn-resolver`: every server function under `src/`
/// (the ids the client stubs call) mapped to the handler export the server
/// rewrite adds. Each module loads on first call through a literal relative
/// `import()`, which the dev module host resolves and the server bundle
/// bundles, as Start's own build resolver does (`importer`, memoizing the
/// loaded module): a static import would evaluate every `*.functions.ts`
/// inside the framework's import of the resolver, a cycle back through
/// `@tanstack/react-start` that can run one before its middleware
/// initializes. In dev (`dev`) each function also answers to Start's own Vite
/// dev id; a build maps oj's ids only, as a Vite build knows only its build
/// ids. Each writes its own file (`server_fn_resolver_file`), so a build run
/// beside a dev server never swaps the dev resolver out. How many functions
/// it maps.
pub(crate) fn write_server_fn_resolver(
    root: &Path,
    cache: &Path,
    dev: bool,
) -> std::io::Result<usize> {
    let mut files = Vec::new();
    let mut stack = vec![root.join("src")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                // Start's compiler takes `.[cm]?[tj]sx?` (its
                // TRANSFORM_ID_REGEX): a server function in a .js, .jsx or
                // .mts module has an entry too.
                .is_some_and(code::is_script_ext)
            {
                files.push(path);
            }
        }
    }
    files.sort();
    // The entries by id, as Start's resolver module lists them
    // (server-fn-resolver-module.ts `getResolverManifestEntries` sorts
    // `serverFnsById` by key): the chunk's text, and the order the server
    // bundle meets the provider modules in, are Vite's.
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut count = 0;
    let app_modules = oj_compiler::server_fns::FsModules::new(root);
    for path in &files {
        let Ok(code) = std::fs::read_to_string(path) else {
            continue;
        };
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        // Start's `serverFnsById` merges what the client and the ssr
        // compiles each found (the two caller environments, whose candidate
        // walks differ), so the manifest lists the union.
        let mut fns = oj_compiler::server_fns::find_server_fns_for(
            &code,
            &rel,
            &app_modules,
            oj_compiler::server_fns::Env::Client,
        );
        for f in oj_compiler::server_fns::find_server_fns_for(
            &code,
            &rel,
            &app_modules,
            oj_compiler::server_fns::Env::Server,
        ) {
            if !fns.iter().any(|known| known.handler == f.handler) {
                fns.push(f);
            }
        }
        if fns.is_empty() {
            continue;
        }
        // One importer per file, shared by the file's functions: a dynamic
        // import of it, as Start's resolver module writes one per entry
        // (`importer: () => import(...)`), so a file that failed to resolve
        // is retried on the next call while the engine keeps a module that
        // threw while evaluating (Vite's does too).
        // A build's resolver imports the provider module (`?tss-serverfn-split`,
        // the handlers alone), as Start's does; dev's imports the module.
        // A build's resolver is served as Start's virtual module, so its
        // imports are absolute, as Start's own resolver writes them.
        let spec = if dev {
            server_fn_module(cache, path)
        } else {
            json(&format!("{}?tss-serverfn-split", path.display()))
        };
        let importer = format!("() => import({spec})");
        // In dev each function answers to oj's id and to the one Start's
        // plugin gives it in Vite dev, which a file imported outside oj's
        // bundles calls under (a browser `import("/src/x.functions.ts")`).
        for f in fns {
            // The handler sibling's name: `<name>_createServerFn_handler`,
            // versioned (`_1`) for a name declared twice in one module.
            let handler = json(&f.handler);
            let mut ids = vec![oj_compiler::server_fns::handler_id(&rel, &f.handler)];
            if dev {
                ids.push(oj_compiler::server_fns::vite_dev_server_fn_id(
                    &rel, &f.name,
                ));
            }
            for id in ids {
                entries.push((
                    id.clone(),
                    format!(
                        "  {}: {{ functionName: {handler}, importer: {importer} }},\n",
                        json(&id),
                    ),
                ));
            }
            count += 1;
        }
    }
    entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    let manifest: String = entries.into_iter().map(|(_, line)| line).collect();
    // Start's resolver module (server-fn-resolver-module.ts), statement for
    // statement: the manifest and the lookup with its errors, so a bundle
    // renders the same chunk text as Vite's. The manifest is Start's plain
    // object: an id like `constructor` reaches an `Object.prototype` member,
    // whose `.importer` is not a function, so the lookup throws before
    // anything runs, the 500 Vite's server answers (a null prototype would
    // name it an unknown id, one line Vite's chunk has not). Start's
    // client-reference check on `access` is left out as Start leaves it out
    // when SSR provides the functions (`includeClientReferencedCheck:
    // !ssrIsProvider`), which React Start always does; the parameter stays,
    // as in Start's signature.
    // Start's build resolver memoizes a function's module from
    // start-plugin-core 1.171.4x on (its Vite plugin passes
    // `memoizeModules: true` for a build; the template wrote
    // `module ?? (await importer())` before the option), so the build's form
    // is the installed template's. The dev resolver imports the module on
    // every call: a function's module reloads under an edit that leaves the
    // manifest as it is, and a memoized reference would serve the old one
    // (Start's dev server runs a validator module in the resolver's place,
    // memoizing nothing).
    let (memoize, template) = start_resolver_memoizes(root);
    let resolve_module = if memoize && !dev {
        "serverFnInfo.module ??= await serverFnInfo.importer()"
    } else {
        "serverFnInfo.module ?? (await serverFnInfo.importer())"
    };
    let out = format!(
        "// Generated by oj. Maps server-function ids to their handlers.\nconst manifest = {{\n{manifest}}};\n\
         export async function getServerFnById(id, access) {{\n  \
         const serverFnInfo = manifest[id];\n  \
         if (!serverFnInfo) throw new Error(\"Server function info not found for \" + id);\n  \
         const fnModule = {resolve_module};\n  \
         if (!fnModule) throw new Error(\"Server function module not resolved for \" + id);\n  \
         const action = fnModule[serverFnInfo.functionName];\n  \
         if (!action) throw new Error(\"Server function module export not resolved for serverFn ID: \" + id);\n  \
         return action;\n}}\n"
    );
    std::fs::write(cache.join(server_fn_resolver_file(dev)), out)?;
    // The modules the scan read to answer (a builder's module, the modules
    // re-exporting it): an edit to one may change which calls are server
    // functions in a file that was not edited.
    let mut reads = app_modules.reads();
    // The template read for the resolver's form: a Start upgrade that
    // changes it regenerates the resolver.
    if let Some(template) = template {
        reads.push(crate::build::root_relative(
            root,
            &template.to_string_lossy(),
        ));
    }
    reads.sort();
    let mut asked: Vec<String> = app_modules
        .asked()
        .into_iter()
        .map(|base| format!("{SERVER_FN_ASKED}{base}"))
        .collect();
    asked.sort();
    reads.extend(asked);
    let mut unresolved: Vec<String> = app_modules
        .unresolved()
        .into_iter()
        .map(|(from, specifier)| format!("{SERVER_FN_UNRESOLVED}{from}\t{specifier}"))
        .collect();
    unresolved.sort();
    reads.extend(unresolved);
    std::fs::write(cache.join(server_fn_reads_file(dev)), reads.join("\n"))?;
    Ok(count)
}

/// What a line of the reads file starts with when it names a relative import
/// the scan asked for, app-relative as written (no extension added).
pub(crate) const SERVER_FN_ASKED: &str = "?";

/// What a line of the reads file starts with when it names an import that
/// is not relative and that nothing answered: the importer, a tab, the
/// specifier.
pub(crate) const SERVER_FN_UNRESOLVED: &str = "!";

/// Beside the resolver, the app-relative paths of the modules its scan read
/// for an imported builder or factory, one per line; then, each after
/// [`SERVER_FN_ASKED`], the relative imports it asked for, which another
/// file may come to answer (a file created where there was none, or one
/// with an extension tried earlier); then, each after
/// [`SERVER_FN_UNRESOLVED`], the other imports nothing answered.
pub(crate) fn server_fn_reads_file(dev: bool) -> &'static str {
    if dev {
        "server-fn-resolver.reads"
    } else {
        "server-fn-resolver.build.reads"
    }
}

/// The resolver's file in the Start cache: dev's, or the build's.
/// The server-fn-resolver-module template of the start-plugin-core the
/// app's `@tanstack/react-start` runs: resolved from react-start's own
/// directory as Node resolves its import (its real directory under pnpm,
/// whose siblings are its dependencies, then up), else a hoisted copy from
/// the root up. None with no Start installed.
///
/// The file is named under the root when a path there reaches it (one from
/// a package directory under the root, or through a `node_modules` that is
/// a link): the resolver's cache is keyed on the file's spelling, and a
/// `node_modules` that is a symlink to a directory outside the root gave
/// the file two (its real path, and the root-relative one the generation
/// recorded), so a boot asked the cache for one key and left its entry
/// under another.
pub(crate) fn start_resolver_template(root: &Path) -> Option<PathBuf> {
    const TEMPLATE: &str = "dist/esm/start-compiler/server-fn-resolver-module.js";
    let plugin = |dir: &Path| dir.join("node_modules/@tanstack/start-plugin-core");
    let react_start_link = root
        .ancestors()
        .map(|dir| dir.join("node_modules/@tanstack/react-start"))
        .find(|dir| dir.join("package.json").is_file());
    let react_start = react_start_link
        .clone()
        .map(|dir| dir.canonicalize().unwrap_or(dir));
    let from_react_start = react_start
        .iter()
        .flat_map(|dir| dir.ancestors().map(plugin).collect::<Vec<_>>());
    let hoisted = root.ancestors().map(plugin);
    let found = from_react_start
        .chain(hoisted)
        .map(|plugin| plugin.join(TEMPLATE))
        .find(|file| file.is_file())?;
    if found.starts_with(root) {
        return Some(found);
    }
    // A file whose real path is not to be had is kept as found: two such
    // files would otherwise compare equal.
    let Ok(real) = found.canonicalize() else {
        return Some(found);
    };
    // The file spelled through the link itself when it lies under the
    // directory `node_modules` links to: pnpm's copy is in the store's
    // `.pnpm/<package>/node_modules/`, which no walk from a package
    // directory under the root reaches.
    let node_modules = root.join("node_modules");
    let through_link = node_modules.canonicalize().ok().and_then(|real_dir| {
        let rest = found.strip_prefix(&real_dir).ok()?;
        Some(node_modules.join(rest))
    });
    let under_root = react_start_link
        .iter()
        .flat_map(|dir| dir.ancestors().map(plugin).collect::<Vec<_>>())
        .chain(std::iter::once(plugin(root)))
        .filter(|plugin| plugin.starts_with(root))
        .map(|plugin| plugin.join(TEMPLATE))
        .chain(through_link)
        .find(|file| file.is_file() && file.canonicalize().ok().as_deref() == Some(real.as_path()));
    Some(under_root.unwrap_or(found))
}

/// Whether the app's Start resolves a server function's module with
/// `serverFnInfo.module ??= await serverFnInfo.importer()` (start-plugin-core's
/// server-fn-resolver-module template under `memoizeModules`, which its
/// Vite plugin always sets), read off the installed template
/// ([`start_resolver_template`]), with the template read for the resolver's
/// cache key. No template (a Start older than the option, or none
/// installed) is the plain form.
fn start_resolver_memoizes(root: &Path) -> (bool, Option<PathBuf>) {
    let template = start_resolver_template(root);
    let memoize = template
        .as_deref()
        .and_then(|file| std::fs::read_to_string(file).ok())
        .is_some_and(|text| text.contains("memoizeModules"));
    (memoize, template)
}

pub(crate) fn server_fn_resolver_file(dev: bool) -> &'static str {
    if dev {
        "server-fn-resolver.mjs"
    } else {
        "server-fn-resolver.build.mjs"
    }
}

/// The specifier the resolver in `cache` imports the module at `path`
/// under, quoted as it is written there.
pub(crate) fn server_fn_module(cache: &Path, path: &Path) -> String {
    json(&oj_compiler::glob::relative_import(cache, path))
}

fn json(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

/// The framework's server-function URL prefix (`TSS_SERVER_FN_BASE`).
pub(crate) const SERVER_FN_BASE: &str = "/_serverFn/";

/// The client's route tree generate.mjs writes in the cache dir (see
/// [`route_tree::ClientRouteTree`]).
pub(crate) const CLIENT_ROUTE_TREE: &str = "route-tree.client.js";

/// The routes manifest generate.mjs writes beside it: what Start's generator
/// plugins leave on `globalThis` for its build plugins (the start-manifest
/// plugin's `TSS_ROUTES_MANIFEST`, the prerender's `TSS_PRERENDABLE_PATHS`),
/// which a build's plugin host sets from the file.
pub(crate) const ROUTES_MANIFEST: &str = "routes-manifest.json";

/// What the route generator said about the app's routes, while no
/// generation of this dev server has made a tree of them: the client bundle
/// fails with it (see `DevBundler::bundle_async`). Held by the dev server,
/// not in the cache directory, which an `oj build` of the same app shares.
pub(crate) type RouteTreeRefusal = std::sync::Arc<std::sync::Mutex<Option<String>>>;

/// Start's extension ladder for its entries (start-plugin-core's
/// resolve-entries.ts: exsolve with these extensions in this order, no
/// directory index), so a bare `router` is `router.ts` before `router.tsx`.
pub(crate) const START_ENTRY_EXTS: [&str; 6] = [".ts", ".js", ".mts", ".mjs", ".tsx", ".jsx"];

/// Start's router and start entries for one app, as its Vite plugin
/// resolved them (planning.ts `resolveStartEntryPlan`: `router.entry` and
/// `start.entry` under `srcDirectory`, through the extension ladder). oj
/// never runs `tanstack-start-core:config`, but its answer reaches oj
/// through config extraction: the resolved `resolve.alias` carries
/// `#tanstack-router-entry` and `#tanstack-start-entry` as Start aliased
/// them. Without an extraction (a static config read, a test), the
/// `src/`-rooted ladder stands in, with the package.json `imports` mapping
/// oj's retired node loader honored still winning over it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartEntries {
    /// `#tanstack-router-entry`: Start requires one, so a miss is the
    /// conventional `src/router.tsx` (reported against that path).
    pub router: PathBuf,
    /// `#tanstack-start-entry` when the app has one; `None` means the
    /// framework's default entry (`export const startInstance = undefined`,
    /// which oj's stub reproduces).
    pub start: Option<PathBuf>,
}

impl StartEntries {
    pub fn resolve(config: &oj_config::OjConfig, root: &Path) -> Self {
        let router = start_alias_file(config, root, "#tanstack-router-entry")
            .unwrap_or_else(|| router_entry(root));
        // An alias target under node_modules is the framework's default:
        // the ladder still runs after it, for a dev server whose cached
        // extraction predates the app's `start.*` (Vite picks the file up
        // on its restart; oj restarts on the flip and must see it).
        let start = start_alias_file(config, root, "#tanstack-start-entry")
            .filter(|p| !under_node_modules(p))
            .or_else(|| crate::start_host::app_start_entry(root));
        StartEntries { router, start }
    }
}

/// The file an entry alias of the extracted config names (`find`:
/// `#tanstack-router-entry`, `#tanstack-start-entry`,
/// `virtual:tanstack-start-client-entry`, ...), when it exists: Start
/// aliases its entries to absolute paths (normalizePath), and a relative
/// one is read against the root. A `?query` is dropped.
pub(crate) fn start_alias_file(
    config: &oj_config::OjConfig,
    root: &Path,
    find: &str,
) -> Option<PathBuf> {
    let target = oj_config::resolve_alias(config, "client")
        .into_iter()
        .find(|(alias, _)| alias == find)
        .map(|(_, replacement)| replacement)?;
    let target = target.split('?').next().unwrap_or(&target);
    if target.is_empty() {
        return None;
    }
    let path = PathBuf::from(target);
    let path = if path.is_absolute() {
        path
    } else {
        root.join(path)
    };
    path.is_file().then_some(path)
}

fn under_node_modules(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == "node_modules")
}

/// `environments.<env_name>.build.<field>` as a string.
fn environment_build_str(
    config: &oj_config::OjConfig,
    env_name: &str,
    field: &str,
) -> Option<String> {
    config
        .environments
        .as_ref()
        .and_then(|e| e.get(env_name))
        .and_then(|e| e.get("build"))
        .and_then(|b| b.get(field))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// `build.minify` of the `env_name` environment as the config states it
/// (`environments.<name>.build.minify`: the resolved value when the config
/// came through extraction, else the user's own; a top-level `build.minify`
/// the user set reaches every environment, as Vite's resolveConfig merges
/// it in): on or off, and the minifier it names. `None` when neither names
/// one, so the caller applies the environment's Vite default (`'oxc'` for
/// the client, `false` for a server).
pub(crate) fn environment_minify_setting(
    config: &oj_config::OjConfig,
    env_name: &str,
) -> Option<(bool, oj_config::Minifier)> {
    let own = config
        .environments
        .as_ref()
        .and_then(|e| e.get(env_name))
        .and_then(|e| e.get("build"))
        .and_then(|b| b.get("minify"))
        .and_then(|v| match v {
            serde_json::Value::Bool(b) => Some(oj_config::BoolOrString::Bool(*b)),
            serde_json::Value::String(s) => Some(oj_config::BoolOrString::Str(s.clone())),
            _ => None,
        });
    let value = own.or_else(|| config.build.as_ref().and_then(|b| b.minify.clone()))?;
    Some(match value {
        oj_config::BoolOrString::Bool(false) => (false, oj_config::Minifier::Off),
        oj_config::BoolOrString::Str(s) if s == "false" => (false, oj_config::Minifier::Off),
        oj_config::BoolOrString::Str(s) if s == "esbuild" => (true, oj_config::Minifier::Esbuild),
        _ => (true, oj_config::Minifier::Oxc),
    })
}

/// `build.sourcemap` of the `env_name` environment: its own
/// (`environments.<name>.build.sourcemap`, the resolved value when the
/// config came through extraction), else the top-level `build.sourcemap`
/// when the user set one (Vite's resolveConfig merges it into every
/// environment); `None` when neither sets it.
pub(crate) fn environment_sourcemap_setting(
    config: &oj_config::OjConfig,
    env_name: &str,
) -> Option<oj_config::Sourcemap> {
    oj_config::environment_build_sourcemap(config, env_name).or_else(|| {
        config
            .build
            .as_ref()
            .and_then(|b| b.sourcemap.as_ref())
            .is_some()
            .then(|| oj_config::build_sourcemap(config))
    })
}

/// `build.assetsDir` of the `env_name` environment: its own before the top
/// level's (as Vite resolves an environment's build options), normalized as
/// `oj_config::build_assets_dir` normalizes the top level's.
pub(crate) fn environment_assets_dir(config: &oj_config::OjConfig, env_name: &str) -> String {
    match environment_build_str(config, env_name, "assetsDir") {
        Some(raw) => raw
            .replace('\\', "/")
            .trim_start_matches("./")
            .trim_matches('/')
            .to_string(),
        None => oj_config::build_assets_dir(config),
    }
}

/// The router entry for `root` with no extracted alias: package.json
/// `imports["#tanstack-router-entry"]` when it names an existing file, else
/// `src/router.*` through Start's extension ladder, else `src/router.tsx`
/// (so the miss is reported against the conventional path).
pub(crate) fn router_entry(root: &Path) -> PathBuf {
    let declared = std::fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| {
            v.get("imports")?
                .get("#tanstack-router-entry")?
                .as_str()
                .map(String::from)
        })
        .map(|target| root.join(target))
        .filter(|p| p.is_file());
    if let Some(p) = declared {
        return p;
    }
    for ext in START_ENTRY_EXTS {
        let p = root.join(format!("src/router{ext}"));
        if p.is_file() {
            return p;
        }
    }
    root.join("src/router.tsx")
}

/// Vite's `base`: `""` and `./` are relative, anything else an absolute
/// prefix with both slashes.
pub(crate) fn normalize_base(base: Option<&str>) -> String {
    match base.unwrap_or("/") {
        "" | "./" => "./".to_string(),
        "/" => "/".to_string(),
        b => format!("/{}/", b.trim_matches('/')),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_router_entry_prefers_the_declared_import_then_the_extension_ladder() {
        let dir = tempfile_dir();
        let root = dir.as_path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        assert_eq!(
            router_entry(root),
            root.join("src/router.tsx"),
            "the default"
        );
        std::fs::write(root.join("src/router.tsx"), "").unwrap();
        assert_eq!(router_entry(root), root.join("src/router.tsx"));
        // Start's ladder (resolve-entries.ts) tries `.ts` before `.tsx`.
        std::fs::write(root.join("src/router.ts"), "").unwrap();
        assert_eq!(router_entry(root), root.join("src/router.ts"), "ts first");
        std::fs::write(root.join("src/router.js"), "").unwrap();
        assert_eq!(
            router_entry(root),
            root.join("src/router.ts"),
            "ts before js"
        );
        std::fs::remove_file(root.join("src/router.ts")).unwrap();
        assert_eq!(
            router_entry(root),
            root.join("src/router.js"),
            "js before tsx"
        );
        std::fs::remove_file(root.join("src/router.js")).unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/routes.ts"), "").unwrap();
        std::fs::write(
            root.join("package.json"),
            r##"{ "imports": { "#tanstack-router-entry": "./app/routes.ts" } }"##,
        )
        .unwrap();
        assert_eq!(router_entry(root), root.join("./app/routes.ts"));
        std::fs::write(
            root.join("package.json"),
            r##"{ "imports": { "#tanstack-router-entry": "./app/missing.ts" } }"##,
        )
        .unwrap();
        assert_eq!(
            router_entry(root),
            root.join("src/router.tsx"),
            "a declared file that is not there falls back"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    // Start resolves `router.entry` and `start.entry` under `srcDirectory`
    // and publishes the files as `resolve.alias` entries; the extracted
    // config carries them, so an app with `srcDirectory: "app"` (or a
    // configured entry name) bundles the file Start would, and the route
    // tree footer imports `getRouter` from it. Without the aliases the
    // `src/` ladder stands in.
    #[test]
    fn start_entries_come_from_the_extracted_aliases_then_the_ladder() {
        let dir = tempfile_dir();
        let root = dir.as_path();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(
            root.join("node_modules/@tanstack/react-start/dist/plugin/default-entry"),
        )
        .unwrap();
        std::fs::write(root.join("app/router.tsx"), "").unwrap();
        std::fs::write(root.join("app/start.ts"), "").unwrap();
        std::fs::write(root.join("src/router.ts"), "").unwrap();
        let default_start =
            root.join("node_modules/@tanstack/react-start/dist/plugin/default-entry/start.ts");
        std::fs::write(&default_start, "").unwrap();
        let cfg = |alias: serde_json::Value| -> oj_config::OjConfig {
            serde_json::from_value(serde_json::json!({ "resolve": { "alias": alias } })).unwrap()
        };

        let none = oj_config::OjConfig::default();
        assert_eq!(
            StartEntries::resolve(&none, root),
            StartEntries {
                router: root.join("src/router.ts"),
                start: None,
            },
            "no alias: the src ladder, and no start entry"
        );

        let aliased = cfg(serde_json::json!({
            "#tanstack-router-entry": root.join("app/router.tsx").to_string_lossy(),
            "#tanstack-start-entry": root.join("app/start.ts").to_string_lossy(),
        }));
        assert_eq!(
            StartEntries::resolve(&aliased, root),
            StartEntries {
                router: root.join("app/router.tsx"),
                start: Some(root.join("app/start.ts")),
            },
            "the aliases name Start's files"
        );

        // Start's default start entry lives in the package: the app has none.
        let default_entry = cfg(serde_json::json!({
            "#tanstack-router-entry": "app/router.tsx",
            "#tanstack-start-entry": default_start.to_string_lossy(),
        }));
        assert_eq!(
            StartEntries::resolve(&default_entry, root),
            StartEntries {
                router: root.join("app/router.tsx"),
                start: None,
            },
            "a root-relative alias resolves; the package default means no app entry"
        );

        // An alias naming a file that is gone falls back to the ladder.
        let stale = cfg(
            serde_json::json!({ "#tanstack-router-entry": root.join("app/gone.tsx").to_string_lossy() }),
        );
        assert_eq!(
            StartEntries::resolve(&stale, root).router,
            root.join("src/router.ts")
        );
        assert_eq!(
            start_alias_file(&aliased, root, "virtual:tanstack-start-client-entry"),
            None,
            "an alias the config has not"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_client_environment_reads_its_own_build_options_before_the_top_level() {
        let from = |json: &str| -> oj_config::OjConfig { serde_json::from_str(json).unwrap() };
        let root = Path::new("/app");
        let dist = Path::new("/app/dist");
        let start = |config: oj_config::OjConfig| StartConfig {
            config,
            ..dev::tests::start_at(root)
        };
        let plain = start(from("{}"));
        assert_eq!(
            plain.client_out_dir(dist),
            PathBuf::from("/app/dist/client")
        );
        assert!(plain.client_copies_public_dir());
        assert_eq!(plain.assets_dir("client"), "assets");
        assert_eq!(
            plain.assets_path("client", "[name]-[hash].js"),
            "assets/[name]-[hash].js"
        );

        let custom = start(from(
            r#"{ "build": { "assetsDir": "./static/", "copyPublicDir": false, "outDir": "out" },
                 "environments": { "client": { "build": { "outDir": "public/app", "assetsDir": "" } },
                                   "ssr": { "build": { "copyPublicDir": true } } } }"#,
        ));
        assert_eq!(
            custom.client_out_dir(Path::new("/app/out")),
            PathBuf::from("/app/public/app"),
            "environments.client.build.outDir wins over <outDir>/client"
        );
        assert!(!custom.client_copies_public_dir());
        assert_eq!(
            custom.assets_dir("client"),
            "",
            "the environment's own assetsDir, empty: the outDir root"
        );
        assert_eq!(
            custom.assets_path("client", "[name]-[hash].js"),
            "[name]-[hash].js"
        );
        assert_eq!(
            custom.assets_dir("ssr"),
            "static",
            "the top level's, normalized"
        );

        let env_copy = start(from(
            r#"{ "build": { "copyPublicDir": false }, "environments": { "client": { "build": { "copyPublicDir": true } } } }"#,
        ));
        assert!(
            env_copy.client_copies_public_dir(),
            "the environment's own copyPublicDir wins"
        );
    }

    /// Start's resolver module lists its entries by id
    /// (`getResolverManifestEntries` sorts `serverFnsById` by key), not by
    /// the file or the order within it, so the chunk's text and the order
    /// the server bundle meets the provider modules in are Vite's.
    #[test]
    fn the_server_fn_resolver_lists_its_entries_by_id() {
        let root = tempfile_dir();
        let cache = root.join(".oj-cache/v1/start");
        std::fs::create_dir_all(root.join("src/a")).unwrap();
        std::fs::create_dir_all(root.join("src/b")).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let module = |names: &[&str]| {
            let mut s = String::from("import { createServerFn } from \"@tanstack/react-start\";\n");
            for n in names {
                s.push_str(&format!(
                    "export const {n} = createServerFn().handler(async () => 1);\n"
                ));
            }
            s
        };
        std::fs::write(
            root.join("src/a/one.ts"),
            module(&["alpha", "beta", "gamma"]),
        )
        .unwrap();
        std::fs::write(root.join("src/b/two.ts"), module(&["delta", "epsilon"])).unwrap();
        assert_eq!(write_server_fn_resolver(&root, &cache, false).unwrap(), 5);
        let out = std::fs::read_to_string(cache.join(server_fn_resolver_file(false))).unwrap();
        let listed: Vec<&str> = out
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix('"'))
            .map(|rest| rest.split('"').next().unwrap())
            .collect();
        let mut by_id: Vec<String> = [
            ("src/a/one.ts", "alpha"),
            ("src/a/one.ts", "beta"),
            ("src/a/one.ts", "gamma"),
            ("src/b/two.ts", "delta"),
            ("src/b/two.ts", "epsilon"),
        ]
        .iter()
        .map(|(file, name)| {
            oj_compiler::server_fns::handler_id(file, &format!("{name}_createServerFn_handler"))
        })
        .collect();
        let by_file = by_id.clone();
        by_id.sort();
        assert_ne!(
            by_id, by_file,
            "the fixture's ids must not already be in file order"
        );
        assert_eq!(listed, by_id, "{out}");
    }

    /// Start's resolver memoizes a function's module from the start-plugin-core
    /// whose template takes `memoizeModules` (its Vite plugin always passes
    /// it); before that template, it reads the module through `??` alone.
    /// oj writes the installed template's form, prefers the copy react-start
    /// nests, and keys the resolver's cache on the template.
    #[test]
    fn the_server_fn_resolver_memoizes_a_functions_module_as_the_apps_start_does() {
        let root = tempfile_dir();
        let cache = root.join(".oj-cache/v1/start");
        std::fs::create_dir_all(root.join("src/server")).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            root.join("src/server/data.ts"),
            "import { createServerFn } from \"@tanstack/react-start\";\nexport const getA = createServerFn().handler(async () => 1);\n",
        )
        .unwrap();
        let template = "dist/esm/start-compiler/server-fn-resolver-module.js";
        let nested = root
            .join("node_modules/@tanstack/react-start/node_modules/@tanstack/start-plugin-core");
        let hoisted = root.join("node_modules/@tanstack/start-plugin-core");
        let memoized = "const resolveModule = opts.memoizeModules ? \"serverFnInfo.module ??= await serverFnInfo.importer()\" : \"serverFnInfo.module ?? (await serverFnInfo.importer())\";\n";
        let plain = "const fnModule = serverFnInfo.module ?? (await serverFnInfo.importer());\n";
        let resolver =
            |cache: &Path| std::fs::read_to_string(cache.join("server-fn-resolver.mjs")).unwrap();
        let reads = |cache: &Path| {
            std::fs::read_to_string(cache.join(server_fn_reads_file(true))).unwrap_or_default()
        };

        // No Start installed: the plain form, and no template to key on.
        write_server_fn_resolver(&root, &cache, true).unwrap();
        assert!(resolver(&cache)
            .contains("const fnModule = serverFnInfo.module ?? (await serverFnInfo.importer());"));
        assert!(
            !reads(&cache).contains("start-plugin-core"),
            "{}",
            reads(&cache)
        );

        // A hoisted start-plugin-core with the option: the build resolver
        // memoizes; the dev one, which Start never memoizes, imports on
        // every call still.
        std::fs::create_dir_all(hoisted.join(template).parent().unwrap()).unwrap();
        std::fs::write(hoisted.join(template), memoized).unwrap();
        write_server_fn_resolver(&root, &cache, false).unwrap();
        let built = std::fs::read_to_string(cache.join("server-fn-resolver.build.mjs")).unwrap();
        assert!(
            built.contains(
                "const fnModule = serverFnInfo.module ??= await serverFnInfo.importer();"
            ),
            "{built}"
        );
        write_server_fn_resolver(&root, &cache, true).unwrap();
        assert!(
            resolver(&cache).contains(
                "const fnModule = serverFnInfo.module ?? (await serverFnInfo.importer());"
            ),
            "{}",
            resolver(&cache)
        );
        assert!(reads(&cache).contains("node_modules/@tanstack/start-plugin-core/dist/esm/start-compiler/server-fn-resolver-module.js"), "{}", reads(&cache));

        // The copy react-start nests wins, whatever the hoisted one says
        // (react-start resolved by its package.json, as Node resolves it):
        // a plain template there, the build resolver is plain.
        std::fs::create_dir_all(nested.join(template).parent().unwrap()).unwrap();
        std::fs::write(
            root.join("node_modules/@tanstack/react-start/package.json"),
            "{}",
        )
        .unwrap();
        std::fs::write(nested.join(template), plain).unwrap();
        write_server_fn_resolver(&root, &cache, false).unwrap();
        let built = std::fs::read_to_string(cache.join("server-fn-resolver.build.mjs")).unwrap();
        assert!(
            built.contains(
                "const fnModule = serverFnInfo.module ?? (await serverFnInfo.importer());"
            ),
            "{built}"
        );
        write_server_fn_resolver(&root, &cache, true).unwrap();
        assert!(
            reads(&cache).contains(
                "node_modules/@tanstack/react-start/node_modules/@tanstack/start-plugin-core/"
            ),
            "{}",
            reads(&cache)
        );
        // The build resolver takes the same form.
        std::fs::write(nested.join(template), memoized).unwrap();
        write_server_fn_resolver(&root, &cache, false).unwrap();
        let built = std::fs::read_to_string(cache.join("server-fn-resolver.build.mjs")).unwrap();
        assert!(
            built.contains("serverFnInfo.module ??= await serverFnInfo.importer()"),
            "{built}"
        );
        // pnpm's layout: react-start is a link into the store, and its
        // start-plugin-core sits beside it there, not under it.
        #[cfg(unix)]
        {
            std::fs::remove_dir_all(root.join("node_modules")).unwrap();
            let store = root.join("store/react-start@1/node_modules/@tanstack");
            std::fs::create_dir_all(store.join("react-start")).unwrap();
            std::fs::write(store.join("react-start/package.json"), "{}").unwrap();
            std::fs::create_dir_all(
                store
                    .join("start-plugin-core")
                    .join(template)
                    .parent()
                    .unwrap(),
            )
            .unwrap();
            std::fs::write(store.join("start-plugin-core").join(template), memoized).unwrap();
            std::fs::create_dir_all(root.join("node_modules/@tanstack")).unwrap();
            std::os::unix::fs::symlink(
                store.join("react-start"),
                root.join("node_modules/@tanstack/react-start"),
            )
            .unwrap();
            assert_eq!(
                start_resolver_template(&root).and_then(|f| f.canonicalize().ok()),
                store
                    .join("start-plugin-core")
                    .join(template)
                    .canonicalize()
                    .ok()
            );
            write_server_fn_resolver(&root, &cache, false).unwrap();
            let built =
                std::fs::read_to_string(cache.join("server-fn-resolver.build.mjs")).unwrap();
            assert!(built.contains("??= await"), "{built}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_server_fn_resolver_maps_every_id_to_its_handler() {
        let root = tempfile_dir();
        let cache = root.join(".oj-cache/v1/start");
        std::fs::create_dir_all(root.join("src/server")).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            root.join("src/server/data.ts"),
            "import { createServerFn } from \"@tanstack/react-start\";\nexport const getA = createServerFn().handler(async () => 1);\nexport const getB = createServerFn({ method: \"POST\" }).handler(async () => 2);\n",
        )
        .unwrap();
        std::fs::write(root.join("src/plain.tsx"), "export const x = 1;\n").unwrap();
        // Start's compiler takes `.[cm]?[tj]sx?`: a .jsx server function has
        // an entry; a file of another kind never does. And only the factory
        // imported from Start's package is one (the compiler looks it up by
        // import source): a bare `createServerFn` is some other function.
        std::fs::write(
            root.join("src/server/legacy.jsx"),
            "import { createServerFn } from \"@tanstack/react-start\";\nexport const getC = createServerFn().handler(() => 3);\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/server/bare.ts"),
            "export const getD = createServerFn().handler(() => 4);\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/server/notes.md"),
            "createServerFn().handler(() => 4)\n",
        )
        .unwrap();
        assert_eq!(write_server_fn_resolver(&root, &cache, true).unwrap(), 3);
        let out = std::fs::read_to_string(cache.join("server-fn-resolver.mjs")).unwrap();
        // Loaded on the first call, never imported statically: a static import
        // runs the module inside the framework's import of the resolver.
        assert!(!out.contains("import *"), "{out}");
        // Each entry imports its file on the call, as Start's resolver does:
        // a load that failed to resolve is retried.
        assert!(
            out.contains("importer: () => import(\"../../../src/server/data.ts\")"),
            "{out}"
        );
        assert!(
            out.contains("src/server/legacy.jsx") && out.contains("getC_createServerFn_handler"),
            "{out}"
        );
        // Under oj's id and Start's Vite dev id alike.
        for id in [
            oj_compiler::server_fns::server_fn_id("src/server/data.ts", "getB"),
            oj_compiler::server_fns::vite_dev_server_fn_id("src/server/data.ts", "getB"),
        ] {
            assert!(
                out.contains(&format!(
                    "\"{id}\": {{ functionName: \"getB_createServerFn_handler\", importer: () => import(\"../../../src/server/data.ts\") }},"
                )),
                "{out}"
            );
        }
        // Start's resolver, statement for statement: the plain manifest
        // object (no null prototype: Vite's chunk has none), its lookup and
        // each step's error.
        assert!(out.contains("const manifest = {\n  \""), "{out}");
        assert!(out.contains("const serverFnInfo = manifest[id];"), "{out}");
        assert!(
            out.contains(
                "const fnModule = serverFnInfo.module ?? (await serverFnInfo.importer());"
            ),
            "{out}"
        );
        for error in [
            "if (!serverFnInfo) throw new Error(\"Server function info not found for \" + id);",
            "if (!fnModule) throw new Error(\"Server function module not resolved for \" + id);",
            "if (!action) throw new Error(\"Server function module export not resolved for serverFn ID: \" + id);",
        ] {
            assert!(out.contains(error), "{error}\n{out}");
        }
        assert!(!out.contains("notes.md") && !out.contains("plain"), "{out}");
        assert!(out.contains("export async function getServerFnById(id, access)"));
        // A build maps oj's ids only: a Vite build knows no dev id.
        // Into its own file: the dev resolver stays as it was.
        assert_eq!(write_server_fn_resolver(&root, &cache, false).unwrap(), 3);
        let dev_out = std::fs::read_to_string(cache.join("server-fn-resolver.mjs")).unwrap();
        assert_eq!(dev_out, out);
        let out = std::fs::read_to_string(cache.join("server-fn-resolver.build.mjs")).unwrap();
        let id = oj_compiler::server_fns::server_fn_id("src/server/data.ts", "getB");
        assert!(out.contains(&format!("\"{id}\": ")), "{out}");
        let dev_id = oj_compiler::server_fns::vite_dev_server_fn_id("src/server/data.ts", "getB");
        assert!(!out.contains(&dev_id), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bases_normalize_like_vite() {
        assert_eq!(normalize_base(None), "/");
        assert_eq!(normalize_base(Some("")), "./");
        assert_eq!(normalize_base(Some("./")), "./");
        assert_eq!(normalize_base(Some("app")), "/app/");
        assert_eq!(normalize_base(Some("/app/")), "/app/");
    }

    fn tempfile_dir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "oj-start-bundle-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod bundle_tests;
