// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Reads a TanStack Start app's vite.config in Rust, so a Start boot
//! evaluates no config on a JS engine, warm or cold: a config package's
//! `defineConfig()`, or a plain `tanstackStart()` config.
//!
//! The package shape is one import of `defineConfig` from
//! `@lovable.dev/vite-tanstack-config` and `export default defineConfig()`
//! with no argument, an empty object, or `{ tanstackStart: { server: {
//! entry: "<name>" } } }`. The plain shape is the literal reader's
//! (static_config) with `tanstackStart()` in its plugin list beside
//! `react()`, `tailwindcss()` and `tsConfigPaths()`, `tanstackStart`
//! given nothing or `server.entry` and `importProtection`'s `behavior`
//! and client lists ([`read_start_options`]). Anything else returns an
//! error and the config is evaluated on an engine as before.
//!
//! The output is what `vite-extract.mjs` emits for the package's config
//! under the exact package versions pinned below (the config package at
//! any of `CONFIG_PACKAGE_VERSIONS`; `vite8-start-serve.json`), with what
//! varies per app filled in the way the packages compute it: the root's
//! paths, the `VITE_` env (Vite's `loadEnv`), the entry files under `src`
//! (exsolve's resolution, start-plugin-core's defaults), the framework
//! packages of the app's dependency graph (vitefu's `crawlFrameworkPkgs`),
//! and the shape the sandbox env selects. For a plain config it is that
//! template less what the package's `defineConfig` adds ([`Shape::Plain`]),
//! on any of the toolchains the `PLAIN_*` pins name. `crates/oj/tests/
//! start_static_config_parity.rs` holds both equal to the engine's.

use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, Expression, ImportDeclarationSpecifier, ModuleExportName, ObjectExpression, Statement,
};
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde_json::{Map, Value};

use super::static_config::{
    config_load_fails, forward_console, fs_allow, insert_host, one_of, properties,
    search_for_package_root, LiteralConfig,
};

const TEMPLATE: &str = include_str!("../assets/vite8-start-serve.json");

/// The config package whose `defineConfig` this reads.
pub(crate) const CONFIG_PACKAGE: &str = "@lovable.dev/vite-tanstack-config";

/// The installs the template was taken from (and the parity test runs
/// against). Each decides part of the output: the plugin count, the defines,
/// the entry aliases, the dedupe and optimizeDeps lists, the router options,
/// the server defaults. Any other version goes to the engine. The config
/// package itself is pinned to the versions of [`CONFIG_PACKAGE_VERSIONS`].
const VITE: &str = "8.1.7";
const REACT_START: &str = "1.168.61";
const START_PLUGIN_CORE: &str = "1.171.50";
const ROUTER_PLUGIN: &str = "1.168.43";
const ROUTER_GENERATOR: &str = "1.167.41";
const PLUGIN_REACT: &str = "5.2.0";
const DEVTOOLS_VITE: &str = "0.8.3";
const TAILWIND_VITE: &str = "4.3.5";
const TSCONFIG_PATHS: &str = "6.1.1";

/// The config package versions whose `defineConfig` resolves this config,
/// each with the plugins it leaves out when the dev server carries their
/// work (the env says so: `LOVABLE_DEV_SERVER_BRIDGE=native`,
/// `LOVABLE_ASSETS_PROXY=native`). 2.28.0 is the install the template was
/// taken from; 2.28.1 reads the assets proxy's env when the server starts;
/// 2.29.0 leaves the dev-server bridge out; 2.30.0 the assets proxy too;
/// 2.30.1 adds a plugin to the nitro environment of a build, nothing to a
/// serve; 2.31.0 (the parity test's install) minifies a build's server when
/// the build env asks, nothing to a serve. The config is otherwise the
/// same. Any other version goes to the engine.
const CONFIG_PACKAGE_VERSIONS: [(&str, LeavesOut); 6] = [
    (
        "2.28.0",
        LeavesOut {
            bridge: false,
            assets_proxy: false,
        },
    ),
    (
        "2.28.1",
        LeavesOut {
            bridge: false,
            assets_proxy: false,
        },
    ),
    (
        "2.29.0",
        LeavesOut {
            bridge: true,
            assets_proxy: false,
        },
    ),
    (
        "2.30.0",
        LeavesOut {
            bridge: true,
            assets_proxy: true,
        },
    ),
    (
        "2.30.1",
        LeavesOut {
            bridge: true,
            assets_proxy: true,
        },
    ),
    (
        "2.31.0",
        LeavesOut {
            bridge: true,
            assets_proxy: true,
        },
    ),
];

/// Which of its plugins a config package version leaves out when the dev
/// server carries the work.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LeavesOut {
    bridge: bool,
    assets_proxy: bool,
}

/// The plugins the config lists that a host would run (vite-extract.mjs
/// `activePluginCount`: the flattened list less oj's native stand-ins, the
/// devtools source-tags plugin among them), outside a sandbox, the assets
/// proxy among them, and the two the sandbox adds (its linked-dependencies
/// and dev-server-bridge plugins; its HMR gate is oj's native one). The
/// sandbox's Supabase env plugin is one more; the assets proxy and the
/// bridge are each one fewer when the package leaves it out. What a host
/// runs when one runs at all: a dev server does the work of every one of
/// them itself where it can ([`plugin_count`], [`all_native`]).
const ACTIVE_PLUGINS: u64 = 42;
const SANDBOX_PLUGINS: u64 = 2;

/// Start's import-protection plugins active for a serve (the check and its
/// transform cache): what a host runs when the dev server cannot check the
/// imports itself (`crate::import_protection`: a plugin core its check was
/// not written against), the rest of Start's package loaded beside them. The
/// count a boot needs then: a host, its engine warmed ahead.
const START_IMPORT_PROTECTION_PLUGINS: u64 = 2;

/// react-start's `configEnvironment` exclusions, after the crawl's.
const REACT_START_EXCLUDE: [&str; 4] = [
    "@tanstack/react-start",
    "@tanstack/react-router",
    "@tanstack/react-router-devtools",
    "@tanstack/start-static-server-functions",
];

/// start-plugin-core's `resolve.noExternal`, before the crawl's.
const START_NO_EXTERNAL: [&str; 2] = ["@tanstack/start**", "@tanstack/react-start**"];

/// The config package's own `optimizeDeps.include`, which opens the
/// template's list; plugin-react's and Start's follow.
const PACKAGE_OPTIMIZE_INCLUDE: [&str; 5] = [
    "react",
    "react-dom",
    "react-dom/client",
    "react/jsx-runtime",
    "react/jsx-dev-runtime",
];

/// react-start's `resolve.dedupe` for each environment, after the config's.
const START_DEDUPE: [&str; 4] = [
    "react",
    "react-dom",
    "@tanstack/react-start",
    "@tanstack/react-router",
];

/// The toolchains a plain `tanstackStart()` config's output was held equal
/// to the engine's on (the template's own, and the two others the parity
/// test's fixtures install): each package's version must be one of these.
/// The output does not change across them but for paths and
/// start-plugin-core's version, which the reader takes off the install.
const PLAIN_VITE: &[&str] = &["8.1.7", "8.3.5", "8.4.0"];
const PLAIN_PLUGIN_REACT: &[&str] = &["5.2.0", "6.0.5", "6.1.2"];
const PLAIN_REACT_START: &[&str] = &["1.168.44", "1.168.61", "1.169.4"];
const PLAIN_START_PLUGIN_CORE: &[&str] = &["1.171.34", "1.171.50", "1.171.55"];
const PLAIN_ROUTER_PLUGIN: &[&str] = &["1.168.30", "1.168.43", "1.168.48"];
const PLAIN_ROUTER_GENERATOR: &[&str] = &["1.167.28", "1.167.41", "1.167.46"];
const PLAIN_TAILWIND_VITE: &[&str] = &["4.3.5"];
const PLAIN_TSCONFIG_PATHS: &[&str] = &["6.1.1"];

/// The config package's watch ignores in a sandbox.
const SANDBOX_WATCH_IGNORED: [&str; 5] = [
    "**/.workspace/**",
    "**/.agents/**",
    "**/.claude/**",
    "**/.lovable/**",
    "**/.tanstack/tmp/**",
];

/// Whether `vite` is a config this reader is for: one that imports the
/// config package (a mention elsewhere, a comment's, leaves it to the
/// literal reader). Its shape is checked by [`read_static`].
#[cfg(test)]
fn applies(vite: &Path) -> bool {
    std::fs::read_to_string(vite).is_ok_and(|source| applies_to(&source))
}

/// [`applies`] on the config's text.
pub(crate) fn applies_to(source: &str) -> bool {
    source.contains(&format!("\"{CONFIG_PACKAGE}\""))
        || source.contains(&format!("'{CONFIG_PACKAGE}'"))
}

pub(crate) fn read_source(
    root: &Path,
    vite: &Path,
    source: &str,
    command: &str,
    mode: &str,
) -> Result<Value, String> {
    let env = oj_env::get();
    if command != "serve" || mode != "development" {
        return Err(format!("{command} in {mode} mode, not a development serve"));
    }
    let app_env = serve_env(env, root, mode)?;
    let packages = Packages::locate(root)?;
    let leaves_out = packages.check_pins()?;

    let unreadable = |e: std::io::Error| format!("{} unreadable: {e}", vite.display());
    let real = vite.canonicalize().map_err(unreadable)?;
    if let Some(reason) = config_load_fails(vite, &real) {
        return Err(reason);
    }
    let config = read_config(source, &real).ok_or(
        "config is outside the config package shape (a statement, key or value only evaluation reads)",
    )?;
    let shape = Shape::Package {
        leaves_out,
        sandbox: is_sandbox(|key| env.var(key)),
        server_entry: config.server_entry,
    };
    fill(root, vite, &app_env, &packages, &shape)
}

/// The reader for a plain `tanstackStart()` config (one static_config read:
/// `plugins: [tanstackStart(), react()]`, with `@tailwindcss/vite` and
/// `vite-tsconfig-paths` as the config lists them, and the literal
/// reader's `server` and `resolve` values), for a development serve the
/// caller checked. The output is the config package's template with what
/// the package adds to a Start app's config taken back out ([`Shape::Plain`]),
/// on any of the toolchains the parity test ran it on (the `PLAIN_*` pins).
pub(super) fn read_plain(
    root: &Path,
    vite: &Path,
    config: &LiteralConfig,
) -> Result<Value, String> {
    let env = oj_env::get();
    let app_env = serve_env(env, root, "development")?;
    if !config.react {
        return Err("react() is not listed in plugins".into());
    }
    if config.stylex_imported || config.tagger_imported {
        return Err(
            "@stylexjs/unplugin or lovable-tagger is imported beside tanstackStart() (the Start template is for neither)"
                .into(),
        );
    }
    let packages = Packages::locate_plain(root, config.tailwind, config.tsconfig_paths)?;
    packages.check_plain_pins()?;
    fill(root, vite, &app_env, &packages, &Shape::Plain(config))
}

/// The env of a development serve this reader reads, or why the engine
/// must: a value the config or Vite would read that the template does not
/// carry.
fn serve_env(env: &oj_env::Env, root: &Path, mode: &str) -> Result<oj_env::AppEnv, String> {
    // Vite appends these to `server.allowedHosts` (resolveServerOptions).
    if env.var("__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS").is_some() {
        return Err("__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS is set".into());
    }
    // The router generator puts its temporary files where this says.
    if env.var("TSR_TMP_DIR").is_some_and(|v| !v.is_empty()) {
        return Err("TSR_TMP_DIR is set".into());
    }
    // The NODE_ENV the config and Vite see (the shell's, else the .env
    // files' through VITE_USER_NODE_ENV) changes Vite's resolution.
    let app_env = oj_env::AppEnv::resolve_in(
        env,
        Some(root),
        mode,
        vec!["VITE_".to_string()],
        "development",
    );
    if app_env.node_env() != "development" {
        return Err(format!("NODE_ENV is {}", app_env.node_env()));
    }
    Ok(app_env)
}

/// Which config the template is filled for.
enum Shape<'a> {
    /// The config package's `defineConfig()`: the template as taken, plus
    /// what the sandbox env selects.
    Package {
        leaves_out: LeavesOut,
        sandbox: bool,
        server_entry: Option<String>,
    },
    /// A plain `tanstackStart()` config: the template less what the
    /// package's `defineConfig` adds to a Start app's config (its
    /// `server.host` and `port`, `resolve.dedupe`, `optimizeDeps.include`,
    /// `css.transformer`, the `@` alias, the `VITE_` defines, the import
    /// protection it hardens, the devtools' source tags, tsconfig paths
    /// unless the config lists the plugin) plus the config's own
    /// `server` and `resolve` values; outside any sandbox shape, which
    /// is the package's plugins' doing.
    Plain(&'a LiteralConfig),
}

/// The template filled for `shape` at `root`.
fn fill(
    root: &Path,
    vite: &Path,
    app_env: &oj_env::AppEnv,
    packages: &Packages,
    shape: &Shape,
) -> Result<Value, String> {
    let env = oj_env::get();
    let (sandbox, server_entry) = match shape {
        Shape::Package {
            sandbox,
            server_entry,
            ..
        } => (*sandbox, server_entry.as_deref()),
        Shape::Plain(config) => (
            false,
            config
                .start
                .as_ref()
                .and_then(|start| start.server_entry.as_deref()),
        ),
    };
    // The router generator merges `tsr.config.json` under what Start passes
    // it, and Start's schema reads what the config leaves to its defaults.
    if root.join("tsr.config.json").exists() {
        return Err("tsr.config.json is present".into());
    }
    let src = root.join("src");
    if !src.is_dir() {
        return Err("src is not a directory".into());
    }
    let entries = Entries::resolve(&src, &packages.react_start, server_entry)?;
    let framework = crawl_framework_pkgs(root)?;
    let mut allow = fs_allow(root)?;
    if sandbox {
        linked_dependencies(root, &mut allow)?;
    }
    let plugin_core_version = package_version(&packages.start_plugin_core)
        .ok_or("@tanstack/start-plugin-core's package.json has no readable version")?;

    let malformed = || "the template is malformed".to_string();
    let mut out: Value = serde_json::from_str(TEMPLATE).map_err(|_| malformed())?;
    let fields = out.as_object_mut().ok_or_else(malformed)?;
    let text = |path: &Path| Value::String(path.to_string_lossy().into_owned());

    fields.insert("envDir".into(), text(root));
    fields.insert("publicDir".into(), text(&root.join("public")));
    fields.insert(
        "cacheDir".into(),
        text(&oj_config::cache_dir(&oj_config::OjConfig::default(), root)),
    );
    fields.insert("fsAllow".into(), allow);

    // Start's `TSS_*` pairs (the template's); under the package, the
    // config's `import.meta.env.VITE_*` from loadEnv first.
    let mut define = Map::new();
    if matches!(shape, Shape::Package { .. }) {
        for (key, value) in app_env.exposed_vars(env, &[]) {
            if key.starts_with("VITE_") {
                define.insert(
                    format!("import.meta.env.{key}"),
                    Value::String(json_text(&value)),
                );
            }
        }
    }
    let template_define = fields
        .get("define")
        .and_then(Value::as_object)
        .ok_or_else(malformed)?;
    for (key, value) in template_define {
        define.insert(key.clone(), value.clone());
    }
    fields.insert("define".into(), Value::Object(define));

    // The config's aliases (the package's `@`), then Start's four entry
    // points (createViteConfigPlan).
    let mut alias = match shape {
        Shape::Package { .. } => Map::from_iter([(
            "@".to_string(),
            Value::String(format!("{}/src", root.to_string_lossy())),
        )]),
        Shape::Plain(config) => config.alias.clone(),
    };
    alias.insert(
        "virtual:tanstack-start-client-entry".into(),
        text(&entries.client),
    );
    alias.insert(
        "virtual:tanstack-start-server-entry".into(),
        text(&entries.server),
    );
    alias.insert("#tanstack-start-entry".into(), text(&entries.start));
    alias.insert("#tanstack-router-entry".into(), text(&entries.router));
    fields.insert("alias".into(), Value::Object(alias));

    let optimize = fields
        .get_mut("optimizeDeps")
        .and_then(Value::as_object_mut)
        .ok_or_else(malformed)?;
    optimize.insert(
        "entries".into(),
        Value::Array(
            [&entries.client, &entries.router]
                .into_iter()
                .map(|path| Value::String(escape_glob_path(&path.to_string_lossy())))
                .collect(),
        ),
    );
    // The crawl's order for the exclusions, sorted for noExternal, as Start
    // passes them.
    optimize.insert(
        "exclude".into(),
        strings(
            framework
                .iter()
                .map(String::as_str)
                .chain(REACT_START_EXCLUDE),
        ),
    );
    if let Shape::Plain(_) = shape {
        // The template's `include` opens with the package's own list.
        let include = optimize
            .get_mut("include")
            .and_then(Value::as_array_mut)
            .ok_or_else(malformed)?;
        let head: Vec<&str> = include
            .iter()
            .take(PACKAGE_OPTIMIZE_INCLUDE.len())
            .filter_map(Value::as_str)
            .collect();
        if head != PACKAGE_OPTIMIZE_INCLUDE {
            return Err(malformed());
        }
        include.drain(..PACKAGE_OPTIMIZE_INCLUDE.len());
    }
    let mut no_external = framework.clone();
    no_external.sort();
    fields
        .get_mut("ssr")
        .and_then(Value::as_object_mut)
        .ok_or_else(malformed)?
        .insert(
            "noExternal".into(),
            strings(
                START_NO_EXTERNAL
                    .into_iter()
                    .chain(no_external.iter().map(String::as_str)),
            ),
        );

    let router = fields
        .get_mut("startRouter")
        .and_then(Value::as_object_mut)
        .ok_or_else(malformed)?;
    router.insert("routesDirectory".into(), text(&src.join("routes")));
    router.insert(
        "generatedRouteTree".into(),
        text(&src.join("routeTree.gen.ts")),
    );
    router
        .get_mut("options")
        .and_then(Value::as_object_mut)
        .ok_or_else(malformed)?
        .insert("tmpDir".into(), text(&root.join(".tanstack/tmp")));
    let protection = fields
        .get_mut("startImportProtection")
        .and_then(Value::as_object_mut)
        .ok_or_else(malformed)?;
    protection.insert("version".into(), Value::String(plugin_core_version));
    if let Shape::Plain(config) = shape {
        // The template's is the package's hardening (`behavior: "error"`,
        // the client's denied files and specifiers); a plain config's is
        // Start's default, `"mock"` in dev with no list, but for what the
        // config gives `tanstackStart()`.
        let start = config.start.as_ref().ok_or_else(malformed)?;
        protection.insert(
            "devBehavior".into(),
            Value::String(start.behavior.clone().unwrap_or_else(|| "mock".to_string())),
        );
        let texts = |list: &Option<Vec<String>>| match list {
            Some(items) => Value::Array(
                items
                    .iter()
                    .map(|item| serde_json::json!({ "text": item }))
                    .collect(),
            ),
            None => Value::Null,
        };
        let client = protection
            .get_mut("client")
            .and_then(Value::as_object_mut)
            .ok_or_else(malformed)?;
        client.insert("files".into(), texts(&start.client_files));
        client.insert("specifiers".into(), texts(&start.client_specifiers));
    }

    match shape {
        Shape::Package { leaves_out, .. } => {
            // The sandbox's Supabase plugin, as the ssr environment's define.
            let supabase = supabase_ssr_define(sandbox, |key| env.var(key));
            if !supabase.is_empty() {
                fields
                    .get_mut("environments")
                    .and_then(|environments| environments.get_mut("ssr"))
                    .and_then(Value::as_object_mut)
                    .ok_or_else(malformed)?
                    .insert("define".into(), Value::Object(supabase.clone()));
            }
            fields.insert(
                "activePlugins".into(),
                Value::from(plugin_count(
                    sandbox,
                    !supabase.is_empty(),
                    *leaves_out,
                    devtools_dependency(root),
                    |key| env.var(key),
                )),
            );
            // Hardened as the package hardens it, the import check is the
            // dev server's; the version is the pin's.
            debug_assert!(import_check_native(root, fields));
            // The package's `/devtools-vite` injectSource is oj's own tagging
            // (vite-extract.mjs `sourceTagsOf`); its ignore reads each file for react-three.
            fields.insert(
                "sourceTags".into(),
                serde_json::json!({ "ignoreReactThree": true }),
            );
            // The package lists vite-tsconfig-paths with
            // `projects: ["./tsconfig.json"]` (the template's
            // `tsconfigPathsPlugin`); with no host to run it, the dev
            // server stands in for it over those projects.
            let active = fields
                .get("activePlugins")
                .and_then(Value::as_u64)
                .ok_or_else(malformed)?;
            let resolve = fields
                .get_mut("resolve")
                .and_then(Value::as_object_mut)
                .ok_or_else(malformed)?;
            resolve.insert("tsconfigPathsStandIn".into(), Value::Bool(active == 0));
            resolve.insert(
                "tsconfigPathsProjects".into(),
                serde_json::json!(["./tsconfig.json"]),
            );
        }
        Shape::Plain(config) => {
            // Every plugin the config lists is work the dev server does
            // itself (Start's, plugin-react, Tailwind, tsconfig paths), but
            // for an import check the dev server cannot do (a plugin core
            // its check was not written against), which keeps Start's
            // plugins on a host.
            let active = if import_check_native(root, fields) {
                0
            } else {
                START_IMPORT_PROTECTION_PLUGINS
            };
            fields.insert("activePlugins".into(), Value::from(active));
            fields.insert("sourceTags".into(), Value::Null);
            fields.insert("port".into(), Value::from(config.port.unwrap_or(5173)));
            match &config.host {
                Some(host) => insert_host(fields, host).ok_or_else(malformed)?,
                None => {
                    // The template's is the package's `"::"`.
                    fields.insert("host".into(), Value::Null);
                    fields.insert("allowedHosts".into(), Value::Array(Vec::new()));
                    let preview = fields
                        .get_mut("preview")
                        .and_then(Value::as_object_mut)
                        .ok_or_else(malformed)?;
                    preview.remove("host");
                    preview.insert("allowedHosts".into(), Value::Array(Vec::new()));
                }
            }
            // The config's `resolve.dedupe` (the package's list in the
            // template), then Start's own in each environment.
            let dedupe: Vec<Value> = config.dedupe.iter().cloned().map(Value::String).collect();
            let environment_dedupe = Value::Array(
                dedupe
                    .iter()
                    .cloned()
                    .chain(START_DEDUPE.into_iter().map(Value::from))
                    .collect(),
            );
            let template_tail: Vec<&str> = fields
                .get("clientDedupe")
                .and_then(Value::as_array)
                .ok_or_else(malformed)?
                .iter()
                .rev()
                .take(START_DEDUPE.len())
                .rev()
                .filter_map(Value::as_str)
                .collect();
            if template_tail != START_DEDUPE {
                return Err(malformed());
            }
            fields.insert("dedupe".into(), Value::Array(dedupe));
            fields.insert("clientDedupe".into(), environment_dedupe.clone());
            fields.insert("ssrDedupe".into(), environment_dedupe);
            // Vite's default CSS transformer (the package's is lightningcss).
            let css = fields
                .get_mut("css")
                .and_then(Value::as_object_mut)
                .ok_or_else(malformed)?;
            css.insert("transformer".into(), Value::String("postcss".into()));
            css.remove("lightningcss");
            let resolve = fields
                .get_mut("resolve")
                .and_then(Value::as_object_mut)
                .ok_or_else(malformed)?;
            resolve.insert(
                "tsconfigPathsPlugin".into(),
                Value::Bool(config.tsconfig_paths),
            );
            // With no host to run the plugin, the dev server stands in for
            // it, over the `projects` the config gives it (none: the
            // plugin's discovery).
            resolve.insert(
                "tsconfigPathsStandIn".into(),
                Value::Bool(config.tsconfig_paths && active == 0),
            );
            resolve.insert(
                "tsconfigPathsProjects".into(),
                match &config.tsconfig_paths_projects {
                    Some(projects) if config.tsconfig_paths => serde_json::json!(projects),
                    _ => Value::Null,
                },
            );
        }
    }
    fields.insert("reactRefresh".into(), Value::Bool(true));
    fields.insert("editorHmrGate".into(), Value::Bool(sandbox));
    let ignored = || strings(SANDBOX_WATCH_IGNORED);
    fields.insert(
        "watchIgnored".into(),
        if sandbox { ignored() } else { Value::Null },
    );
    let flags = fields
        .get_mut("serverFlags")
        .and_then(Value::as_object_mut)
        .ok_or_else(malformed)?;
    flags.insert("forwardConsole".into(), forward_console(|key| env.var(key)));
    flags.insert("strictPort".into(), Value::Bool(sandbox));
    if sandbox {
        flags.insert("hmr".into(), serde_json::json!({ "overlay": false }));
        flags.insert("watch".into(), serde_json::json!({ "ignored": ignored() }));
    }
    if let Shape::Plain(config) = shape {
        if let Some(overlay) = config.hmr_overlay {
            flags.insert("hmr".into(), serde_json::json!({ "overlay": overlay }));
        }
    }
    fields
        .get_mut("preview")
        .and_then(Value::as_object_mut)
        .ok_or_else(malformed)?
        .insert("strictPort".into(), Value::Bool(sandbox));

    // The config file alone, as the evaluation lists its dependencies (and
    // the literal reader): a package.json change restarts nothing, as under
    // Vite, and this reader runs again at the next boot.
    let _ = super::CONFIG_DEPS.set(vec![vite.to_path_buf()]);
    Ok(out)
}

/// The config package's linked-dependencies plugin (a sandbox serve), from
/// configResolved, which the extraction runs: a `node_modules` whose real
/// path is outside the root's real path joins `server.fs.allow` once.
fn linked_dependencies(root: &Path, allow: &mut Value) -> Result<(), String> {
    let (Ok(real_root), Ok(dependencies)) = (
        root.canonicalize(),
        root.canonicalize()
            .and_then(|r| r.join("node_modules").canonicalize()),
    ) else {
        return Ok(());
    };
    let dependencies = dependencies.to_string_lossy().into_owned();
    if dependencies.starts_with(&format!("{}/", real_root.to_string_lossy())) {
        return Ok(());
    }
    let list = allow.as_array_mut().ok_or("server.fs.allow is no list")?;
    if !list
        .iter()
        .any(|v| v.as_str() == Some(dependencies.as_str()))
    {
        list.push(Value::String(dependencies));
    }
    Ok(())
}

/// The config package's `isSandboxEnvironment`.
fn is_sandbox<'a>(var: impl Fn(&str) -> Option<&'a str>) -> bool {
    var("LOVABLE_SANDBOX") == Some("1")
        || var("DEV_SERVER__PROJECT_PATH").is_some_and(|v| !v.is_empty())
}

/// How many of the config's plugins the host runs: none when the dev
/// server does every plugin's work itself ([`all_native`]); else the
/// list's, less the assets proxy and (in a sandbox) the dev-server bridge
/// when the package leaves each out for a dev server that carries it, plus
/// the sandbox's two and its Supabase plugin.
fn plugin_count<'a>(
    sandbox: bool,
    supabase: bool,
    leaves_out: LeavesOut,
    devtools: bool,
    var: impl Fn(&str) -> Option<&'a str>,
) -> u64 {
    if all_native(sandbox, devtools, &var) {
        return 0;
    }
    let carried = |key| var(key) == Some("native");
    let mut plugins = ACTIVE_PLUGINS;
    if leaves_out.assets_proxy && carried("LOVABLE_ASSETS_PROXY") {
        plugins -= 1;
    }
    if sandbox {
        plugins += SANDBOX_PLUGINS;
        if leaves_out.bridge && carried("LOVABLE_DEV_SERVER_BRIDGE") {
            plugins -= 1;
        }
    }
    if supabase {
        plugins += 1;
    }
    plugins
}

/// Whether a dev server over this config does every listed plugin's work
/// itself, so that no plugin host starts. Start's plugins: oj checks the
/// imports (`startImportProtection`), splits the routes, generates the
/// route tree, bundles the client and renders the documents itself.
/// plugin-react, Tailwind, tsconfig paths and the devtools' source tags
/// (`sourceTags`): native. The devtools' other plugins do nothing with the
/// event bus off, but for the transform that writes the bus's address into
/// the devtools client packages: an app that depends on one keeps its host
/// (`devtools`, [`devtools_dependency`]). The package's two error loggers
/// patch a server-fn handler line this Start no longer has and wrap a
/// middleware oj's own SSR responses never pass. The assets proxy is oj's
/// preview assets (`LOVABLE_PREVIEW_HOST`). A sandbox's linked dependencies
/// are in `server.fs.allow` ([`linked_dependencies`]), its HMR gate is
/// native (`editorHmrGate`), its Supabase values are the ssr environment's
/// define ([`supabase_ssr_define`]), and its dev-server bridge is the dev
/// server's own when the env says so, as the package reads it.
fn all_native<'a>(sandbox: bool, devtools: bool, var: &impl Fn(&str) -> Option<&'a str>) -> bool {
    !devtools && (!sandbox || var("LOVABLE_DEV_SERVER_BRIDGE") == Some("native"))
}

/// The `SUPABASE_*` values a sandbox sets, under the `VITE_SUPABASE_*` key
/// a server module reads each by (the package's serverSupabaseEnv).
const SUPABASE_ENV: [(&str, &str); 3] = [
    ("VITE_SUPABASE_URL", "SUPABASE_URL"),
    ("VITE_SUPABASE_PUBLISHABLE_KEY", "SUPABASE_PUBLISHABLE_KEY"),
    ("VITE_SUPABASE_ANON_KEY", "SUPABASE_ANON_KEY"),
];

/// The sandbox's Supabase env plugin as the ssr environment's `define`:
/// `import.meta.env.VITE_SUPABASE_URL` in a server module is the sandbox's
/// `SUPABASE_URL`, and so on for each value set. The plugin rewrites those
/// reads in the server consumer's app modules by a transform; the define
/// reaches the same reads in every SSR compile, with no host to run it.
/// Empty outside a sandbox and with no value set, when the package lists no
/// such plugin.
///
/// The define is broader than the transform it replaces, and knowingly so:
/// the plugin rewrites `import.meta.env.KEY` and `import.meta.env["KEY"]`
/// in modules outside node_modules only, while a define reaches every ssr
/// module, a dependency's included, and a whole-object read of
/// `import.meta.env` too (the dev server's `import.meta.env` is one object
/// per environment, with no per-module exclusion in its define machinery).
/// A dependency reading `import.meta.env.VITE_SUPABASE_URL` on the server
/// thus sees the sandbox's server value where the plugin left it the
/// browser's. Narrowing it to the plugin's reach would take a per-module
/// transform on the SSR compile, which the define machinery does not
/// offer.
fn supabase_ssr_define<'a>(
    sandbox: bool,
    var: impl Fn(&str) -> Option<&'a str>,
) -> Map<String, Value> {
    let mut define = Map::new();
    if !sandbox {
        return define;
    }
    for (browser, server) in SUPABASE_ENV {
        if let Some(value) = var(server).filter(|v| !v.is_empty()) {
            define.insert(
                format!("import.meta.env.{browser}"),
                Value::String(json_text(value)),
            );
        }
    }
    define
}

/// Whether the app's dependencies reach a TanStack devtools client package:
/// the config package's devtools plugins write the event bus's address into
/// those packages' modules by a transform (every module whose id has
/// `@tanstack/devtools` or `@tanstack/event-bus` in it), which takes a host.
/// The app's package.json names such a package, or a dependency of the
/// app's does (a workspace package depending on `@tanstack/react-devtools`
/// puts the devtools client in the browser bundle as surely): the walk
/// follows each dependency's manifest through node_modules, from the
/// package's real directory as Node resolves (a pnpm store's siblings, a
/// workspace's links). Not through the package's own `@tanstack/devtools-vite`
/// and its bundler core: they are the plugin's side, not the app's, and the
/// plugin's own dependency on the devtools client hoists it into every
/// install, where nothing of the app's imports it.
fn devtools_dependency(root: &Path) -> bool {
    /// Manifests read at most: a dependency tree is hundreds of packages
    /// deep, not thousands, and a boot does not wait on one that is.
    const MANIFESTS: usize = 4096;
    let Some(manifest) = read_manifest(&root.join("package.json")) else {
        return false;
    };
    let root_dir = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    // The app's own fields, dev ones included; a dependency's runtime ones.
    let mut pending = vec![(
        root_dir,
        dependency_names(
            &manifest,
            &["dependencies", "devDependencies", "optionalDependencies"],
        ),
    )];
    let mut seen = std::collections::HashSet::new();
    while let Some((dir, names)) = pending.pop() {
        for name in names {
            if devtools_client_package(&name) {
                return true;
            }
            if matches!(
                name.as_str(),
                "@tanstack/devtools-vite" | "@tanstack/devtools-bundler-core"
            ) || name.starts_with("@types/")
            {
                continue;
            }
            let Some(package_dir) = resolve_package_dir(&dir, &name) else {
                continue;
            };
            if !seen.insert(package_dir.clone()) {
                continue;
            }
            if seen.len() > MANIFESTS {
                return false;
            }
            if let Some(manifest) = read_manifest(&package_dir.join("package.json")) {
                let names = dependency_names(&manifest, &["dependencies", "optionalDependencies"]);
                pending.push((package_dir, names));
            }
        }
    }
    false
}

/// A package.json as JSON, when it reads and parses.
fn read_manifest(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// The package names under `fields` of a manifest.
fn dependency_names(manifest: &Value, fields: &[&str]) -> Vec<String> {
    fields
        .iter()
        .filter_map(|field| manifest.get(field)?.as_object())
        .flat_map(|dependencies| dependencies.keys().cloned())
        .collect()
}

/// Where `name` resolves from a package at `from` (its real directory), as
/// Node resolves: the first `node_modules/<name>` with a package.json up the
/// directories, by its real path (a link's target, so a pnpm store's package
/// resolves its own siblings and a workspace package is one directory
/// however many links reach it).
fn resolve_package_dir(from: &Path, name: &str) -> Option<PathBuf> {
    from.ancestors().find_map(|dir| {
        let candidate = dir.join("node_modules").join(name);
        candidate
            .join("package.json")
            .is_file()
            .then(|| candidate.canonicalize().unwrap_or(candidate))
    })
}

/// See [`devtools_dependency`].
fn devtools_client_package(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("@tanstack/") else {
        return false;
    };
    rest == "event-bus"
        || rest.contains("devtools") && !matches!(rest, "devtools-vite" | "devtools-bundler-core")
}

/// `JSON.stringify` of a string, as the config writes each define.
fn json_text(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn strings<'a>(items: impl IntoIterator<Item = &'a str>) -> Value {
    Value::Array(
        items
            .into_iter()
            .map(|s| Value::String(s.to_string()))
            .collect(),
    )
}

/// tinyglobby's `escapePath` on POSIX, which Start applies to each
/// `optimizeDeps.entries` path: a glob character gets a backslash unless one
/// precedes it, `!` at the start and `!`, `+`, `@` before `(` too, and a
/// backslash before anything but those characters is doubled.
fn escape_glob_path(path: &str) -> String {
    const SYMBOLS: &str = "()[]{}*?|";
    const AFTER_BACKSLASH: &str = "()[]{}!*+?@|";
    let chars: Vec<char> = path.chars().collect();
    let mut out = String::with_capacity(path.len());
    for (i, &c) in chars.iter().enumerate() {
        let escaped_already = i > 0 && chars[i - 1] == '\\';
        let next = chars.get(i + 1).copied();
        let escape = !escaped_already
            && (SYMBOLS.contains(c)
                || (c == '!' && i == 0)
                || ("!+@".contains(c) && next == Some('('))
                || (c == '\\' && !next.is_some_and(|n| AFTER_BACKSLASH.contains(n))));
        if escape {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The packages the config's evaluation runs, each resolved from the one
/// that imports it as Node resolves a bare specifier (the nearest
/// `node_modules/<name>` up from the importer's real directory).
struct Packages {
    vite: PathBuf,
    react_start: PathBuf,
    start_plugin_core: PathBuf,
    router_plugin: PathBuf,
    router_generator: PathBuf,
    plugin_react: PathBuf,
    /// The config package and the plugins it brings, under its shape.
    package: Option<PackagePlugins>,
    /// A plain config's, when it imports them.
    tailwind_vite: Option<PathBuf>,
    tsconfig_paths: Option<PathBuf>,
}

struct PackagePlugins {
    config: PathBuf,
    devtools_vite: PathBuf,
    tailwind_vite: PathBuf,
    tsconfig_paths: PathBuf,
}

fn find_package(from: &Path, name: &str) -> Result<PathBuf, String> {
    package_dir(from, name).ok_or_else(|| format!("{name} not installed"))
}

/// Start's packages down to the route tree generator, each resolved from
/// the one that imports it: what the Start plugin loads, which a hoisted
/// copy of a later link may differ from.
struct StartChain {
    react_start: PathBuf,
    start_plugin_core: PathBuf,
    router_plugin: PathBuf,
    router_generator: PathBuf,
}

impl StartChain {
    fn locate(from: &Path) -> Result<Self, String> {
        let react_start = find_package(from, "@tanstack/react-start")?;
        let start_plugin_core = find_package(&react_start, "@tanstack/start-plugin-core")?;
        let router_plugin = find_package(&start_plugin_core, "@tanstack/router-plugin")?;
        let router_generator = find_package(&router_plugin, "@tanstack/router-generator")?;
        Ok(StartChain {
            react_start,
            start_plugin_core,
            router_plugin,
            router_generator,
        })
    }
}

/// The `@tanstack/router-generator` the Start plugin loads, resolved down
/// its import chain from the config package when the app has one and from
/// the root otherwise. `None` when a link is not installed.
pub fn start_router_generator(root: &Path) -> Option<PathBuf> {
    let from = package_dir(root, CONFIG_PACKAGE).unwrap_or_else(|| root.to_path_buf());
    StartChain::locate(&from)
        .ok()
        .map(|chain| chain.router_generator)
}

/// The `@tanstack/router-plugin` the Start plugin loads, whose code
/// splitter plugins a host runs where oj's splitter stands aside: the copy
/// start-plugin-core imports, resolved down the chain from the config
/// package when the app has one and from the root otherwise. `None` when a
/// link is not installed.
pub fn start_router_plugin(root: &Path) -> Option<PathBuf> {
    let from = package_dir(root, CONFIG_PACKAGE).unwrap_or_else(|| root.to_path_buf());
    StartChain::locate(&from)
        .ok()
        .map(|chain| chain.router_plugin)
}

impl Packages {
    /// The config package's install: Start and plugin-react as the package
    /// resolves them.
    fn locate(root: &Path) -> Result<Self, String> {
        let config = find_package(root, CONFIG_PACKAGE)?;
        let mut packages = Self::locate_start(root, &config)?;
        packages.package = Some(PackagePlugins {
            devtools_vite: find_package(&config, "@tanstack/devtools-vite")?,
            tailwind_vite: find_package(&config, "@tailwindcss/vite")?,
            tsconfig_paths: find_package(&config, "vite-tsconfig-paths")?,
            config,
        });
        Ok(packages)
    }

    /// A plain config's install: Start and plugin-react as the config
    /// resolves them, and the two plugins it lists.
    fn locate_plain(root: &Path, tailwind: bool, tsconfig_paths: bool) -> Result<Self, String> {
        let mut packages = Self::locate_start(root, root)?;
        if tailwind {
            packages.tailwind_vite = Some(find_package(root, "@tailwindcss/vite")?);
        }
        if tsconfig_paths {
            packages.tsconfig_paths = Some(find_package(root, "vite-tsconfig-paths")?);
        }
        Ok(packages)
    }

    /// Vite from the root, and Start's chain and plugin-react from `from`.
    fn locate_start(root: &Path, from: &Path) -> Result<Self, String> {
        let chain = StartChain::locate(from)?;
        Ok(Packages {
            vite: find_package(root, "vite")?,
            plugin_react: find_package(from, "@vitejs/plugin-react")?,
            react_start: chain.react_start,
            start_plugin_core: chain.start_plugin_core,
            router_plugin: chain.router_plugin,
            router_generator: chain.router_generator,
            package: None,
            tailwind_vite: None,
            tsconfig_paths: None,
        })
    }

    /// Why the installed toolchain is not one the template was taken from:
    /// the config package's version when the table has no row for it, else
    /// the first of the other packages whose version differs. Else what the
    /// config package's version leaves out.
    fn check_pins(&self) -> Result<LeavesOut, String> {
        let package = self
            .package
            .as_ref()
            .ok_or_else(|| format!("{CONFIG_PACKAGE} not installed"))?;
        let config = package_version(&package.config)
            .ok_or_else(|| format!("{CONFIG_PACKAGE}'s package.json has no readable version"))?;
        let leaves_out = CONFIG_PACKAGE_VERSIONS
            .iter()
            .find(|(version, _)| *version == config)
            .map(|(_, leaves_out)| *leaves_out)
            .ok_or_else(|| {
                let versions: Vec<&str> = CONFIG_PACKAGE_VERSIONS.iter().map(|(v, _)| *v).collect();
                format!(
                    "{CONFIG_PACKAGE} {config} installed, the template is for {}",
                    one_of(&versions)
                )
            })?;
        let pins = [
            ("vite", &self.vite, VITE),
            ("@tanstack/react-start", &self.react_start, REACT_START),
            (
                "@tanstack/start-plugin-core",
                &self.start_plugin_core,
                START_PLUGIN_CORE,
            ),
            (
                "@tanstack/router-plugin",
                &self.router_plugin,
                ROUTER_PLUGIN,
            ),
            (
                "@tanstack/router-generator",
                &self.router_generator,
                ROUTER_GENERATOR,
            ),
            ("@vitejs/plugin-react", &self.plugin_react, PLUGIN_REACT),
            (
                "@tanstack/devtools-vite",
                &package.devtools_vite,
                DEVTOOLS_VITE,
            ),
            ("@tailwindcss/vite", &package.tailwind_vite, TAILWIND_VITE),
            (
                "vite-tsconfig-paths",
                &package.tsconfig_paths,
                TSCONFIG_PATHS,
            ),
        ];
        for (name, dir, want) in pins {
            version_among(name, dir, &[want])?;
        }
        Ok(leaves_out)
    }

    /// Why the installed toolchain is not one a plain config's output was
    /// held equal to the engine's on: the first package whose version is
    /// outside its `PLAIN_*` list.
    fn check_plain_pins(&self) -> Result<(), String> {
        let pins = [
            ("vite", Some(&self.vite), PLAIN_VITE),
            (
                "@tanstack/react-start",
                Some(&self.react_start),
                PLAIN_REACT_START,
            ),
            (
                "@tanstack/start-plugin-core",
                Some(&self.start_plugin_core),
                PLAIN_START_PLUGIN_CORE,
            ),
            (
                "@tanstack/router-plugin",
                Some(&self.router_plugin),
                PLAIN_ROUTER_PLUGIN,
            ),
            (
                "@tanstack/router-generator",
                Some(&self.router_generator),
                PLAIN_ROUTER_GENERATOR,
            ),
            (
                "@vitejs/plugin-react",
                Some(&self.plugin_react),
                PLAIN_PLUGIN_REACT,
            ),
            (
                "@tailwindcss/vite",
                self.tailwind_vite.as_ref(),
                PLAIN_TAILWIND_VITE,
            ),
            (
                "vite-tsconfig-paths",
                self.tsconfig_paths.as_ref(),
                PLAIN_TSCONFIG_PATHS,
            ),
        ];
        for (name, dir, versions) in pins {
            if let Some(dir) = dir {
                version_among(name, dir, versions)?;
            }
        }
        Ok(())
    }
}

/// Whether the dev server does Start's import check itself for the
/// `startImportProtection` the template now holds (patterns Rust reads, a
/// version it follows).
fn import_check_native(root: &Path, fields: &Map<String, Value>) -> bool {
    crate::import_protection::ImportProtection::native(root, fields.get("startImportProtection"))
        .is_some()
}

/// Err when the package at `dir` is at none of `versions`, naming the
/// package and both.
fn version_among(name: &str, dir: &Path, versions: &[&str]) -> Result<(), String> {
    match package_version(dir) {
        Some(found) if versions.contains(&found.as_str()) => Ok(()),
        Some(found) => Err(format!(
            "{name} {found} installed, the template is for {}",
            one_of(versions)
        )),
        None => Err(format!("{name}'s package.json has no readable version")),
    }
}

/// `node_modules/<name>` as Node finds it from `from`, by its real path.
fn package_dir(from: &Path, name: &str) -> Option<PathBuf> {
    from.ancestors().find_map(|dir| {
        let candidate = dir.join("node_modules").join(name);
        candidate
            .join("package.json")
            .is_file()
            .then(|| candidate.canonicalize().ok())
            .flatten()
    })
}

fn package_version(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let json: Value = serde_json::from_str(&text).ok()?;
    json.get("version")?.as_str().map(str::to_string)
}

/// Start's four entry files (start-plugin-core's resolveStartEntryPlan).
struct Entries {
    client: PathBuf,
    server: PathBuf,
    start: PathBuf,
    router: PathBuf,
}

impl Entries {
    fn resolve(src: &Path, react_start: &Path, server_entry: Option<&str>) -> Result<Self, String> {
        let defaults = react_start.join("dist/plugin/default-entry");
        let router = resolve_entry(src, "router")?
            .ok_or_else(|| format!("no router entry under {}", src.display()))?;
        Ok(Entries {
            client: resolve_entry(src, "client")?.unwrap_or_else(|| defaults.join("client.tsx")),
            server: resolve_entry(src, server_entry.unwrap_or("server"))?
                .unwrap_or_else(|| defaults.join("server.ts")),
            start: resolve_entry(src, "start")?.unwrap_or_else(|| defaults.join("start.ts")),
            router,
        })
    }
}

/// exsolve's `resolveModulePath("./<name>", { from: src, extensions, try })`
/// as Start calls it: the first of the bare name and each extension that is
/// a file, by its real path; a directory of the name is passed over, as
/// Node's resolution refuses one.
fn resolve_entry(src: &Path, name: &str) -> Result<Option<PathBuf>, String> {
    for extension in ["", ".ts", ".js", ".mts", ".mjs", ".tsx", ".jsx"] {
        let candidate = src.join(format!("{name}{extension}"));
        if candidate.is_file() {
            return candidate
                .canonicalize()
                .map(Some)
                .map_err(|e| format!("{} unreadable: {e}", candidate.display()));
        }
    }
    Ok(None)
}

/// vitefu's `crawlFrameworkPkgs` as start-plugin-core calls it from the root
/// for a serve: the framework packages (a `peerDependencies` naming
/// `@tanstack/react-start` or `@tanstack/start-client-core`) among the root's
/// dependencies and devDependencies and, recursively, the dependencies of
/// each framework package found, in that order. They are Start's
/// `optimizeDeps.exclude` as found and its `ssr.noExternal` sorted; what
/// the crawl collects for `include` and `external` Start does not use.
fn crawl_framework_pkgs(root: &Path) -> Result<Vec<String>, String> {
    let manifest = search_for_package_root(root).join("package.json");
    if !manifest.is_file() {
        return Ok(Vec::new());
    }
    let json = read_json(&manifest).ok_or_else(|| format!("{} is not JSON", manifest.display()))?;
    let mut found = Vec::new();
    crawl(&manifest, &json, &[], &mut found)?;
    Ok(found)
}

fn crawl(
    manifest: &Path,
    json: &Value,
    parents: &[String],
    found: &mut Vec<String>,
) -> Result<(), String> {
    let names = |key: &str| {
        json.get(key)
            .and_then(Value::as_object)
            .map(|deps| deps.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let mut deps = names("dependencies");
    if parents.is_empty() {
        deps.extend(names("devDependencies"));
    }
    for dep in deps {
        if parents.contains(&dep) {
            continue;
        }
        let Some(dep_manifest) = dep_manifest_path(&dep, manifest) else {
            continue;
        };
        let Some(dep_json) = read_json(&dep_manifest) else {
            continue;
        };
        if !found.contains(&dep) {
            if !is_framework_pkg(&dep_json)? {
                continue;
            }
            found.push(dep.clone());
        }
        let mut chain = parents.to_vec();
        chain.push(dep);
        crawl(&dep_manifest, &dep_json, &chain, found)?;
    }
    Ok(())
}

/// start-plugin-core's `isFrameworkPkgByJson`. A `peerDependencies` that is
/// neither absent, null nor an object throws under its `in`, and the
/// evaluation with it.
fn is_framework_pkg(json: &Value) -> Result<bool, String> {
    match json.get("peerDependencies") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(false),
        Some(Value::Object(peers)) => Ok(peers.contains_key("@tanstack/react-start")
            || peers.contains_key("@tanstack/start-client-core")),
        Some(Value::Array(_)) => Ok(false),
        Some(Value::String(s)) if s.is_empty() => Ok(false),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => Ok(false),
        Some(_) => Err("a peerDependencies field that is no object fails the crawl".into()),
    }
}

/// vitefu's `findDepPkgJsonPath`: `node_modules/<dep>/package.json` up from
/// the importing package's manifest, by its real path.
fn dep_manifest_path(dep: &str, manifest: &Path) -> Option<PathBuf> {
    manifest.ancestors().skip(1).find_map(|dir| {
        let path = dir.join("node_modules").join(dep).join("package.json");
        path.exists().then(|| path.canonicalize().ok()).flatten()
    })
}

fn read_json(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)).ok()
}

/// What the accepted config says.
#[derive(Default)]
struct PackageConfig {
    /// `tanstackStart.server.entry`, when given.
    server_entry: Option<String>,
}

/// `tanstackStart()`'s options the readers accept: the package's config
/// takes `server.entry` alone (its `defineConfig` merges the rest under
/// its own, which only evaluation reads); a plain config these.
#[derive(Default, Debug, PartialEq)]
pub(super) struct StartOptions {
    /// `server.entry`: the server entry's file name under `src`.
    pub(super) server_entry: Option<String>,
    /// `importProtection.behavior` as a string (`"error"` or `"mock"`),
    /// the dev server's and a build's alike.
    pub(super) behavior: Option<String>,
    /// `importProtection.client.files`, string patterns.
    pub(super) client_files: Option<Vec<String>>,
    /// `importProtection.client.specifiers`, string patterns.
    pub(super) client_specifiers: Option<Vec<String>>,
}

fn read_config(source: &str, file: &Path) -> Option<PackageConfig> {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(file).ok()?;
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return None;
    }
    let mut define_config: Option<String> = None;
    let mut config = None;
    for statement in &parsed.program.body {
        match statement {
            Statement::ImportDeclaration(import) => {
                if import.import_kind.is_type() {
                    continue;
                }
                if import.source.value.as_str()? != CONFIG_PACKAGE || define_config.is_some() {
                    return None;
                }
                let [ImportDeclarationSpecifier::ImportSpecifier(specifier)] =
                    import.specifiers.as_deref()?.as_slice()
                else {
                    return None;
                };
                let ModuleExportName::IdentifierName(name) = &specifier.imported else {
                    return None;
                };
                if name.name != "defineConfig" {
                    return None;
                }
                define_config = Some(specifier.local.name.to_string());
            }
            Statement::ExportDefaultDeclaration(export) if config.is_none() => {
                let Expression::CallExpression(call) = export.declaration.as_expression()? else {
                    return None;
                };
                let Expression::Identifier(callee) = &call.callee else {
                    return None;
                };
                if callee.name != define_config.as_deref()? {
                    return None;
                }
                config = Some(match call.arguments.as_slice() {
                    [] => PackageConfig::default(),
                    [Argument::ObjectExpression(options)] => read_options(options)?,
                    _ => return None,
                });
            }
            _ => return None,
        }
    }
    config
}

/// `{}` or `{ tanstackStart: { server: { entry: "<name>" } } }`, each object
/// allowed to leave its one key out.
fn read_options(options: &ObjectExpression) -> Option<PackageConfig> {
    let Some(start) = only_key(options, "tanstackStart")? else {
        return Some(PackageConfig::default());
    };
    let start = read_start_options(start)?;
    (start
        == StartOptions {
            server_entry: start.server_entry.clone(),
            ..StartOptions::default()
        })
    .then_some(PackageConfig {
        server_entry: start.server_entry,
    })
}

/// `tanstackStart()`'s options object: `server: { entry: "<name>" }` and
/// `importProtection: { behavior: "<error|mock>", client: { files: [...],
/// specifiers: [...] } }`, each object allowed to leave a key out, with no
/// other key (a `srcDirectory`, a router option, a prerender: evaluation's).
pub(super) fn read_start_options(options: &ObjectExpression) -> Option<StartOptions> {
    let mut start = StartOptions::default();
    for (key, value) in properties(options)? {
        let Expression::ObjectExpression(inner) = value else {
            return None;
        };
        match key.as_str() {
            "server" => {
                for (key, value) in properties(inner)? {
                    let ("entry", Expression::StringLiteral(text)) = (key.as_str(), value) else {
                        return None;
                    };
                    start.server_entry = Some(entry_name(text.value.as_str()?)?.to_string());
                }
            }
            "importProtection" => {
                for (key, value) in properties(inner)? {
                    match (key.as_str(), value) {
                        ("behavior", Expression::StringLiteral(text)) => {
                            let behavior = text.value.as_str()?;
                            if !matches!(behavior, "error" | "mock") {
                                return None;
                            }
                            start.behavior = Some(behavior.to_string());
                        }
                        ("client", Expression::ObjectExpression(client)) => {
                            for (key, value) in properties(client)? {
                                let Expression::ArrayExpression(list) = value else {
                                    return None;
                                };
                                let texts = list
                                    .elements
                                    .iter()
                                    .map(|element| match element.as_expression()? {
                                        Expression::StringLiteral(s) => {
                                            s.value.as_str().map(str::to_string)
                                        }
                                        _ => None,
                                    })
                                    .collect::<Option<Vec<_>>>()?;
                                match key.as_str() {
                                    "files" => start.client_files = Some(texts),
                                    "specifiers" => start.client_specifiers = Some(texts),
                                    _ => return None,
                                }
                            }
                        }
                        _ => return None,
                    }
                }
            }
            _ => return None,
        }
    }
    Some(start)
}

/// The object under `key` when `obj` has that key alone, None of an empty
/// object, and a decline (outer None) of anything else.
fn only_key<'a, 'b>(
    obj: &'b ObjectExpression<'a>,
    key: &str,
) -> Option<Option<&'b ObjectExpression<'a>>> {
    let props = properties(obj)?;
    match props.as_slice() {
        [] => Some(None),
        [(name, Expression::ObjectExpression(inner))] if name == key => Some(Some(inner)),
        _ => None,
    }
}

/// An entry name whose resolution is a path join: a file name without a
/// directory part, URL syntax or a leading dot.
fn entry_name(name: &str) -> Option<&str> {
    let plain = !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    plain.then_some(name)
}

#[cfg(test)]
mod tests {
    use super::{
        applies, devtools_client_package, devtools_dependency, escape_glob_path, is_sandbox,
        plugin_count, read_config, supabase_ssr_define, LeavesOut, Packages, CONFIG_PACKAGE,
        CONFIG_PACKAGE_VERSIONS, DEVTOOLS_VITE, PACKAGE_OPTIMIZE_INCLUDE, PLAIN_ROUTER_PLUGIN,
        PLUGIN_REACT, REACT_START, ROUTER_GENERATOR, ROUTER_PLUGIN, START_DEDUPE,
        START_PLUGIN_CORE, TAILWIND_VITE, TSCONFIG_PATHS, VITE,
    };
    use crate::plugins::static_config::read_static;
    use std::path::{Path, PathBuf};

    /// A `node_modules` under `root` holding each pinned package's
    /// package.json at the template's version, but for `overrides`; a
    /// package overridden to an empty string gets no version field.
    fn install(root: &Path, overrides: &[(&str, &str)]) {
        let pins = [
            ("vite", VITE),
            (CONFIG_PACKAGE, "2.28.0"),
            ("@tanstack/react-start", REACT_START),
            ("@tanstack/start-plugin-core", START_PLUGIN_CORE),
            ("@tanstack/router-plugin", ROUTER_PLUGIN),
            ("@tanstack/router-generator", ROUTER_GENERATOR),
            ("@vitejs/plugin-react", PLUGIN_REACT),
            ("@tanstack/devtools-vite", DEVTOOLS_VITE),
            ("@tailwindcss/vite", TAILWIND_VITE),
            ("vite-tsconfig-paths", TSCONFIG_PATHS),
        ];
        for (name, version) in pins {
            let version = overrides
                .iter()
                .find(|(n, _)| *n == name)
                .map_or(version, |(_, v)| *v);
            let dir = root.join("node_modules").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let json = if version.is_empty() {
                format!("{{ \"name\": \"{name}\" }}\n")
            } else {
                format!("{{ \"name\": \"{name}\", \"version\": \"{version}\" }}\n")
            };
            std::fs::write(dir.join("package.json"), json).unwrap();
        }
    }

    /// `check_pins` over an install with these overrides.
    fn pins(overrides: &[(&str, &str)]) -> Result<LeavesOut, String> {
        let dir = tempfile::tempdir().unwrap();
        install(dir.path(), overrides);
        Packages::locate(dir.path()).unwrap().check_pins()
    }

    fn leaves_out(version: &str) -> LeavesOut {
        CONFIG_PACKAGE_VERSIONS
            .iter()
            .find(|(v, _)| *v == version)
            .map(|(_, leaves_out)| *leaves_out)
            .unwrap_or_else(|| panic!("{version} is not in the table"))
    }

    fn read(config: &str) -> Option<Option<String>> {
        read_config(config, Path::new("/app/vite.config.ts")).map(|c| c.server_entry)
    }

    // A config the Rust readers accept boots with no plugin host, where oj's
    // splitter runs with no gate to send the routes to Start's: every
    // router-plugin the readers pin must be one the splitter's port follows
    // (`route_split_gate::NATIVE_ROUTE_SPLIT_MINORS`).
    #[test]
    fn the_pinned_router_plugins_are_inside_the_split_gate() {
        for version in PLAIN_ROUTER_PLUGIN.iter().chain([&ROUTER_PLUGIN]) {
            assert!(
                super::super::route_split_gate::native_route_split_version(version),
                "the readers pin @tanstack/router-plugin {version}, outside the splitter's gate"
            );
        }
    }

    #[test]
    fn the_accepted_configs() {
        let import = "import { defineConfig } from \"@lovable.dev/vite-tanstack-config\";\n";
        assert_eq!(
            read(&format!("{import}export default defineConfig();")),
            Some(None)
        );
        assert_eq!(
            read(&format!("{import}export default defineConfig({{}});")),
            Some(None)
        );
        assert_eq!(
            read(&format!(
                "// a comment\n{import}export default defineConfig({{ tanstackStart: {{ server: {{ entry: \"server\" }} }} }});"
            )),
            Some(Some("server".to_string()))
        );
        assert_eq!(
            read(&format!(
                "{import}export default defineConfig({{ tanstackStart: {{}} }});"
            )),
            Some(None)
        );
        assert_eq!(
            read(&format!(
                "import type {{ X }} from \"vite\";\n{import}export default defineConfig();"
            )),
            Some(None),
            "a type import is erased"
        );
        assert_eq!(
            read("import { defineConfig as dc } from \"@lovable.dev/vite-tanstack-config\";\nexport default dc();"),
            Some(None),
            "the binding's local name"
        );
    }

    #[test]
    fn a_config_that_imports_the_package_is_the_readers() {
        let dir = tempfile::tempdir().unwrap();
        let write = |text: &str| {
            let path = dir.path().join("vite.config.ts");
            std::fs::write(&path, text).unwrap();
            path
        };
        assert!(applies(&write(
            "import { defineConfig } from \"@lovable.dev/vite-tanstack-config\";\nexport default defineConfig();"
        )));
        assert!(applies(&write(
            "import { defineConfig } from '@lovable.dev/vite-tanstack-config';\nexport default defineConfig();"
        )));
        assert!(
            !applies(&write(
                "// replaces @lovable.dev/vite-tanstack-config\nimport { defineConfig } from \"vite\";\nexport default defineConfig({});"
            )),
            "a mention outside an import leaves the literal reader its config"
        );
        assert!(!applies(&dir.path().join("missing.ts")));
    }

    #[test]
    fn the_declined_configs() {
        let import = "import { defineConfig } from \"@lovable.dev/vite-tanstack-config\";\n";
        for config in [
            "import { defineConfig } from \"vite\";\nexport default defineConfig({});",
            &format!("{import}export default defineConfig({{ nitro: false }});"),
            &format!("{import}export default defineConfig({{ tanstackStart: {{ srcDirectory: \"app\" }} }});"),
            &format!("{import}export default defineConfig({{ tanstackStart: {{ server: {{ entry: \"../server\" }} }} }});"),
            &format!("{import}export default defineConfig({{ tanstackStart: {{ server: {{ entry: \"api/server\" }} }} }});"),
            &format!("{import}export default defineConfig({{ tanstackStart: {{ server: {{ entry: name }} }} }});"),
            &format!("{import}export default defineConfig({{ tanstackStart: {{ server: {{ entry: \"server\", base: \"/\" }} }} }});"),
            &format!("{import}export default defineConfig({{ tanstackStart: {{ importProtection: {{ behavior: \"error\" }} }} }});"),
            &format!("{import}export default defineConfig(() => ({{}}));"),
            &format!("{import}export default defineConfig({{}}, {{}});"),
            &format!("{import}const o = {{}};\nexport default defineConfig(o);"),
            &format!("{import}export default {{}};"),
            &format!("{import}import react from \"@vitejs/plugin-react\";\nexport default defineConfig();"),
            &format!("{import}{import}export default defineConfig();"),
            "export default defineConfig();",
        ] {
            assert_eq!(read(config), None, "must decline:\n{config}");
        }
    }

    #[test]
    fn glob_escaping_is_tinyglobbys() {
        assert_eq!(
            escape_glob_path("/a/node_modules/@scope/pkg/x.tsx"),
            "/a/node_modules/@scope/pkg/x.tsx"
        );
        assert_eq!(
            escape_glob_path("/a/app (1)/src/router.tsx"),
            "/a/app \\(1\\)/src/router.tsx"
        );
        assert_eq!(escape_glob_path("/a/[id]/x.ts"), "/a/\\[id\\]/x.ts");
        assert_eq!(escape_glob_path("!x/y"), "\\!x/y");
        assert_eq!(escape_glob_path("/a/@(b)/c"), "/a/\\@\\(b\\)/c");
        assert_eq!(
            escape_glob_path("/a/\\b"),
            "/a/\\\\b",
            "a backslash before a plain character is doubled"
        );
        assert_eq!(
            escape_glob_path("/a/\\(b"),
            "/a/\\(b",
            "an escaped character stays as it is"
        );
    }

    #[test]
    fn the_sandbox_is_the_config_packages() {
        let vars = |set: &'static [(&'static str, &'static str)]| {
            move |key: &str| set.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
        };
        assert!(is_sandbox(vars(&[("LOVABLE_SANDBOX", "1")])));
        assert!(!is_sandbox(vars(&[("LOVABLE_SANDBOX", "true")])));
        assert!(is_sandbox(vars(&[("DEV_SERVER__PROJECT_PATH", "/p")])));
        assert!(!is_sandbox(vars(&[("DEV_SERVER__PROJECT_PATH", "")])));
        assert!(!is_sandbox(vars(&[])));
    }

    #[test]
    /// The count a host runs, for an app that keeps one (a devtools client
    /// package among its dependencies).
    fn the_plugin_count_follows_what_the_package_leaves_out() {
        let vars = |set: &'static [(&'static str, &'static str)]| {
            move |key: &str| set.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
        };
        let version = leaves_out;
        let (none, both) = (version("2.28.0"), version("2.30.0"));
        assert_eq!(version("2.28.1"), none);
        assert_eq!(version("2.30.1"), both, "2.30.1 adds to a build only");
        assert_eq!(version("2.31.0"), both, "2.31.0 adds to a build only");
        assert_eq!(
            version("2.29.0"),
            LeavesOut {
                bridge: true,
                assets_proxy: false
            }
        );
        let native = &[
            ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
            ("LOVABLE_ASSETS_PROXY", "native"),
        ];

        // Without the markers every version lists the same plugins.
        assert_eq!(plugin_count(false, false, none, true, vars(&[])), 42);
        assert_eq!(plugin_count(false, false, both, true, vars(&[])), 42);
        assert_eq!(plugin_count(true, false, both, true, vars(&[])), 44);
        assert_eq!(plugin_count(true, true, both, true, vars(&[])), 45);

        // A version before the markers lists the plugins whatever they say.
        assert_eq!(plugin_count(true, false, none, true, vars(native)), 44);
        // 2.29.0 leaves the bridge out, the assets proxy stays.
        assert_eq!(
            plugin_count(true, false, version("2.29.0"), true, vars(native)),
            43
        );
        // 2.30.0 leaves both out; the bridge is a sandbox plugin, the assets
        // proxy is listed in every serve.
        assert_eq!(plugin_count(true, false, both, true, vars(native)), 42);
        assert_eq!(plugin_count(true, true, both, true, vars(native)), 43);
        assert_eq!(plugin_count(false, false, both, true, vars(native)), 41);
        // The assets proxy alone, inside a sandbox: the bridge stays.
        assert_eq!(
            plugin_count(
                true,
                false,
                both,
                true,
                vars(&[("LOVABLE_ASSETS_PROXY", "native")])
            ),
            43
        );
        // 2.29.0 outside a sandbox: no bridge to leave out, the assets
        // proxy not yet.
        assert_eq!(
            plugin_count(false, false, version("2.29.0"), true, vars(native)),
            42
        );
        assert_eq!(
            plugin_count(
                true,
                false,
                both,
                true,
                vars(&[("LOVABLE_DEV_SERVER_BRIDGE", "native")])
            ),
            43
        );
        // Only the value `native` says the dev server carries the work.
        assert_eq!(
            plugin_count(
                true,
                false,
                both,
                true,
                vars(&[("LOVABLE_DEV_SERVER_BRIDGE", "1")])
            ),
            44
        );
    }

    #[test]
    fn no_plugin_runs_on_a_host_when_the_dev_server_does_every_plugins_work() {
        let vars = |set: &'static [(&'static str, &'static str)]| {
            move |key: &str| set.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
        };
        let (none, both) = (leaves_out("2.28.0"), leaves_out("2.30.0"));
        let native = &[
            ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
            ("LOVABLE_ASSETS_PROXY", "native"),
        ];
        // Outside a sandbox, whatever the env and the package version say.
        assert_eq!(plugin_count(false, false, none, false, vars(&[])), 0);
        assert_eq!(plugin_count(false, false, both, false, vars(native)), 0);
        // A sandbox's dev-server bridge is the package's until the env says
        // the dev server carries it, whatever the package version (the
        // package of a version before the marker lists its own too, which a
        // host would run beside the dev server's).
        assert_eq!(plugin_count(true, false, both, false, vars(&[])), 44);
        assert_eq!(plugin_count(true, true, both, false, vars(&[])), 45);
        assert_eq!(
            plugin_count(
                true,
                true,
                both,
                false,
                vars(&[("LOVABLE_ASSETS_PROXY", "native")])
            ),
            44
        );
        assert_eq!(
            plugin_count(
                true,
                false,
                both,
                false,
                vars(&[("LOVABLE_DEV_SERVER_BRIDGE", "native")])
            ),
            0
        );
        assert_eq!(plugin_count(true, true, none, false, vars(native)), 0);
        assert_eq!(
            plugin_count(
                true,
                false,
                both,
                false,
                vars(&[("LOVABLE_DEV_SERVER_BRIDGE", "1")])
            ),
            44
        );
        // A devtools client package in the app keeps the host.
        assert_eq!(plugin_count(false, false, none, true, vars(&[])), 42);
        assert_eq!(plugin_count(true, true, both, true, vars(native)), 43);
    }

    #[test]
    fn the_sandboxes_supabase_values_are_the_ssr_environments_define() {
        let vars = |set: &'static [(&'static str, &'static str)]| {
            move |key: &str| set.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
        };
        let set = &[
            ("SUPABASE_URL", "http://127.0.0.1:54321"),
            ("SUPABASE_ANON_KEY", "anon \"key\""),
            ("SUPABASE_PUBLISHABLE_KEY", ""),
            ("VITE_SUPABASE_URL", "https://client.example"),
        ];
        let define = supabase_ssr_define(true, vars(set));
        assert_eq!(
            serde_json::Value::Object(define),
            serde_json::json!({
                "import.meta.env.VITE_SUPABASE_URL": "\"http://127.0.0.1:54321\"",
                "import.meta.env.VITE_SUPABASE_ANON_KEY": "\"anon \\\"key\\\"\"",
            })
        );
        // Outside a sandbox the package lists no such plugin; nor with no
        // value set.
        assert!(supabase_ssr_define(false, vars(set)).is_empty());
        assert!(supabase_ssr_define(true, vars(&[("SUPABASE_URL", "")])).is_empty());
        assert!(supabase_ssr_define(true, vars(&[])).is_empty());
    }

    #[test]
    fn a_devtools_client_package_among_the_dependencies_keeps_the_host() {
        for name in [
            "@tanstack/react-devtools",
            "@tanstack/solid-devtools",
            "@tanstack/devtools",
            "@tanstack/devtools-event-bus",
            "@tanstack/devtools-event-client",
            "@tanstack/react-router-devtools",
            "@tanstack/event-bus",
        ] {
            assert!(devtools_client_package(name), "{name}");
        }
        for name in [
            "@tanstack/devtools-vite",
            "@tanstack/devtools-bundler-core",
            "@tanstack/react-start",
            "@tanstack/react-router",
            "react-devtools",
            "@lovable.dev/vite-tanstack-config",
        ] {
            assert!(!devtools_client_package(name), "{name}");
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(!devtools_dependency(root), "no package.json");
        let write = |json: &str| std::fs::write(root.join("package.json"), json).unwrap();
        write(
            r#"{ "dependencies": { "@tanstack/react-start": "1.168.61", "react": "19.2.0" }, "devDependencies": { "@tanstack/devtools-vite": "0.8.3", "vite": "8.1.7" } }"#,
        );
        assert!(!devtools_dependency(root), "the plugin's side alone");
        write(r#"{ "dependencies": { "@tanstack/react-devtools": "0.9.0" } }"#);
        assert!(devtools_dependency(root));
        write(r#"{ "devDependencies": { "@tanstack/devtools-event-bus": "0.3.0" } }"#);
        assert!(devtools_dependency(root));
        write("not json");
        assert!(!devtools_dependency(root));
    }

    /// A devtools client package the app reaches through a dependency keeps
    /// the host too: the devtools transform rewrites the client's modules
    /// wherever an import brings them into the bundle.
    #[test]
    fn a_devtools_client_reached_through_a_dependency_keeps_the_host() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let manifest = |dir: &Path, name: &str, fields: &str| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(
                dir.join("package.json"),
                format!("{{ \"name\": \"{name}\", \"version\": \"1.0.0\"{fields} }}"),
            )
            .unwrap();
        };
        let node_modules = root.join("node_modules");

        // The plugin's own dependency on the devtools client, hoisted as
        // every install hoists it: the plugin's side, not the app's.
        manifest(
            root,
            "app",
            concat!(
                r#", "dependencies": { "@tanstack/react-start": "1.168.61", "ui": "1.0.0" }"#,
                r#", "devDependencies": { "@tanstack/devtools-vite": "0.8.3" }"#
            ),
        );
        manifest(
            &node_modules.join("@tanstack/devtools-vite"),
            "@tanstack/devtools-vite",
            concat!(
                r#", "dependencies": { "@tanstack/devtools-client": "0.0.8""#,
                r#", "@tanstack/devtools-event-bus": "0.4.2" }"#
            ),
        );
        manifest(
            &node_modules.join("@tanstack/devtools-client"),
            "@tanstack/devtools-client",
            "",
        );
        manifest(
            &node_modules.join("@tanstack/devtools-event-bus"),
            "@tanstack/devtools-event-bus",
            "",
        );
        manifest(
            &node_modules.join("@tanstack/react-start"),
            "@tanstack/react-start",
            concat!(
                r#", "dependencies": { "@tanstack/react-router": "1.170.42" }"#,
                r#", "peerDependencies": { "@tanstack/react-router-devtools": ">=1.0.0" }"#
            ),
        );
        manifest(
            &node_modules.join("@tanstack/react-router"),
            "@tanstack/react-router",
            "",
        );
        // A workspace package, linked in as npm links it, with no devtools.
        manifest(
            &root.join("packages/ui"),
            "ui",
            r#", "dependencies": { "kit": "1.0.0" }"#,
        );
        symlink(root.join("packages/ui"), node_modules.join("ui")).unwrap();
        manifest(&node_modules.join("kit"), "kit", "");
        assert!(
            !devtools_dependency(root),
            "the installed client alone, the plugin's dependency, is no reason for a host"
        );

        // The workspace package depends on the devtools (not installed:
        // the manifest names it, and nothing imports it before a host runs).
        manifest(
            &root.join("packages/ui"),
            "ui",
            r#", "dependencies": { "kit": "1.0.0", "@tanstack/react-devtools": "0.9.0" }"#,
        );
        assert!(devtools_dependency(root), "through the workspace package");

        // Through a regular dependency's dependency, in a pnpm store: the
        // app's link leads into the store, where the package's own
        // dependencies are its siblings, not the root's.
        manifest(
            &root.join("packages/ui"),
            "ui",
            r#", "dependencies": { "kit": "1.0.0" }"#,
        );
        let store = node_modules.join(".pnpm");
        std::fs::remove_dir_all(node_modules.join("kit")).unwrap();
        manifest(
            &store.join("kit@1.0.0/node_modules/kit"),
            "kit",
            r#", "dependencies": { "widgets": "2.0.0" }"#,
        );
        symlink(
            store.join("kit@1.0.0/node_modules/kit"),
            node_modules.join("kit"),
        )
        .unwrap();
        manifest(
            &store.join("widgets@2.0.0/node_modules/widgets"),
            "widgets",
            r#", "optionalDependencies": { "@tanstack/devtools": "0.10.0" }"#,
        );
        symlink(
            store.join("widgets@2.0.0/node_modules/widgets"),
            store.join("kit@1.0.0/node_modules/widgets"),
        )
        .unwrap();
        assert!(devtools_dependency(root), "through the pnpm store");

        // A dependency cycle ends the walk; a peer dependency is not followed.
        manifest(
            &store.join("widgets@2.0.0/node_modules/widgets"),
            "widgets",
            concat!(
                r#", "dependencies": { "kit": "1.0.0" }"#,
                r#", "peerDependencies": { "@tanstack/devtools": "0.10.0" }"#
            ),
        );
        symlink(
            store.join("kit@1.0.0/node_modules/kit"),
            store.join("widgets@2.0.0/node_modules/kit"),
        )
        .unwrap();
        assert!(!devtools_dependency(root));

        // The config package fixture, when installed: the devtools client
        // sits in its node_modules as the plugin's dependency, and its app
        // depends on no devtools, so no host runs for it (start_without_host).
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../e2e/fixtures/start-config-package");
        if fixture
            .join("node_modules/@tanstack/devtools-client")
            .is_dir()
        {
            assert!(!devtools_dependency(&fixture), "the fixture keeps no host");
        }
    }

    #[test]
    fn the_version_table_is_ordered_and_leaves_out_more_as_it_goes() {
        let parsed: Vec<Vec<u64>> = CONFIG_PACKAGE_VERSIONS
            .iter()
            .map(|(version, _)| version.split('.').map(|n| n.parse().unwrap()).collect())
            .collect();
        assert!(
            parsed.windows(2).all(|pair| pair[0] < pair[1]),
            "ascending and distinct, so the declined reason lists them in order"
        );
        assert!(parsed.iter().all(|v| v.len() == 3), "plain semver triples");
        // The package's history to date, not a rule: a version that took a
        // check back, or left the assets proxy out alone, would be a new
        // row and a new case here.
        let out: Vec<(bool, bool)> = CONFIG_PACKAGE_VERSIONS
            .iter()
            .map(|(_, l)| (l.bridge, l.assets_proxy))
            .collect();
        assert!(
            out.windows(2)
                .all(|pair| pair[0].0 <= pair[1].0 && pair[0].1 <= pair[1].1),
            "so far a plugin a version leaves out stays out in the next: {out:?}"
        );
        assert!(
            out.iter().all(|(bridge, assets)| bridge >= assets),
            "so far the bridge went first (2.29.0), the assets proxy after (2.30.0): {out:?}"
        );
    }

    #[test]
    fn each_accepted_config_package_version_says_what_it_leaves_out() {
        for (version, expected) in CONFIG_PACKAGE_VERSIONS {
            assert_eq!(
                pins(&[(CONFIG_PACKAGE, version)]),
                Ok(expected),
                "config package {version}"
            );
        }
        assert_eq!(
            pins(&[]).unwrap(),
            LeavesOut {
                bridge: false,
                assets_proxy: false
            },
            "the template's own install"
        );
    }

    #[test]
    fn a_config_package_version_outside_the_table_is_declined_with_the_accepted_ones() {
        // Before the first, after the last, between two (a patch the table
        // does not know), a prerelease, a short and a prefixed form.
        for version in [
            "2.27.3",
            "2.32.0",
            "3.0.0",
            "2.28.2",
            "2.29.1",
            "2.30.2",
            "2.31.1",
            "2.31.0-rc.1",
            "2.31",
            "v2.31.0",
        ] {
            let reason = pins(&[(CONFIG_PACKAGE, version)]).unwrap_err();
            assert_eq!(
                reason,
                format!(
                    "{CONFIG_PACKAGE} {version} installed, \
                     the template is for 2.28.0, 2.28.1, 2.29.0, 2.30.0, 2.30.1 or 2.31.0"
                ),
                "{version}: the reason names the package, its version and the accepted ones"
            );
        }
    }

    #[test]
    fn a_config_package_without_a_version_is_declined() {
        let reason = pins(&[(CONFIG_PACKAGE, "")]).unwrap_err();
        assert_eq!(
            reason,
            format!("{CONFIG_PACKAGE}'s package.json has no readable version")
        );
    }

    #[test]
    fn the_other_pins_still_hold_under_an_accepted_config_package_version() {
        for version in ["2.28.0", "2.31.0"] {
            let reason = pins(&[(CONFIG_PACKAGE, version), ("vite", "8.0.0")]).unwrap_err();
            assert_eq!(
                reason, "vite 8.0.0 installed, the template is for 8.1.7",
                "config package {version}"
            );
            let reason = pins(&[
                (CONFIG_PACKAGE, version),
                ("@tanstack/devtools-vite", "0.8.4"),
            ])
            .unwrap_err();
            assert_eq!(
                reason, "@tanstack/devtools-vite 0.8.4 installed, the template is for 0.8.3",
                "config package {version}"
            );
            let reason =
                pins(&[(CONFIG_PACKAGE, version), ("@tanstack/router-plugin", "")]).unwrap_err();
            assert_eq!(
                reason, "@tanstack/router-plugin's package.json has no readable version",
                "config package {version}"
            );
        }
    }

    #[test]
    fn a_missing_pinned_package_is_not_located() {
        // `read_static` locates before it checks versions, so a missing
        // package is the reason whatever the versions of the rest.
        let dir = tempfile::tempdir().unwrap();
        install(dir.path(), &[(CONFIG_PACKAGE, "2.31.0"), ("vite", "8.0.0")]);
        std::fs::remove_dir_all(dir.path().join("node_modules/@tailwindcss/vite")).unwrap();
        let missing = |root: &Path| Packages::locate(root).map(|_| ()).unwrap_err();
        assert_eq!(missing(dir.path()), "@tailwindcss/vite not installed");
        std::fs::remove_dir_all(dir.path().join("node_modules").join(CONFIG_PACKAGE)).unwrap();
        assert_eq!(
            missing(dir.path()),
            format!("{CONFIG_PACKAGE} not installed")
        );
    }

    /// A root a plain `tanstackStart()` config reads on: the pinned
    /// packages installed (the config package among them, unused), a router
    /// entry and a routes directory.
    fn plain_root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        install(&root, &[]);
        std::fs::create_dir_all(root.join("node_modules/vite/dist/client")).unwrap();
        std::fs::create_dir_all(root.join("src/routes")).unwrap();
        std::fs::write(root.join("src/router.tsx"), "export {};\n").unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        (dir, root)
    }

    const PLAIN_IMPORTS: &str = "import path from \"node:path\";\n\
        import { defineConfig } from \"vite\";\n\
        import { tanstackStart } from \"@tanstack/react-start/plugin/vite\";\n\
        import react from \"@vitejs/plugin-react\";\n\
        import tailwindcss from \"@tailwindcss/vite\";\n\
        import tsConfigPaths from \"vite-tsconfig-paths\";\n";

    /// A bare plain config: the template less what the config package adds
    /// to a Start app's config.
    #[test]
    fn a_plain_config_is_the_template_less_the_packages_additions() {
        let (_dir, root) = plain_root();
        let config = root.join("vite.config.ts");
        std::fs::write(
            &config,
            format!("{PLAIN_IMPORTS}export default defineConfig({{ plugins: [tanstackStart(), react()] }});\n"),
        )
        .unwrap();
        let out = read_static(&root, &config, "serve", "development").unwrap();
        let template: serde_json::Value = serde_json::from_str(super::TEMPLATE).unwrap();
        assert_eq!(out["port"], 5173);
        assert_eq!(out["host"], serde_json::Value::Null);
        assert_eq!(out["allowedHosts"], serde_json::json!([]));
        assert_eq!(out["preview"].get("host"), None);
        assert_eq!(out["preview"]["allowedHosts"], serde_json::json!([]));
        assert_eq!(out["preview"]["strictPort"], false);
        assert_eq!(out["serverFlags"]["strictPort"], false);
        assert_eq!(out["serverFlags"].get("hmr"), None);
        assert_eq!(out["dedupe"], serde_json::json!([]));
        assert_eq!(out["clientDedupe"], serde_json::json!(START_DEDUPE));
        assert_eq!(out["ssrDedupe"], serde_json::json!(START_DEDUPE));
        let include = out["optimizeDeps"]["include"].as_array().unwrap();
        let template_include = template["optimizeDeps"]["include"].as_array().unwrap();
        assert_eq!(include, &template_include[PACKAGE_OPTIMIZE_INCLUDE.len()..]);
        assert_eq!(
            out["css"],
            serde_json::json!({ "transformer": "postcss", "preprocessorMaxWorkers": true, "devSourcemap": false })
        );
        assert_eq!(out["resolve"]["tsconfigPathsPlugin"], false);
        assert_eq!(out["resolve"]["tsconfigPathsStandIn"], false);
        assert_eq!(
            out["resolve"]["tsconfigPathsProjects"],
            serde_json::Value::Null
        );
        assert_eq!(out["alias"].get("@"), None);
        assert!(out["alias"]["#tanstack-router-entry"]
            .as_str()
            .unwrap()
            .ends_with("/src/router.tsx"));
        assert_eq!(out["define"], template["define"], "Start's TSS pairs alone");
        let protection = &out["startImportProtection"];
        assert_eq!(protection["version"], START_PLUGIN_CORE);
        assert_eq!(protection["devBehavior"], "mock");
        assert_eq!(protection["client"]["files"], serde_json::Value::Null);
        assert_eq!(protection["client"]["specifiers"], serde_json::Value::Null);
        assert_eq!(
            out["activePlugins"], 0,
            "Start's import check under \"mock\" is the dev server's own"
        );
        assert_eq!(out["sourceTags"], serde_json::Value::Null);
        assert_eq!(out["reactRefresh"], true);
        assert_eq!(out["editorHmrGate"], false);
        assert_eq!(out["watchIgnored"], serde_json::Value::Null);
        assert_eq!(out["environments"]["ssr"].get("define"), None);
        assert_eq!(
            out["startRouter"]["options"]["quoteStyle"],
            template["startRouter"]["options"]["quoteStyle"]
        );
        assert_eq!(
            out["startRouter"]["options"]["tmpDir"],
            root.join(".tanstack/tmp").to_str().unwrap()
        );
    }

    /// A plain config's own values land where the extractor puts them.
    #[test]
    fn a_plain_configs_values_land_where_the_extractor_puts_them() {
        let (_dir, root) = plain_root();
        std::fs::write(root.join("src/entry.ts"), "export {};\n").unwrap();
        let config = root.join("vite.config.ts");
        std::fs::write(
            &config,
            format!(
                "{PLAIN_IMPORTS}export default defineConfig(({{ mode }}) => ({{\n  \
                 server: {{ host: \"0.0.0.0\", port: 3000, hmr: {{ overlay: false }} }},\n  \
                 plugins: [\n    tsConfigPaths({{ projects: [\"./tsconfig.json\"] }}),\n    tailwindcss(),\n    \
                 tanstackStart({{\n      server: {{ entry: \"entry\" }},\n      \
                 importProtection: {{ behavior: \"error\", client: {{ files: [\"**/server/**\"], specifiers: [\"server-only\"] }} }},\n    }}),\n    \
                 mode === \"development\" && react(),\n  ].filter(Boolean),\n  \
                 resolve: {{ alias: {{ \"@\": path.resolve(__dirname, \"./src\") }}, dedupe: [\"react\", \"zod\"] }},\n}}));\n"
            ),
        )
        .unwrap();
        let out = read_static(&root, &config, "serve", "development").unwrap();
        assert_eq!(out["port"], 3000);
        assert_eq!(out["host"], "0.0.0.0");
        assert_eq!(
            out["allowedHosts"],
            serde_json::json!(["0.0.0.0", "0.0.0.0", "0.0.0.0", "0.0.0.0"])
        );
        assert_eq!(out["preview"]["host"], "0.0.0.0");
        assert_eq!(
            out["serverFlags"]["hmr"],
            serde_json::json!({ "overlay": false })
        );
        assert_eq!(out["dedupe"], serde_json::json!(["react", "zod"]));
        assert_eq!(
            out["clientDedupe"],
            serde_json::json!([
                "react",
                "zod",
                "react",
                "react-dom",
                "@tanstack/react-start",
                "@tanstack/react-router"
            ])
        );
        assert_eq!(out["resolve"]["tsconfigPathsPlugin"], true);
        assert_eq!(
            out["resolve"]["tsconfigPathsStandIn"], true,
            "no host runs the plugin: the dev server stands in for it"
        );
        assert_eq!(
            out["resolve"]["tsconfigPathsProjects"],
            serde_json::json!(["./tsconfig.json"]),
            "over the projects the config lists"
        );
        assert_eq!(out["alias"]["@"], root.join("src").to_str().unwrap());
        assert_eq!(
            out["alias"]["virtual:tanstack-start-server-entry"],
            root.join("src/entry.ts").to_str().unwrap()
        );
        let protection = &out["startImportProtection"];
        assert_eq!(protection["devBehavior"], "error");
        assert_eq!(
            protection["client"]["files"],
            serde_json::json!([{ "text": "**/server/**" }])
        );
        assert_eq!(
            protection["client"]["specifiers"],
            serde_json::json!([{ "text": "server-only" }])
        );
        assert_eq!(out["activePlugins"], 0);
    }

    /// The config package lists vite-tsconfig-paths with
    /// `projects: ["./tsconfig.json"]`: with no host (every plugin's work
    /// the dev server's own) the dev server stands in for it over that
    /// project; with a host (a devtools client package keeps one) the
    /// plugin runs there.
    #[test]
    fn the_package_shape_stands_in_for_tsconfig_paths_with_no_host() {
        let (_dir, root) = plain_root();
        let config = root.join("vite.config.ts");
        let source = format!(
            "import {{ defineConfig }} from \"{CONFIG_PACKAGE}\";\nexport default defineConfig();\n"
        );
        std::fs::write(&config, &source).unwrap();
        let out = super::read_source(&root, &config, &source, "serve", "development").unwrap();
        assert_eq!(out["activePlugins"], 0);
        assert_eq!(out["resolve"]["tsconfigPathsPlugin"], true);
        assert_eq!(out["resolve"]["tsconfigPathsStandIn"], true);
        assert_eq!(
            out["resolve"]["tsconfigPathsProjects"],
            serde_json::json!(["./tsconfig.json"])
        );
        std::fs::write(
            root.join("package.json"),
            r#"{ "dependencies": { "@tanstack/react-devtools": "0.1.0" } }"#,
        )
        .unwrap();
        let out = super::read_source(&root, &config, &source, "serve", "development").unwrap();
        assert_ne!(out["activePlugins"], 0);
        assert_eq!(out["resolve"]["tsconfigPathsPlugin"], true);
        assert_eq!(out["resolve"]["tsconfigPathsStandIn"], false);
    }

    /// The plain shape's pins: each package at one of the versions the
    /// parity test ran on, the two plugins only when the config lists them.
    #[test]
    fn the_plain_toolchain_pins_name_the_versions_held_equal() {
        let (_dir, root) = plain_root();
        let config = root.join("vite.config.ts");
        let read = |plugins: &str| {
            std::fs::write(
                &config,
                format!(
                    "{PLAIN_IMPORTS}export default defineConfig({{ plugins: [{plugins}] }});\n"
                ),
            )
            .unwrap();
            read_static(&root, &config, "serve", "development")
        };
        let bare = "tanstackStart(), react()";
        let relabel = |name: &str, version: &str| {
            let dir = root.join("node_modules").join(name);
            std::fs::write(
                dir.join("package.json"),
                format!("{{ \"name\": \"{name}\", \"version\": \"{version}\" }}\n"),
            )
            .unwrap();
        };
        assert!(read(bare).is_ok());
        for (name, version) in [
            ("vite", "8.4.0"),
            ("@vitejs/plugin-react", "6.1.2"),
            ("@tanstack/react-start", "1.169.4"),
            ("@tanstack/start-plugin-core", "1.171.55"),
            ("@tanstack/router-plugin", "1.168.48"),
            ("@tanstack/router-generator", "1.167.46"),
        ] {
            relabel(name, version);
            assert!(read(bare).is_ok(), "{name} {version}");
        }
        assert_eq!(
            read(bare).unwrap()["startImportProtection"]["version"],
            "1.171.55",
            "the installed start-plugin-core's version"
        );
        relabel("vite", "8.2.0");
        assert_eq!(
            read(bare).err().as_deref(),
            Some("vite 8.2.0 installed, the template is for 8.1.7, 8.3.5 or 8.4.0")
        );
        relabel("vite", "8.1.7");
        relabel("@tanstack/router-generator", "1.167.0");
        assert_eq!(
            read(bare).err().as_deref(),
            Some("@tanstack/router-generator 1.167.0 installed, the template is for 1.167.28, 1.167.41 or 1.167.46")
        );
        relabel("@tanstack/router-generator", "1.167.41");
        // The two plugins are checked when listed alone.
        relabel("@tailwindcss/vite", "4.2.0");
        assert!(read(bare).is_ok());
        assert_eq!(
            read("tailwindcss(), tanstackStart(), react()")
                .err()
                .as_deref(),
            Some("@tailwindcss/vite 4.2.0 installed, the template is for 4.3.5")
        );
        std::fs::remove_dir_all(root.join("node_modules/vite-tsconfig-paths")).unwrap();
        assert!(read(bare).is_ok());
        assert_eq!(
            read("tsConfigPaths(), tanstackStart(), react()")
                .err()
                .as_deref(),
            Some("vite-tsconfig-paths not installed")
        );
    }
}
