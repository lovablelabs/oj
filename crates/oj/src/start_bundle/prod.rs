// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! `oj build` for a TanStack Start app: the client bundle, the manifest that
//! points the server render at it, the server bundle (or, with
//! @cloudflare/vite-plugin, the Worker environment's bundle), the Node and
//! edge entrypoints around it, the public directory, and prerendered routes.
//!
//! Both bundles are fully self-contained (the framework's `#`-import seam
//! only resolves when the framework itself is bundled) and code-split (the
//! framework's server module uses top-level await, which one file cannot
//! always carry). They share one asset emitter, so the server render and the
//! browser agree on every `/assets/<hash>` URL.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use oj_server::rolldown_runtime::on_rolldown;
use rolldown::{BundlerBuilder, BundlerOptions, InputItem, OutputFormat, Platform, SourceMapType};
use rolldown_common::{AddonOutputOption, IsExternal};
use rolldown_plugin::__inner::{Pluginable, SharedPluginable};

use super::alias::AppAliasPlugin;
use super::assets::{AssetMode, Emitter, StartAssetsPlugin, Styles, WorkerBundler};
use super::cloudflare::{self, CloudflareWorkerPlugin};
use super::code::{CodeTarget, StartCodePlugin};
use super::errors::{unresolved_import_in, BundleError};
use super::facts::{fn_handle, js_regex, Facts};
use super::host::StartHostPlugin;
use super::hosts::{self, BundleHost};
use super::shims::NodeBuiltinShims;
use super::StartConfig;
use crate::build::EmitState;

/// The build options Vite applies to a Start app's bundles.
pub(crate) struct BuildOutput {
    /// `--out` / `build.outDir`.
    pub out_dir: PathBuf,
    /// `--emptyOutDir` / `build.emptyOutDir`, when either says (Vite's
    /// prepareOutDir rule applies otherwise).
    pub empty_out_dir: Option<bool>,
    /// The client environment's `build.sourcemap`: its own
    /// (`environments.client.build.sourcemap`), else the top level's. The
    /// client and server bundles resolve their environment's own (see
    /// `environment_minify` for the minifier), and a `?worker` bundle takes
    /// the client's, as Vite's worker plugin reads the worker environment's
    /// config, which is the client's.
    pub client_sourcemap: oj_config::Sourcemap,
    /// `build.prerender` routes.
    pub prerender: Vec<String>,
}

fn sourcemap(s: oj_config::Sourcemap) -> Option<SourceMapType> {
    match s {
        oj_config::Sourcemap::Off => None,
        oj_config::Sourcemap::File => Some(SourceMapType::File),
        oj_config::Sourcemap::Inline => Some(SourceMapType::Inline),
        oj_config::Sourcemap::Hidden => Some(SourceMapType::Hidden),
    }
}

/// rolldown's `minify` and `comments` for a bundle whose `build.minify`
/// resolved to `minify` / `minifier`. With `"esbuild"` rolldown's minifier
/// stays off and the plugin host's vite:esbuild-transpile minifies each
/// chunk in renderChunk, as Vite's build does; `false` is rolldown's
/// `'dce-only'`, as Vite maps it. Comments as Vite's output options set
/// them: none survive a minified build, all three kinds stay otherwise.
fn minify_options(
    minify: bool,
    minifier: oj_config::Minifier,
) -> (
    rolldown_common::RawMinifyOptions,
    rolldown_common::CommentsOptions,
) {
    let options = match minifier {
        oj_config::Minifier::Esbuild => rolldown_common::RawMinifyOptions::Bool(false),
        _ => crate::build::rolldown_minify(minify),
    };
    (options, crate::build::vite_output_comments(minify, false))
}

/// An environment's `build.minify`, as Vite resolves it per environment
/// (build.ts: a server consumer's default is `false`, the client's `'oxc'`,
/// and a top-level `build.minify` the user set reaches every environment).
/// The extracted config carries each environment's resolved value
/// (`environments.<name>.build.minify`); without one, the user's own
/// top-level `build.minify`, else the consumer's default. oj minified every
/// bundle off the top-level value: the Node server bundle and the
/// Cloudflare Worker lost their lines and comments where `vite build` keeps
/// them, and `environments.client.build.minify: false` left the client
/// minified.
fn environment_minify(
    start: &StartConfig,
    env_name: &str,
) -> (
    rolldown_common::RawMinifyOptions,
    rolldown_common::CommentsOptions,
) {
    let (minify, minifier) = super::environment_minify_setting(&start.config, env_name).unwrap_or(
        if env_name == "client" {
            (true, oj_config::Minifier::Oxc)
        } else {
            (false, oj_config::Minifier::Off)
        },
    );
    minify_options(minify, minifier)
}

/// A server environment's `build.sourcemap`, as Vite resolves it per
/// environment: the environment's own (`environments.<name>.build.sourcemap`)
/// before the top level's. A Cloudflare Worker environment with neither set
/// follows @cloudflare/vite-plugin's rule (its `getWorkerSourcemap`: the
/// wrangler config's `upload_source_maps`, else on, so stack traces read);
/// the plugin's config hook declares the value it resolved, which the
/// extraction carries as the environment's own, so the rule stands in only
/// for a config read without one. A Node server's default is off.
fn server_sourcemap(
    start: &StartConfig,
    env_name: &str,
    cloudflare: bool,
) -> Option<SourceMapType> {
    let setting =
        super::environment_sourcemap_setting(&start.config, env_name).unwrap_or(if cloudflare {
            oj_config::Sourcemap::File
        } else {
            oj_config::Sourcemap::Off
        });
    sourcemap(setting)
}

fn input(name: &str, path: &Path) -> InputItem {
    InputItem {
        name: Some(name.to_string()),
        import: path.to_string_lossy().into_owned(),
    }
}

/// The app's `external` for a client bundle (strings, RegExps, a function),
/// as Vite passes `build.rolldownOptions.external` to the build. `kept`, when
/// given, collects the specifiers the function answered external for.
pub(crate) fn client_external(
    facts: &Facts,
    host: Option<&Arc<oj_server::plugins::PluginHost>>,
    kept: Option<Arc<std::sync::Mutex<std::collections::HashSet<String>>>>,
) -> Option<IsExternal> {
    let spec = facts.external.clone()?;
    let items: Vec<serde_json::Value> = match spec {
        serde_json::Value::Array(items) => items,
        one => vec![one],
    };
    let host = host.cloned();
    let matchers: Vec<External> = items
        .iter()
        .filter_map(|v| match v {
            serde_json::Value::String(s) => Some(External::Name(s.clone())),
            other => match fn_handle(other) {
                Some(handle) => Some(External::Fn(handle)),
                None => js_regex(other).map(External::Regex),
            },
        })
        .collect();
    if matchers.is_empty() {
        return None;
    }
    let matchers = Arc::new(matchers);
    Some(IsExternal::Fn(Some(Arc::new(
        move |spec: &str, importer: Option<&str>, is_resolved: bool| {
            let matchers = Arc::clone(&matchers);
            let host = host.clone();
            let kept = kept.clone();
            let spec = spec.to_string();
            let importer = importer.map(str::to_string);
            Box::pin(async move {
                for m in matchers.iter() {
                    let hit = match m {
                        External::Name(name) => *name == spec,
                        External::Regex(re) => re.matches(&spec),
                        External::Fn(handle) => match &host {
                            Some(host) => {
                                host.call_start_fn(
                                    *handle,
                                    &serde_json::json!([spec, importer, is_resolved]),
                                )
                                .await
                                .map_err(|e| {
                                    anyhow::anyhow!("build.rolldownOptions.external: {e}")
                                })?
                                .as_bool()
                                .unwrap_or(false)
                                    && {
                                        if let Some(kept) = &kept {
                                            kept.lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .insert(spec.clone());
                                        }
                                        true
                                    }
                            }
                            None => false,
                        },
                    };
                    if hit {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
        },
    ))))
}

enum External {
    Name(String),
    Regex(rolldown_utils::js_regex::HybridRegex),
    Fn(u64),
}

/// Vite's `ssr.external` for the Start server bundle. The bundle takes its
/// dependencies in by default (dist/ is self-contained and worker-ready), so
/// `noExternal` has nothing left to do; a listed name (or every installed
/// package under `external: true`) stays a bare import resolved from
/// node_modules at run time, as Vite's ssrExternal leaves it out of the
/// server build. Only an unresolved bare specifier qualifies, and never one
/// with a query: Vite's canExternalizeFile reads `x.js?raw` as extension
/// `.js?raw`, which Node cannot load.
fn ssr_external(start: &StartConfig) -> Option<IsExternal> {
    let externals = oj_config::ssr_externals(&start.config);
    if externals.external.is_empty() && !externals.external_all {
        return None;
    }
    let names: Arc<std::collections::HashSet<String>> =
        Arc::new(externals.external.iter().cloned().collect());
    let all = externals.external_all;
    let node_modules = start.root.join("node_modules");
    Some(IsExternal::Fn(Some(Arc::new(
        move |spec: &str, _importer: Option<&str>, is_resolved: bool| {
            let bare = !spec.starts_with('.')
                && !spec.starts_with('/')
                && !spec.starts_with('\0')
                && !spec.contains(':')
                && !spec.contains('?');
            let ext = !is_resolved && bare && {
                let pkg = oj_config::SsrExternals::package_of(spec);
                !pkg.is_empty()
                    && (names.contains(pkg)
                        || (all && node_modules.join(pkg).join("package.json").is_file()))
            };
            Box::pin(async move { Ok(ext) })
        },
    ))))
}

/// The plugins every client-side bundle (the app's client, a worker entry)
/// runs, in Vite's order: the alias, the app's plugins, oj's source
/// rewrites, the asset conventions, the Node built-in stubs.
fn client_plugins(
    start: &StartConfig,
    host: Option<&BundleHost>,
    target: CodeTarget,
    worker_chain: Vec<PathBuf>,
    styles: &Arc<Styles>,
    emitter: &Arc<Emitter>,
    emit: &Arc<EmitState>,
) -> Vec<SharedPluginable> {
    let mut plugins: Vec<SharedPluginable> = Vec::new();
    // The client's `build.manifest`, emitted with the bundle as Vite's is
    // (a worker's bundle has none; the server's rows need the client's
    // worker records, and are written once its bundle is done).
    let manifest = (worker_chain.is_empty() && matches!(target, CodeTarget::Client))
        .then(|| host.and_then(|h| h.facts.manifest.clone()))
        .flatten();
    // First, ahead of every hook that reads the bundle's assets: the `?url`
    // sheets no chunk of the bundle uses go (see `UrlSheetPruner`). A worker
    // bundle shares the client's emitter and finishes inside the client's
    // build, whose pruning reads the workers' code too.
    if matches!(target, CodeTarget::Client) {
        plugins.push(Pluginable::new_shared(super::assets::UrlSheetPruner {
            emitter: Arc::clone(emitter),
            workers_from: None,
        }));
    }
    plugins.push(Pluginable::new_shared(super::alias::StartPluginAdapters {
        stub: start.cache.join("empty-plugin-adapters.ts"),
    }));
    // The config's StyleX, unless the host runs it (an app's own plugin made
    // of oj's stand-in for the package) or the config the host evaluated
    // lists no stand-in (a compiler of the app's own in its place).
    let host_stylex = host.is_some_and(|h| h.facts.stylex_stands_down());
    if let Some(plugin) = start.stylex.as_ref().filter(|_| !host_stylex) {
        plugins.push(crate::stylex_plugin::transform_for_build(plugin));
    }
    // Start's client route tree (route-tree-client-plugin, a "pre" load).
    if matches!(target, CodeTarget::Client) {
        plugins.push(Pluginable::new_shared(
            super::route_tree::ClientRouteTree::new(start),
        ));
    }
    if matches!(target, CodeTarget::Client) {
        // Vite's build import analysis (vite:build-import-analysis): every
        // `import()` wrapped in `__vitePreload` for its preload list, the
        // helper module imported where one is. The host sets the modern flag
        // at Vite's point in its renderChunk (after the app's plugins, before
        // esbuild's minify); without a host, this plugin does.
        let relative = crate::build::is_relative_base(&start.base);
        // The helper module as the app's own Vite composes it (a patched
        // Vite's included), where the host read it; oj's copy otherwise.
        let preload_code = host
            .and_then(|h| h.facts.preload_helper.clone())
            .unwrap_or_else(|| {
                crate::build::vite_preload::preload_code(
                    &start.base,
                    oj_config::module_preload_polyfill(&start.config),
                    relative,
                )
            });
        plugins.push(Pluginable::new_shared(
            crate::build::vite_preload::BuildImportAnalysisPlugin {
                preload_code: arcstr::ArcStr::from(preload_code),
                is_relative_base: relative,
                host: host.map(|h| Arc::clone(&h.host)),
                host_renders: Default::default(),
            },
        ));
    }
    if let Some(h) = host {
        if !h.facts.alias.is_empty() {
            plugins.push(Pluginable::new_shared(AppAliasPlugin {
                entries: h.facts.alias.clone(),
            }));
        }
        plugins.push(Pluginable::new_shared(
            StartHostPlugin::new(
                Arc::clone(&h.host),
                h.ctx.clone(),
                &h.facts,
                start.command,
                &start.root,
                Arc::clone(emit),
                start.jsx_config(),
            )
            .with_module_parsed()
            .with_sheets(matches!(target, CodeTarget::Client).then(|| Arc::clone(emitter)))
            .compiling(
                StartCodePlugin::new(&start.root, target.clone())
                    .with_route_tree(start.route_tree(), start.route_import_extensions())
                    .with_groupings(start.split_groupings())
                    .routes_split_in_host(start.routes_split_in_host())
                    .with_alias(h.facts.alias.clone())
                    .with_built_urls(Arc::clone(emitter), worker_chain.clone())
                    .for_build(),
            )
            // vite:oxc at its slot: the module lowered and printed as a
            // build's rolldown prints it, between the "pre" plugins and
            // the normal ones (see vite_transform).
            .lowering(
                super::vite_transform::ViteTransform::new(
                    start.root.clone(),
                    false,
                    start.transform_options("client"),
                )
                .with_jsx_inject(start.config.jsx_inject())
                .with_filters(h.facts.oxc_filters.as_ref()),
            ),
        ));
    }
    // After the app's plugins, where vite:resolve sits, as `vite build`.
    // A worker bundle runs `worker.plugins` alone in Vite.
    let env = if matches!(target, CodeTarget::Server) {
        "ssr"
    } else {
        "client"
    };
    let worker = matches!(target, CodeTarget::Worker { .. });
    plugins.extend(crate::build::tsconfig_paths_plugin(
        &start.root,
        &start.config,
        env,
        worker,
    ));
    let dedupe = if worker {
        oj_config::resolve_dedupe(&start.config)
    } else {
        oj_config::environment_dedupe(&start.config, env)
    };
    plugins.extend(crate::build::dedupe_plugin(&start.root, dedupe));
    plugins.push(Pluginable::new_shared(
        StartCodePlugin::new(&start.root, target)
            .with_route_tree(start.route_tree(), start.route_import_extensions())
            .with_groupings(start.split_groupings())
            .routes_split_in_host(host.is_some() && start.routes_split_in_host())
            .with_alias(host.map(|h| h.facts.alias.clone()).unwrap_or_default())
            .with_built_urls(Arc::clone(emitter), worker_chain.clone())
            .for_build()
            .compiled_in_host(host.is_some()),
    ));
    plugins.push(Pluginable::new_shared(
        StartAssetsPlugin::new(
            &start.root,
            Arc::clone(styles),
            AssetMode::Build {
                emitter: Arc::clone(emitter),
                server: false,
                worker_chain,
            },
        )
        .with_public_dir(oj_config::public_dir(&start.config, &start.root))
        .with_plugins(host.map(|h| Arc::clone(&h.host)))
        .emitting_manifest(manifest),
    ));
    plugins.push(Pluginable::new_shared(NodeBuiltinShims::new(true)));
    // Last: Vite's side-effects verdict on what rolldown's resolver answers.
    plugins.push(Pluginable::new_shared(
        super::side_effects::ViteSideEffects {
            root: start.root.clone(),
            is_production: start.is_production(),
        },
    ));
    // Vite's last plugin, vite:load-fallback: a module with a `?query` or
    // `#hash` no plugin loaded is read from the file.
    plugins.push(Pluginable::new_shared(crate::build::ViteLoadFallback));
    plugins
}

/// Turns a finished build into its outputs, failing on an import nothing
/// resolved as Vite does.
fn checked(output: rolldown::BundleOutput) -> anyhow::Result<rolldown::BundleOutput> {
    if let Some(err) = unresolved_import_in(&output.warnings) {
        return Err(anyhow::Error::new(err));
    }
    for warning in &output.warnings {
        let text = warning.to_diagnostic().to_string();
        // Vite's onRollupLog drops these: a `"use client"` / `"use server"`
        // directive means nothing to a client bundle.
        let directive = matches!(
            warning.kind(),
            rolldown_error::EventKind::ModuleLevelDirective
        ) && (text.contains("\"use client\"") || text.contains("\"use server\""));
        if directive || format!("{warning:?}").contains("SOURCEMAP_BROKEN") {
            continue;
        }
        eprintln!("oj build warning: {text}");
    }
    Ok(output)
}

/// The files the plugins emitted (`this.emitFile` assets), written into `dir`.
/// The StyleX plugin's sheet appended to one stylesheet `emitter` wrote,
/// as the plugin's generateBundle appends it: to the sheet its
/// `cssInjectionTarget` (a predicate over the sheets' file names, an app
/// sending its rules to `globals-*.css`) picks, else to the plugin's
/// default pick; the sheet is re-emitted under the hash of its new text.
async fn append_stylex_sheet(
    start: &StartConfig,
    host: Option<&BundleHost>,
    emitter: &Emitter,
) -> anyhow::Result<()> {
    let Some(plugin) = start.stylex.as_ref() else {
        return Ok(());
    };
    let Some(sheet) = crate::stylex_plugin::stylesheet(plugin, &start.root)? else {
        return Ok(());
    };
    let names = emitter.css_file_names();
    let mut picked = None;
    if let Some(handle) = host
        .and_then(|h| h.facts.stylex_css_injection_target.as_ref())
        .and_then(super::facts::fn_handle)
    {
        let host = &host.expect("the handle's host").host;
        for name in &names {
            let answer = host
                .call_start_fn(handle, &serde_json::json!([name]))
                .await
                .map_err(|e| anyhow::anyhow!("stylex cssInjectionTarget: {e}"))?;
            if super::chunks::truthy(&answer) {
                picked = Some(name.clone());
                break;
            }
        }
    }
    let picked =
        picked.or_else(|| oj_stylex::plugin::pick_css_asset(&names).map(|at| names[at].clone()));
    emitter
        .append_generated_css_to(picked, "stylex.css", &sheet)
        .map_err(|e| anyhow::anyhow!(e))
}

async fn write_emitted(host: &oj_server::plugins::PluginHost, dir: &Path) -> anyhow::Result<()> {
    let files = host
        .emitted_files()
        .await
        .map_err(|e| anyhow::anyhow!("plugin emitFile collection failed: {e}"))?;
    for file in files {
        let dest = dir.join(&file.file_name);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest, &file.source)?;
    }
    Ok(())
}

pub(crate) async fn build(
    start: StartConfig,
    config_file: Option<PathBuf>,
    out: BuildOutput,
) -> anyhow::Result<()> {
    let start = Arc::new(start);
    super::route_tree::note_routes_split_in_host(&start.root, &start.config);
    let dist = out.out_dir.clone();
    // The client environment writes where Start's config hook declared
    // (`environments.client.build.outDir`, else `<outDir>/client`).
    let client_dir = start.client_out_dir(&dist);

    // TanStack Start's config hook sets Vite's `builder.sharedPlugins`, so
    // every environment builds on the same plugin instances: one host, moved
    // to the server environment once the client is written.
    let client_host = hosts::spawn(&start, config_file.as_deref(), "client").await?;
    // With @cloudflare/vite-plugin the server build is the Worker environment
    // the plugin declared (named from the wrangler config, or its
    // `viteEnvironment.name`); the plugin's hooks must see that environment.
    let cf_env = client_host
        .as_ref()
        .and_then(|h| h.facts.cloudflare.clone());
    let server_env_name = cf_env
        .as_ref()
        .map_or("ssr", |e| e.name.as_str())
        .to_string();
    // A Start build forms its asset URLs as it loads each asset (the
    // emitter), not from markers a chunk renders, so the function has no
    // host to be asked from here yet: the URLs are written under `base`.
    if oj_config::render_built_url_fn(&start.config) {
        eprintln!(
            "oj build warning: experimental.renderBuiltUrl is not applied to a Start build; its asset URLs are written under `base`"
        );
    }
    let server_entry = start
        .server_entry()
        .unwrap_or_else(|| start.cache.join("server-entry.tsx"));
    let server_out_dir = match &cf_env {
        Some(env) => cloudflare::worker_out_dir(env, &start.root, &dist),
        None => dist.clone(),
    };
    // Vite's prepareOutDir runs per environment, emptying each one's outDir
    // under its emptyOutDir rule (the environment's own, else the top
    // level's or the command line's; a directory outside the root is left
    // alone unless the rule says otherwise, the root itself never emptied).
    // Under @cloudflare/vite-plugin the two environments write under
    // `<outDir>/client` and the Worker's directory, so those two are
    // emptied and a file beside them in the outDir stays, as under `vite
    // build`; oj's Node server layout writes into the outDir itself, which
    // is emptied whole, a client directory outside it on its own.
    let empty_for = |env: &str| {
        oj_config::environment_build_bool(&start.config, env, "emptyOutDir").or(out.empty_out_dir)
    };
    if cf_env.is_some() {
        crate::build::prepare_out_dir(&start.root, &client_dir, empty_for("client"))?;
        crate::build::prepare_out_dir(&start.root, &server_out_dir, empty_for(&server_env_name))?;
    } else {
        crate::build::prepare_out_dir(&start.root, &dist, out.empty_out_dir)?;
        if !client_dir.starts_with(&dist) {
            crate::build::prepare_out_dir(&start.root, &client_dir, empty_for("client"))?;
        }
    }
    std::fs::create_dir_all(&client_dir)?;

    let styles = Arc::new(Styles::new(&start));
    let emitter = Arc::new(
        Emitter::new(&client_dir, &start.base, Arc::clone(&styles))
            .with_assets_dir(&start.assets_dir("client")),
    );
    let emit = Arc::new(EmitState::new(start.root.clone()));
    let empty_facts = Facts::default();
    let client_facts = client_host.as_ref().map_or(&empty_facts, |h| &h.facts);
    // `output.assetFileNames` names the chunks' stylesheets (Vite's css-post
    // emits them as assets).
    emitter.set_asset_namer(super::chunks::asset_namer(
        client_facts.asset_file_names.as_ref(),
        client_host.as_ref().map(|h| &h.host),
    ));
    let client_defines = start.client_defines(
        client_host.as_ref().map_or(&[][..], |h| &h.env_delta),
        client_host.as_ref().map_or(&[][..], |h| &h.defines),
    );
    let client_aliases = start.client_aliases();
    let resolve_client = start.resolve_options(
        &client_aliases,
        start.client_main_fields(),
        Some(start.client_conditions()),
    );
    // rolldown's minifier for the client bundle: the client environment's
    // own `build.minify`, else the top level's (Vite's default is on). A
    // server environment resolves its own the same way (see
    // `environment_minify`).
    let (minify, comments) = environment_minify(&start, "client");

    // `?worker` / `?worker&url` in a build: Vite's bundleWorkerEntry bundles
    // the worker entry on its own (the client's transform and define) with
    // `worker.plugins` alone, a fresh set per bundle with their whole
    // lifecycle (generate, no write), in a container of the app's own host:
    // the two plugin sets share module state, as in Vite's one process. What
    // their generateBundle emits ships with the client. The bundle takes `worker.rolldownOptions` (never the
    // app's build options) and `worker.format`, iife by default: a classic
    // script whose `import.meta.url` is its own URL (vite:worker-post). The
    // entry is emitted where it is imported, its chunks beside it.
    let worker_options = client_facts.worker.clone();
    // The worker bundler of an emitter: `for_emitter`'s output lands under
    // `out_dir` (the client's; a server environment that emits its assets
    // bundles its `?worker` imports beside its own output, as Vite's worker
    // plugin does there).
    // Vite's bundleWorkerEntry reads the worker environment's resolved
    // `build.minify` and `build.sourcemap`, which are the client
    // environment's own (the worker config is the client's under
    // `isWorker`), not the top level's: rolldown's full minify under oxc,
    // dead code elimination alone under esbuild and off (its default), and
    // the client's maps.
    let worker_minifier = super::environment_minify_setting(&start.config, "client")
        .map_or(oj_config::Minifier::Oxc, |(_, minifier)| minifier);
    let worker_bundler_for = |for_emitter: &Arc<Emitter>, out_dir: PathBuf| -> WorkerBundler {
        let start = Arc::clone(&start);
        let styles = Arc::clone(&styles);
        let weak_emitter = Arc::downgrade(for_emitter);
        let app_host = client_host.clone();
        // Vite's bundleWorkerEntry defines nothing for `import.meta`: a
        // classic worker's `import.meta` is rolldown's own polyfill for an
        // IIFE (a `{ url: self.location.href }` object per module), and a
        // `new URL(x, import.meta.url)` of the worker's own entry is the
        // worker plugin's `self.location.href` (MetaUrlTarget::SelfWorker).
        let defines = client_defines.clone();
        let resolve = resolve_client.clone();
        let sourcemap_kind = out.client_sourcemap;
        let worker = worker_options.clone();
        Arc::new(move |file: PathBuf, chain: Vec<PathBuf>| {
            let start = Arc::clone(&start);
            let styles = Arc::clone(&styles);
            let emitter = weak_emitter.upgrade();
            let app_host = app_host.clone();
            let client_dir = out_dir.clone();
            let defines = defines.clone();
            let resolve = resolve.clone();
            let worker = worker.clone();
            Box::pin(async move {
                let emitter = emitter.ok_or("the build is over")?;
                let host = match &app_host {
                    Some(h) => Some(h.worker(&chain).await.map_err(|e| e.to_string())?),
                    None => None,
                };
                // A build dropped mid-bundle still closes the container.
                let mut guard = host.as_ref().map(BundleHost::close_on_drop);
                let result = bundle_worker(
                    &start,
                    host.as_ref(),
                    &file,
                    chain,
                    &styles,
                    &emitter,
                    &client_dir,
                    &worker,
                    WorkerBundleOptions {
                        defines,
                        resolve,
                        // Vite's bundleWorkerEntry: rolldown's own minify
                        // under oxc, its default (`'dce-only'`, which prints
                        // esbuild's chunk again, lines and all) under
                        // esbuild, and rolldown's default comments. The page
                        // bundles' settings are not the worker's.
                        minify: crate::build::worker_minify(worker_minifier),
                        comments: rolldown_common::CommentsOptions::default(),
                        sourcemap: sourcemap_kind,
                    },
                )
                .await;
                if let Some(guard) = guard.as_mut() {
                    guard.disarm();
                }
                let closed = match &host {
                    Some(h) => h.close_worker().await,
                    None => Ok(()),
                };
                // The bundle's own failure is the one to report.
                let bundle = result?;
                closed?;
                Ok(bundle)
            })
        })
    };
    emitter.set_worker_bundler(
        worker_bundler_for(&emitter, client_dir.clone()),
        worker_options.is_module(),
    );

    // Vite's prepareOutDir copies `public/` into the client's output before
    // its bundle writes, so a file the bundle emits under the same name
    // (@cloudflare/vite-plugin's `.assetsignore`) replaces the copy. Only
    // when the environment's `build.copyPublicDir` (default true) and
    // `publicDir` are both on, as prepareOutDir gates it.
    if start.client_copies_public_dir() {
        if let Some(public_dir) = oj_config::public_dir(&start.config, &start.root) {
            copy_dir_over(&public_dir, &client_dir)?;
        }
    }

    let build_all = async {
        // The client.
        let policy = match &client_host {
            Some(h) => Some(super::chunks::chunk_policy(&h.facts, &h.host, false)?),
            None => None,
        };
        let mut client = BundlerBuilder::default()
            .with_plugins(client_plugins(
                &start,
                client_host.as_ref(),
                CodeTarget::Client,
                Vec::new(),
                &styles,
                &emitter,
                &emit,
            ))
            .with_options(BundlerOptions {
                // Start's client environment input is `{ index: <client entry> }`:
                // the chunk is `index-<hash>.js`, keyed in the manifest by the
                // app's entry file.
                input: Some(vec![input("index", &start.client_entry())]),
                cwd: Some(start.root.clone()),
                platform: Some(Platform::Browser),
                transform: Some(start.transform_options("client")),
                define: Some(client_defines.iter().cloned().collect()),
                tsconfig: oj_server::tsconfig_file(&start.config)
                    .map(rolldown_common::TsConfig::Manual),
                resolve: Some(resolve_client.clone()),
                external: client_external(
                    client_facts,
                    client_host.as_ref().map(|h| &h.host),
                    None,
                ),
                dir: Some(client_dir.to_string_lossy().into_owned()),
                format: Some(OutputFormat::Esm),
                minify: Some(minify.clone()),
                comments: Some(comments),
                // Vite declares every top-level binding with `var` (topLevelVar).
                top_level_var: Some(true),
                sourcemap: sourcemap(out.client_sourcemap),
                sourcemap_debug_ids: client_facts.sourcemap_debug_ids,
                // Vite's defaults go under the environment's `build.assetsDir`
                // (`path.posix.join(assetsDir, "[name]-[hash].js")`); the host
                // reports the resolved patterns when it ran, these stand in
                // without one.
                entry_filenames: Some(super::chunks::file_names(
                    "entryFileNames",
                    client_facts.entry_file_names.as_ref(),
                    client_host.as_ref().map(|h| &h.host),
                    &start.assets_path("client", "[name]-[hash].js"),
                )),
                chunk_filenames: Some(super::chunks::file_names(
                    "chunkFileNames",
                    client_facts.chunk_file_names.as_ref(),
                    client_host.as_ref().map(|h| &h.host),
                    &start.assets_path("client", "[name]-[hash].js"),
                )),
                asset_filenames: Some(
                    match client_facts.asset_file_names.as_ref() {
                        Some(serde_json::Value::String(pattern)) => pattern.clone(),
                        _ => start.assets_path("client", "[name]-[hash][extname]"),
                    }
                    .into(),
                ),
                code_splitting: policy.as_ref().and_then(|p| p.code_splitting.clone()),
                preserve_entry_signatures: Some(
                    policy
                        .as_ref()
                        .map_or(rolldown_common::PreserveEntrySignatures::False, |p| {
                            p.preserve_entry_signatures
                        }),
                ),
                // Vite builds every environment with rolldown's `experimental.viteMode`.
                experimental: Some(rolldown_common::ExperimentalOptions {
                    chunk_optimization: policy.as_ref().and_then(|p| p.chunk_optimization),
                    ..crate::build::vite_mode_experimental()
                }),
                ..Default::default()
            })
            .build()
            .map_err(|errs| anyhow::Error::new(BundleError::from_diagnostics(&errs.into_vec())))?;
        let output = on_rolldown(&start.rolldown, client.write())
            .await
            .map_err(|errs| bundle_failed(&emitter, errs.into_vec()))?;
        on_rolldown(&start.rolldown, client.close())
            .await
            .map_err(|errs| anyhow::Error::new(BundleError::from_diagnostics(&errs.into_vec())))?;
        // The bundler keeps its last bundle (plugin driver, module graph
        // caches) until dropped, and the plugin host's record of the bundle's
        // graph keeps rolldown's module table (every module's code) alive;
        // nothing below asks either anything.
        drop(client);
        if let Some(h) = &client_host {
            h.host.clear_bundle_graph();
        }
        let output = checked(output)?;
        // The page links the entry chunk's closure of sheets (Start's
        // manifest plugin lists a route's own from the chunks); with no
        // plugin host to list them, every sheet.
        emitter.link_sheets(&output.assets, client_host.is_none());
        // Vite's build import analysis, once the chunks are written: each
        // wrapped `import()` gets its preload list, so a lazy chunk's own
        // dependencies and stylesheets load in parallel (and its CSS is
        // applied before it runs).
        {
            let mut imports_map: std::collections::HashMap<String, Vec<String>> =
                std::collections::HashMap::new();
            for asset in &output.assets {
                if let rolldown_common::Output::Chunk(chunk) = asset {
                    imports_map.insert(
                        chunk.filename.to_string(),
                        chunk.imports.iter().map(|i| i.to_string()).collect(),
                    );
                }
            }
            crate::build::apply_preload_helper(
                &output,
                &client_dir,
                &crate::build::built_url::BuiltUrls::plain(&start.base, false),
                &imports_map,
                &emitter.chunk_css(&output.assets),
                &emitter.removed_pure_css(),
                oj_config::module_preload_links(&start.config),
            )?;
        }
        // Vite's buildEnvironment closes an environment's bundle as soon as
        // its output is written, before the next environment builds.
        if let Some(h) = &client_host {
            write_emitted(&h.host, &client_dir).await?;
            for (id, css) in h.host.get_plugin_css().await {
                emitter
                    .plugin_css(&id, &css)
                    .map_err(|e| anyhow::anyhow!(e))?;
            }
            h.host
                .close_bundle()
                .await
                .map_err(|e| anyhow::anyhow!("plugin closeBundle failed:\n{e}"))?;
        }
        let entry = output
            .assets
            .iter()
            .find_map(|o| match o {
                rolldown_common::Output::Chunk(c) if c.is_entry => Some(c.filename.to_string()),
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("the client bundle has no entry chunk"))?;
        let client_url = format!("{}{entry}", start.base);

        // The server bundle bakes this manifest in (its alias maps the manifest
        // virtual to the same file), so it serves the shape every framework
        // version reads: 1.168+ the per-route `scripts`/`css`, 1.167 and earlier
        // the top-level `clientEntry` and css from per-route `assets`.
        // The StyleX plugin's sheet joins the client's first stylesheet, as its
        // generateBundle appends it there once every module's rules are known.
        // With the host running StyleX, its generateBundle appended the sheet.
        let host_stylex = client_host
            .as_ref()
            .is_some_and(|h| h.facts.stylex_stands_down());
        if !host_stylex {
            append_stylex_sheet(&start, client_host.as_ref(), &emitter).await?;
        }
        // Vite's `build.manifest` for the client environment: its chunks and
        // stylesheets by source, for what reads a route's chunk closure off
        // `.vite/manifest.json`. With a plugin host the bundle emitted it
        // (StartHostPlugin::emitting_manifest); with none the config's own
        // is written here.
        let manifest_name = match &client_host {
            Some(_) => None,
            None => oj_config::environment_manifest_name(&start.config, "client"),
        };
        if let Some(name) = manifest_name {
            let manifest =
                crate::build::vite_manifest(&output.assets, &start.root, &emitter.chunk_sheets());
            let dest = client_dir.join(&name);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&dest, serde_json::to_string_pretty(&manifest)?)?;
        }
        // The client's chunks and source maps (the whole client `dist`, in
        // memory) are written and read; freeing them before the server builds
        // keeps the two bundles' peaks from adding up. The emitter keeps what
        // the server needs of the client (its sheets, renames and workers).
        drop(output);
        tokio::task::spawn_blocking(oj_server::rolldown_runtime::release_freed_heap);
        let css = emitter.css_urls();
        let root_route = serde_json::json!({
            "preloads": [client_url],
            "css": css,
            "scripts": [{ "attrs": { "type": "module", "async": true, "src": client_url } }],
            "assets": css.iter().map(|href| serde_json::json!({ "tag": "link", "attrs": { "rel": "stylesheet", "href": href } })).collect::<Vec<_>>(),
        });
        std::fs::write(
            start.cache.join("manifest.ts"),
            format!(
                "export const tsrStartManifest = () => ({});\n",
                serde_json::json!({ "routes": { "__root__": root_route }, "clientEntry": client_url })
            ),
        )?;

        // The wrapper's file name is its chunk's name (rolldown names a chunk after
        // its facade module): `_tanstack-start-manifest_v`, as rolldown sanitizes
        // Start's own virtual id `\0tanstack-start-manifest:v` under `vite build`.
        let manifest_sheets = start.cache.join("_tanstack-start-manifest_v.ts");
        std::fs::write(
            &manifest_sheets,
            super::alias::StartManifestSheets::module(&css, &client_url),
        )?;

        // The server, on the client's plugin instances. The switch moves the
        // shared host's hook gates to the server's filters too, so the client
        // bundle must be done by now.
        let server_host = match &client_host {
            Some(h) => Some(h.switch_environment(&server_env_name).await?),
            None => None,
        };
        let server_defines = start.server_defines(
            &server_env_name,
            server_host.as_ref().map_or(&[][..], |h| &h.env_delta),
            server_host.as_ref().map_or(&[][..], |h| &h.defines),
        );
        // The server environment's `build.emitAssets` (a Cloudflare Worker's
        // is on): its bundle writes its chunks' sheets and their `url()`
        // files under its own output directory, as Vite's does; else its
        // stylesheets only compile (for the class names a render agrees on)
        // and any file an import names is the client's.
        let server_emits_assets = server_host.as_ref().is_some_and(|h| h.facts.emit_assets);
        let server_emitter = if server_emits_assets {
            let e = Arc::new(
                Emitter::for_server(&server_out_dir, &start.base, Arc::clone(&styles))
                    .with_assets_dir(&start.assets_dir(&server_env_name))
                    .sharing_renames(&emitter),
            );
            e.set_asset_namer(super::chunks::asset_namer(
                server_host
                    .as_ref()
                    .and_then(|h| h.facts.asset_file_names.as_ref()),
                server_host.as_ref().map(|h| &h.host),
            ));
            e.set_worker_bundler(
                worker_bundler_for(&e, server_out_dir.clone()),
                worker_options.is_module(),
            );
            e
        } else {
            Arc::clone(&emitter)
        };
        // `conditions`: a Cloudflare worker's, for the `paths` step's package
        // lookups (the environment's own resolve conditions).
        let server_plugins = |conditions: Option<Vec<String>>| -> Vec<SharedPluginable> {
            // First the `?url` sheets no server chunk uses go (see
            // `UrlSheetPruner`; the client's emitter keeps what the client's
            // bundle kept), and a server output of its own takes the
            // client's worker bundles its modules reference.
            let mut plugins: Vec<SharedPluginable> =
                vec![Pluginable::new_shared(super::assets::UrlSheetPruner {
                    emitter: Arc::clone(&server_emitter),
                    workers_from: server_emits_assets.then(|| Arc::clone(&emitter)),
                })];
            // The resolver's provider imports, ahead of the host's chain (see
            // the module).
            plugins.push(Pluginable::new_shared(
                super::server_fn_provider::ServerFnProvider {
                    resolver: start.cache.join(super::server_fn_resolver_file(false)),
                },
            ));
            plugins.push(Pluginable::new_shared(super::alias::StartPluginAdapters {
                stub: start.cache.join("empty-plugin-adapters.ts"),
            }));
            plugins.push(Pluginable::new_shared(super::alias::StartManifestSheets {
                wrapper: manifest_sheets.clone(),
            }));
            let host_stylex = server_host
                .as_ref()
                .is_some_and(|h| h.facts.stylex_stands_down());
            if let Some(plugin) = start.stylex.as_ref().filter(|_| !host_stylex) {
                plugins.push(crate::stylex_plugin::transform_for_build(plugin));
            }
            if let Some(facts) = server_host
                .as_ref()
                .map(|h| &h.facts)
                .filter(|f| !f.alias.is_empty())
            {
                plugins.push(Pluginable::new_shared(AppAliasPlugin {
                    entries: facts.alias.clone(),
                }));
            }
            if let Some(h) = &server_host {
                plugins.push(Pluginable::new_shared(
                    StartHostPlugin::new(
                        Arc::clone(&h.host),
                        h.ctx.clone(),
                        &h.facts,
                        start.command,
                        &start.root,
                        Arc::clone(&emit),
                        start.jsx_config(),
                    )
                    .with_module_parsed()
                    // An environment that emits assets carries its sheets
                    // and the worker files it took over in the bundle its
                    // generateBundle hooks read, as Vite's does; the Node
                    // server's bundle has none (Vite's asset plugin drops
                    // them where `build.emitAssets` is off, before the
                    // app's plugins see the bundle).
                    .with_sheets(server_emits_assets.then(|| Arc::clone(&server_emitter)))
                    .compiling(
                        StartCodePlugin::new(&start.root, CodeTarget::Server)
                            .with_route_tree(start.route_tree(), start.route_import_extensions())
                            .with_groupings(start.split_groupings())
                            .routes_split_in_host(start.routes_split_in_host())
                            .with_alias(h.facts.alias.clone())
                            .for_build(),
                    )
                    .lowering(
                        super::vite_transform::ViteTransform::new(
                            start.root.clone(),
                            true,
                            start.transform_options(&server_env_name),
                        )
                        .with_jsx_inject(start.config.jsx_inject())
                        .with_filters(h.facts.oxc_filters.as_ref()),
                    ),
                ));
            }
            plugins.extend(crate::build::tsconfig_paths_plugin_with(
                &start.root,
                &start.config,
                "ssr",
                false,
                conditions,
            ));
            plugins.extend(crate::build::dedupe_plugin(
                &start.root,
                oj_config::environment_dedupe(&start.config, "ssr"),
            ));
            plugins.push(Pluginable::new_shared(
                StartCodePlugin::new(&start.root, CodeTarget::Server)
                    .with_route_tree(start.route_tree(), start.route_import_extensions())
                    .with_groupings(start.split_groupings())
                    .routes_split_in_host(server_host.is_some() && start.routes_split_in_host())
                    .with_alias(
                        server_host
                            .as_ref()
                            .map(|h| h.facts.alias.clone())
                            .unwrap_or_default(),
                    )
                    .for_build()
                    .compiled_in_host(server_host.is_some()),
            ));
            plugins.push(Pluginable::new_shared(
                StartAssetsPlugin::new(
                    &start.root,
                    Arc::clone(&styles),
                    AssetMode::Build {
                        emitter: Arc::clone(&server_emitter),
                        server: true,
                        worker_chain: Vec::new(),
                    },
                )
                .with_public_dir(oj_config::public_dir(&start.config, &start.root))
                .with_plugins(server_host.as_ref().map(|h| Arc::clone(&h.host))),
            ));
            plugins.push(Pluginable::new_shared(
                super::side_effects::ViteSideEffects {
                    root: start.root.clone(),
                    is_production: start.is_production(),
                },
            ));
            plugins.push(Pluginable::new_shared(crate::build::ViteLoadFallback));
            plugins
        };
        let mut server_aliases = start.server_aliases();
        // The server environment's own `build.minify`: off by default where
        // the client's is on (see `environment_minify`).
        let server_env = cf_env.as_ref().map_or("ssr", |env| env.name.as_str());
        let (server_minify, server_comments) = environment_minify(&start, server_env);
        let worker_dir = match &cf_env {
            Some(env) => {
                let dir = server_out_dir.clone();
                // The Worker is Start's as Vite builds it: the package's own
                // `@tanstack/react-start/server-entry` (oj's Node entry, which
                // stashes the bindings for its `getCloudflareContext()` shim,
                // serves the Node server alone), and no module the plugin
                // does not have (`@cloudflare/vite-plugin/server`: on workerd
                // an app reads its bindings from `cloudflare:workers`).
                server_aliases.retain(|(spec, _)| spec != "@tanstack/react-start/server-entry");
                let mut plugins: Vec<SharedPluginable> = Vec::new();
                if let Some(h) = &server_host {
                    plugins.push(Pluginable::new_shared(CloudflareWorkerPlugin::new(
                        Arc::clone(&h.host),
                        env.clone(),
                    )));
                }
                let mut conditions = env.conditions.clone();
                conditions.push("import".into());
                conditions.push(
                    if start.is_production() {
                        "production"
                    } else {
                        "development"
                    }
                    .into(),
                );
                plugins.extend(server_plugins(Some(conditions.clone())));
                plugins.extend(cloudflare::builtin_plugins(env));
                let mut transform = start.transform_options(&env.name);
                if let Some(target) = &env.target {
                    transform.target = Some(rolldown_common::Either::Left(target.clone()));
                }
                let mut worker = BundlerBuilder::default()
                    .with_plugins(plugins)
                    .with_options(BundlerOptions {
                        input: Some(vec![InputItem {
                            name: Some("index".into()),
                            import: cloudflare::WORKER_ENTRY.into(),
                        }]),
                        cwd: Some(start.root.clone()),
                        platform: Some(Platform::Neutral),
                        transform: Some(transform),
                        define: Some(server_defines.iter().cloned().collect()),
                        tsconfig: oj_server::tsconfig_file(&start.config)
                            .map(rolldown_common::TsConfig::Manual),
                        resolve: Some(
                            start.resolve_options(
                                &server_aliases,
                                Some(
                                    env.main_fields
                                        .clone()
                                        .unwrap_or_else(oj_resolver::default_server_main_fields),
                                ),
                                Some(conditions),
                            ),
                        ),
                        dir: Some(dir.to_string_lossy().into_owned()),
                        format: Some(OutputFormat::Esm),
                        minify: Some(server_minify.clone()),
                        comments: Some(server_comments),
                        // Vite declares every top-level binding with `var` (topLevelVar).
                        top_level_var: Some(true),
                        experimental: Some(crate::build::vite_mode_experimental()),
                        sourcemap: server_sourcemap(&start, &env.name, true),
                        // The Worker's names as the plugin's outputOptions
                        // leave them (`[name].js` for the entry, the
                        // environment's assetsDir for the rest), through
                        // the app's own outputOptions hooks: a function
                        // pattern is called per chunk, as the client's is.
                        entry_filenames: Some(super::chunks::file_names(
                            "entryFileNames",
                            server_host
                                .as_ref()
                                .and_then(|h| h.facts.entry_file_names.as_ref()),
                            server_host.as_ref().map(|h| &h.host),
                            "[name].js",
                        )),
                        chunk_filenames: Some(super::chunks::file_names(
                            "chunkFileNames",
                            server_host
                                .as_ref()
                                .and_then(|h| h.facts.chunk_file_names.as_ref()),
                            server_host.as_ref().map(|h| &h.host),
                            &start.assets_path(&env.name, "[name]-[hash].js"),
                        )),
                        asset_filenames: Some(
                            match server_host
                                .as_ref()
                                .and_then(|h| h.facts.asset_file_names.as_ref())
                            {
                                Some(serde_json::Value::String(pattern)) => pattern.clone(),
                                _ => start.assets_path(&env.name, "[name]-[hash][extname]"),
                            }
                            .into(),
                        ),
                        // The plugin declares `preserveEntrySignatures: "strict"`. The
                        // rolldown oj bundles with (1.3, Vite 8.4's) enforces it with a
                        // facade, `index.js` re-exporting `assets/worker-entry-*.js`, as
                        // `vite build` writes it there; Vite 8.2's rolldown (1.2) wrote
                        // the chunk itself as `index.js`.
                        preserve_entry_signatures: Some(
                            rolldown_common::PreserveEntrySignatures::Strict,
                        ),
                        ..Default::default()
                    })
                    .build()
                    .map_err(|errs| {
                        anyhow::Error::new(BundleError::from_diagnostics(&errs.into_vec()))
                    })?;
                let output = on_rolldown(&start.rolldown, worker.write())
                    .await
                    .map_err(|errs| bundle_failed(&emitter, errs.into_vec()))?;
                on_rolldown(&start.rolldown, worker.close())
                    .await
                    .map_err(|errs| {
                        anyhow::Error::new(BundleError::from_diagnostics(&errs.into_vec()))
                    })?;
                let output = checked(output)?;
                // Vite's `build.manifest` for the Worker environment
                // (@cloudflare/vite-plugin turns it on for the entry Worker): its
                // chunks by source under `.vite/manifest.json`, as the client's.
                if let Some(name) = server_host.as_ref().and_then(|h| h.facts.manifest.clone()) {
                    // Vite's worker cache is the main config's, shared by its
                    // environments, and each environment's manifest lists
                    // the worker bundles its own modules reference (the
                    // cache's `liveFileNames`).
                    let server_modules: Vec<&str> = output
                        .assets
                        .iter()
                        .filter_map(|o| match o {
                            rolldown_common::Output::Chunk(c) => {
                                Some(c.module_ids.iter().map(|id| id.as_ref()))
                            }
                            _ => None,
                        })
                        .flatten()
                        .collect();
                    let live: std::collections::HashSet<String> = emitter
                        .live_worker_bundles(&server_modules)
                        .into_iter()
                        .map(|b| b.file_name)
                        .collect();
                    let worker_rows: Vec<(String, serde_json::Value)> = emitter
                        .worker_manifest_rows()
                        .into_iter()
                        .filter(|(_, row)| {
                            row.get("file")
                                .and_then(|f| f.as_str())
                                .is_some_and(|f| live.contains(f))
                        })
                        .collect();
                    let manifest = crate::build::vite_manifest(
                        &output.assets,
                        &start.root,
                        &server_emitter
                            .chunk_sheets()
                            .with_workers(worker_rows, emitter.worker_asset_files()),
                    );
                    let dest = dir.join(&name);
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&dest, serde_json::to_string_pretty(&manifest)?)?;
                }
                Some(dir)
            }
            None => {
                server_aliases.push((
                    "@cloudflare/vite-plugin/server".into(),
                    start.cache.join("cf-server.mjs"),
                ));
                // `cloudflare:workers` on a Node server: the same shim the dev
                // SSR resolves it to (its `env` is the wrangler vars); under
                // the Cloudflare plugin workerd provides the module itself.
                server_aliases.push((
                    "cloudflare:workers".into(),
                    start.cache.join("cf-workers.mjs"),
                ));
                let mut server = BundlerBuilder::default()
                    .with_plugins(server_plugins(None))
                    .with_options(BundlerOptions {
                        input: Some(vec![input("server-bundle", &server_entry)]),
                        cwd: Some(start.root.clone()),
                        platform: Some(Platform::Node),
                        external: ssr_external(&start),
                        transform: Some(start.transform_options(&server_env_name)),
                        define: Some(server_defines.iter().cloned().collect()),
                        tsconfig: oj_server::tsconfig_file(&start.config).map(rolldown_common::TsConfig::Manual),
                        // Vite's server conditions (`module`, `node`,
                        // `development|production` by NODE_ENV), or the
                        // ssr environment's own `resolve.conditions`
                        // (`environments.ssr.resolve` or the `ssr.resolve`
                        // sugar); rolldown's defaults are not Vite's.
                        resolve: Some(start.resolve_options(
                            &server_aliases,
                            Some(start.server_main_fields()),
                            Some(oj_config::environment_resolve_conditions(
                                &start.config,
                                "ssr",
                                true,
                                !start.is_production(),
                            )),
                        )),
                        dir: Some(dist.to_string_lossy().into_owned()),
                        format: Some(OutputFormat::Esm),
                        minify: Some(server_minify.clone()),
                        comments: Some(server_comments),
                        // Vite declares every top-level binding with `var` (topLevelVar).
                        top_level_var: Some(true),
                        experimental: Some(crate::build::vite_mode_experimental()),
                        sourcemap: server_sourcemap(&start, "ssr", false),
                        entry_filenames: Some("[name].mjs".to_string().into()),
                        chunk_filenames: Some("chunks/[name]-[hash].mjs".to_string().into()),
                        banner: Some(AddonOutputOption::String(Some(
                            "import { createRequire as ___cr } from 'node:module'; const require = ___cr(import.meta.url || 'file:///worker.js');".into(),
                        ))),
                        ..Default::default()
                    })
                    .build()
                    .map_err(|errs| anyhow::Error::new(BundleError::from_diagnostics(&errs.into_vec())))?;
                let output = on_rolldown(&start.rolldown, server.write())
                    .await
                    .map_err(|errs| bundle_failed(&emitter, errs.into_vec()))?;
                on_rolldown(&start.rolldown, server.close())
                    .await
                    .map_err(|errs| {
                        anyhow::Error::new(BundleError::from_diagnostics(&errs.into_vec()))
                    })?;
                checked(output)?;
                std::fs::write(dist.join("server.mjs"), node_server(&start.base))?;
                std::fs::write(dist.join("worker.mjs"), WORKER_MJS)?;
                std::fs::copy(
                    start.cache.join("cf-server.mjs"),
                    dist.join("cf-server.mjs"),
                )?;
                std::fs::write(dist.join("cf-loader.mjs"), CF_LOADER_MJS)?;
                // Start's `vite preview` (its post-build prerender fetches
                // the pages through it) imports the handler as Vite's layout
                // names it, `<server outDir>/server.js`: a re-export of the
                // bundle under the directory Start's config declares.
                let preview_dir = dist.join("server");
                std::fs::create_dir_all(&preview_dir)?;
                std::fs::write(
                    preview_dir.join("server.js"),
                    "export { default } from \"../server-bundle.mjs\";\n",
                )?;
                None
            }
        };
        // A server with an output of its own takes the StyleX sheet too: the
        // plugin's generateBundle appends its rules to the sheet of every
        // environment whose bundle holds the target (the Worker's copy of the
        // `?url` sheet, emitted as compiled), and the sheet ends under the
        // client's name when the rules are the same.
        let server_host_stylex = server_host
            .as_ref()
            .is_some_and(|h| h.facts.stylex_stands_down());
        if server_emits_assets && !server_host_stylex {
            append_stylex_sheet(&start, server_host.as_ref(), &server_emitter).await?;
        }
        if let Some(h) = &server_host {
            write_emitted(&h.host, &server_out_dir).await?;
            h.host
                .close_bundle()
                .await
                .map_err(|e| anyhow::anyhow!("plugin closeBundle failed:\n{e}"))?;
        }

        if !out.prerender.is_empty() {
            if worker_dir.is_some() {
                // The Worker bundle imports the runtime's own modules; it does not run under Node.
                eprintln!(
                    "{}: prerender skipped: the Cloudflare Worker bundle only runs in workerd",
                    oj_server::oj_brand()
                );
            } else {
                prerender(&start, &dist, &client_dir, &out.prerender).await?;
                eprintln!(
                    "{}: prerendered {} route(s)",
                    oj_server::oj_brand(),
                    out.prerender.len()
                );
            }
        }

        eprintln!(
            "{}: built dist (client {client_url})",
            oj_server::oj_brand()
        );
        if let (Some(dir), Some(env)) = (&worker_dir, &cf_env) {
            eprintln!(
                "{}: cloudflare worker \"{}\" -> {}/index.js (deploy: wrangler deploy)",
                oj_server::oj_brand(),
                env.name,
                dir.strip_prefix(&start.root).unwrap_or(dir).display()
            );
        }
        Ok::<(), anyhow::Error>(())
    };

    let Some(host) = &client_host else {
        return build_all.await;
    };
    // Vite's `vite build` is builder.buildApp: the plugins' buildApp hooks,
    // with oj's environment builds standing in for TanStack Start's config
    // builder, run once when a hook (or the builder's own turn) asks.
    let built = serde_json::json!({
        "client": {
            "outDir": client_dir.display().to_string(),
            "input": start.client_entry().display().to_string(),
        },
        server_env_name.clone(): {
            "outDir": server_out_dir.display().to_string(),
            "input": if cf_env.is_some() {
                cloudflare::WORKER_ENTRY.to_string()
            } else {
                server_entry.display().to_string()
            },
        },
    })
    .to_string();
    let mut requests = host.ctx.build_requests();
    let app = host.host.build_app(&built);
    tokio::pin!(app);
    tokio::pin!(build_all);
    let mut result: Option<anyhow::Result<()>> = None;
    let app_result = loop {
        tokio::select! {
            r = &mut app => break r,
            Some(rpc) = requests.recv() => {
                if result.is_none() {
                    result = Some((&mut build_all).await);
                }
                let reply = match &result {
                    Some(Err(e)) => Err(format!("{e:#}")),
                    _ => Ok(serde_json::Value::Null),
                };
                host.host.rpc_reply(rpc.id, reply);
            }
        }
    };
    match result {
        Some(Err(e)) => Err(e),
        Some(Ok(())) => app_result.map_err(|e| anyhow::anyhow!("plugin buildApp failed:\n{e}")),
        None => {
            app_result.map_err(|e| anyhow::anyhow!("plugin buildApp failed:\n{e}"))?;
            build_all.await
        }
    }
}

/// A failed bundle's error: a worker bundle's own when one failed under it
/// (the parent bundle reports it as its own failed load of the worker).
fn bundle_failed(emitter: &Emitter, errs: Vec<rolldown_error::BuildDiagnostic>) -> anyhow::Error {
    match emitter.worker_error() {
        Some(e) => anyhow::anyhow!("{e}"),
        None => anyhow::Error::new(BundleError::from_diagnostics(&errs)),
    }
}

/// What a worker bundle takes from the client build.
struct WorkerBundleOptions {
    defines: Vec<(String, String)>,
    resolve: rolldown_common::ResolveOptions,
    minify: rolldown_common::RawMinifyOptions,
    comments: rolldown_common::CommentsOptions,
    sourcemap: oj_config::Sourcemap,
}

/// One worker entry's bundle (Vite's bundleWorkerEntry) on its container's
/// `worker.plugins`: generated, its plugins' generateBundle and emitted files
/// applied, every output but the entry written under the client.
#[allow(clippy::too_many_arguments)]
async fn bundle_worker(
    start: &StartConfig,
    host: Option<&BundleHost>,
    file: &Path,
    chain: Vec<PathBuf>,
    styles: &Arc<Styles>,
    emitter: &Arc<Emitter>,
    client_dir: &Path,
    worker: &super::facts::WorkerOptions,
    options: WorkerBundleOptions,
) -> Result<super::assets::WorkerBundle, String> {
    let emit = Arc::new(EmitState::new(start.root.clone()));
    let plugins = client_plugins(
        start,
        host,
        CodeTarget::Worker {
            entry: file.to_path_buf(),
            classic: !worker.is_module(),
        },
        chain,
        styles,
        emitter,
        &emit,
    );
    // The worker's own `rolldownOptions.external` (its function a handle on
    // the worker's host).
    let external = host.and_then(|h| {
        let facts = Facts {
            external: h.facts.worker.external.clone(),
            ..Facts::default()
        };
        client_external(&facts, Some(&h.host), None)
    });
    let name = |given: &Option<String>, default: &str| {
        given.clone().unwrap_or_else(|| default.to_string())
    };
    let top_assets_dir = oj_config::build_assets_dir(&start.config);
    let worker_assets = |tail: &str| oj_config::assets_dir_path(&top_assets_dir, tail);
    let format = if worker.is_module() {
        OutputFormat::Esm
    } else {
        OutputFormat::Iife
    };
    let mut bundler = BundlerBuilder::default()
        .with_plugins(plugins)
        .with_options(BundlerOptions {
            // Named after its file, as Vite names a worker bundle's input (so
            // `[name]` of its chunk reads `foo.worker-<hash>.js`).
            input: Some(vec![input(
                file.file_stem()
                    .and_then(|n| n.to_str())
                    .unwrap_or("worker"),
                file,
            )]),
            cwd: Some(start.root.clone()),
            platform: Some(Platform::Browser),
            transform: Some(start.transform_options("client")),
            define: Some(options.defines.into_iter().collect()),
            tsconfig: oj_server::tsconfig_file(&start.config)
                .map(rolldown_common::TsConfig::Manual),
            resolve: Some(options.resolve),
            external,
            format: Some(format),
            minify: Some(options.minify),
            comments: Some(options.comments),
            // Vite's bundleWorkerEntry sets no `topLevelVar` (the page bundles
            // have it): a worker's top-level `const` reaches the host's
            // esbuild as written, which inlines a literal constant.
            top_level_var: None,
            experimental: Some(crate::build::vite_mode_experimental()),
            sourcemap: sourcemap(options.sourcemap),
            // Vite's bundleWorkerEntry names a worker's files under the
            // top-level `build.assetsDir` (worker.ts reads `config.build`,
            // the root block, not the client environment's).
            entry_filenames: Some(
                name(&worker.entry_file_names, &worker_assets("[name]-[hash].js")).into(),
            ),
            chunk_filenames: Some(
                name(&worker.chunk_file_names, &worker_assets("[name]-[hash].js")).into(),
            ),
            asset_filenames: Some(
                name(
                    &worker.asset_file_names,
                    &worker_assets("[name]-[hash][extname]"),
                )
                .into(),
            ),
            preserve_entry_signatures: Some(rolldown_common::PreserveEntrySignatures::False),
            ..Default::default()
        })
        .build()
        .map_err(|errs| BundleError::from_diagnostics(&errs.into_vec()).to_string())?;
    let output = on_rolldown(&start.rolldown, async {
        let output = bundler.generate().await;
        let _ = bundler.close().await;
        output
    })
    .await
    .map_err(|errs| BundleError::from_diagnostics(&errs.into_vec()).to_string())?;
    let output = checked(output).map_err(|e| e.to_string())?;
    let mut worker_css: Vec<String> = Vec::new();
    if let Some(h) = host {
        write_emitted(&h.host, client_dir)
            .await
            .map_err(|e| e.to_string())?;
        let css: Vec<String> = h
            .host
            .get_plugin_css()
            .await
            .into_iter()
            .map(|(_, css)| css)
            .collect();
        if !css.is_empty() {
            let url = emitter.worker_css(file, &css.join("\n"))?;
            worker_css.push(emitter.written_file(&url));
        }
    }
    let write = |file_name: &str, bytes: &[u8]| -> Result<(), String> {
        let dest = client_dir.join(file_name);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&dest, bytes).map_err(|e| e.to_string())
    };
    let mut entry = None;
    // What the bundle writes beside its entry (the entry itself is written
    // by the emitter, with its URL): a server output that takes the bundle
    // over copies these with it.
    let mut files: Vec<String> = Vec::new();
    for o in &output.assets {
        match o {
            rolldown_common::Output::Chunk(c) => {
                if let Some(map) = &c.map {
                    if !matches!(options.sourcemap, oj_config::Sourcemap::Inline) {
                        let map_file = format!("{}.map", c.filename);
                        write(&map_file, map.to_json_string().as_bytes())?;
                        files.push(map_file);
                    }
                }
                if c.is_entry {
                    entry = Some(super::assets::WorkerBundle {
                        code: c.code.clone(),
                        file_name: c.filename.to_string(),
                        name: c.name.to_string(),
                        entry: file.to_path_buf(),
                        assets: emitter
                            .assets_of_modules(c.module_ids.iter().map(|id| id.as_ref())),
                        css: worker_css.clone(),
                        files: Vec::new(),
                    });
                } else {
                    write(&c.filename, c.code.as_bytes())?;
                    files.push(c.filename.to_string());
                }
            }
            rolldown_common::Output::Asset(a) => {
                write(&a.filename, a.source.as_bytes())?;
                files.push(a.filename.to_string());
            }
        }
    }
    let mut entry = entry
        .ok_or_else(|| format!("the worker bundle of {} has no entry chunk", file.display()))?;
    entry.files = files;
    Ok(entry)
}

/// `public/` copied into the client output before the bundle writes, as
/// Vite's prepareOutDir does: a file the bundle emits replaces the copy.
fn copy_dir_over(src: &Path, dest: &Path) -> anyhow::Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        if from.is_dir() {
            std::fs::create_dir_all(&to)?;
            copy_dir_over(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Renders each route with the built server bundle and writes the HTML as
/// `<route>/index.html` under the client output, served first by server.mjs.
async fn prerender(
    start: &StartConfig,
    dist: &Path,
    client_dir: &Path,
    routes: &[String],
) -> anyhow::Result<()> {
    let scripts = crate::start_host::ScriptEngine::new(&start.root)?;
    let mut env = vec![
        (
            "OJ_APP_ROOT".to_string(),
            start.root.to_string_lossy().into_owned(),
        ),
        (
            "OJ_SERVER_BUNDLE".to_string(),
            dist.join("server-bundle.mjs")
                .to_string_lossy()
                .into_owned(),
        ),
        (
            "OJ_CLIENT_DIR".to_string(),
            client_dir.to_string_lossy().into_owned(),
        ),
        (
            "OJ_PRERENDER_ROUTES".to_string(),
            serde_json::to_string(routes)?,
        ),
        ("NODE_ENV".to_string(), start.node_env().to_string()),
    ];
    env.extend(super::dotenv_process_vars(oj_env::get(), &start.app_env));
    scripts
        .run_async(&start.cache.join("prerender.mjs"), &env, "prerender")
        .await
}

/// `node dist/server.mjs`: a Node HTTP server around the bundle's handler.
/// It registers cf-loader.mjs first, a resolve hook that maps the framework's
/// runtime `import("@cloudflare/vite-plugin/server")` (which escapes the
/// build-time alias) to the bundled cf-server.mjs shim. A GET tries the exact
/// static file, then a prerendered `<path>/index.html`, before the handler;
/// `.../index.html` folds to `.../` so the router matches the directory route.
fn node_server(base: &str) -> String {
    NODE_SERVER_MJS
        .replace(
            "__OJ_STATIC_PATH__",
            include_str!("../assets/static-path.mjs"),
        )
        .replace(
            "__OJ_BASE__",
            &serde_json::Value::String(base.to_string()).to_string(),
        )
}

const NODE_SERVER_MJS: &str = r#"import { createServer } from "node:http";
import { readFile } from "node:fs/promises";
import { join, extname, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { register } from "node:module";
import { Readable } from "node:stream";
import { pipeline } from "node:stream/promises";
__OJ_STATIC_PATH__
register("./cf-loader.mjs", import.meta.url);
const handler = (await import("./server-bundle.mjs")).default;
const HERE = dirname(fileURLToPath(import.meta.url));
const CLIENT = join(HERE, "client");
const BASE = __OJ_BASE__;
const PORT = process.env.PORT || 3000;
const MIME = { ".html":"text/html; charset=utf-8", ".js":"text/javascript", ".css":"text/css", ".json":"application/json", ".wasm":"application/wasm", ".ico":"image/x-icon", ".png":"image/png", ".svg":"image/svg+xml", ".webp":"image/webp", ".avif":"image/avif", ".gif":"image/gif", ".jpg":"image/jpeg", ".jpeg":"image/jpeg", ".woff2":"font/woff2", ".woff":"font/woff", ".ttf":"font/ttf", ".otf":"font/otf", ".txt":"text/plain; charset=utf-8", ".xml":"application/xml", ".webmanifest":"application/manifest+json" };
// Request bodies stream into the handler and responses stream out (Start
// streams its dehydrated data into the HTML; binary bodies stay bytes), and
// every set-cookie header survives, as in the dev runner.
createServer(async (req, res) => {
  let url;
  try {
    // Only origin-form and absolute HTTP(S) targets are application URLs.
    // Reject raw filesystem separators before the URL parser can normalize them.
    if (req.url.includes("\\") || req.url.includes("\0") || !(req.url.startsWith("/") || /^https?:\/\//i.test(req.url))) throw new Error("invalid request target");
    url = new URL(req.url, "http://" + (req.headers.host || "localhost"));
    if (url.protocol !== "http:" && url.protocol !== "https:") throw new Error("invalid request target");
  } catch {
    res.writeHead(400, { "content-type": "text/plain; charset=utf-8" });
    res.end("Bad Request");
    return;
  }
  if (req.method === "GET") {
    const rel = (BASE !== "/" && url.pathname.startsWith(BASE) ? url.pathname.slice(BASE.length) : url.pathname).replace(/^\/+/, "");
    if (!rel.startsWith("_serverFn/")) {
      const candidates = [];
      if (rel) candidates.push(rel);
      candidates.push((rel ? rel.replace(/\/+$/, "") + "/" : "") + "index.html");
      for (const c of candidates) {
        const file = staticFilePath(CLIENT, c);
        if (file === null) continue;
        try { const bytes = await readFile(file); res.writeHead(200, { "content-type": MIME[extname(c)] || "application/octet-stream" }); res.end(bytes); return; } catch {}
      }
    }
  }
  const headers = new Headers();
  for (const [k, v] of Object.entries(req.headers)) {
    if (v == null) continue;
    if (Array.isArray(v)) for (const x of v) headers.append(k, x); else headers.set(k, v);
  }
  const init = { method: req.method, headers };
  if (req.method !== "GET" && req.method !== "HEAD") { init.body = Readable.toWeb(req); init.duplex = "half"; }
  if (url.pathname.endsWith("/index.html")) url.pathname = url.pathname.slice(0, -10);
  try {
    const response = await handler.fetch(new Request(url.href, init));
    const out = {};
    response.headers.forEach((v, k) => { if (k !== "set-cookie" && k !== "content-length") out[k] = v; });
    const cookies = response.headers.getSetCookie?.() ?? [];
    if (cookies.length) out["set-cookie"] = cookies;
    res.writeHead(response.status, out);
    if (response.body) await pipeline(Readable.fromWeb(response.body), res); else res.end();
  } catch (e) {
    if (!res.headersSent) res.writeHead(500, { "content-type": "text/plain; charset=utf-8" });
    res.end(String((e && e.stack) || e));
  }
}).listen(PORT, () => console.log("oj tanstack server on http://localhost:" + PORT));
"#;

/// The edge Web `fetch` handler (a Cloudflare Worker gets its bindings from
/// `cloudflare:workers`, so it needs neither the loader nor the shim).
const WORKER_MJS: &str = r#"import handler from "./server-bundle.mjs";
export default { async fetch(request, env, ctx) { return handler.fetch(request); } };
"#;

const CF_LOADER_MJS: &str = r#"export async function resolve(spec, ctx, next) {
  if (spec === "@cloudflare/vite-plugin/server")
    return { url: new URL("./cf-server.mjs", import.meta.url).href, shortCircuit: true };
  return next(spec, ctx);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_node_server_bakes_the_base_in_as_a_string() {
        let server = node_server("/app/");
        assert!(server.contains("const BASE = \"/app/\";"), "{server}");
        assert!(server.contains("register(\"./cf-loader.mjs\", import.meta.url);"));
        assert!(server.contains("const file = staticFilePath(CLIENT, c);"));
        assert!(!server.contains("__OJ_BASE__"));
        assert!(!server.contains("__OJ_STATIC_PATH__"));
    }

    #[test]
    fn the_node_server_confines_static_reads() {
        if let Err(error) = std::process::Command::new("node").arg("--version").output() {
            if error.kind() == std::io::ErrorKind::NotFound {
                eprintln!("skipping: Node.js is not installed");
                return;
            }
            panic!("cannot run Node.js: {error}");
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root.mjs");
        let app = dir.path().join("app.mjs");
        std::fs::write(&root, node_server("/")).unwrap();
        std::fs::write(&app, node_server("/app/")).unwrap();
        let output = std::process::Command::new("node")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/start_static_paths.mjs"
            ))
            .arg(root)
            .arg(app)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Node static-path regression tests failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
