// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The app's `resolve.alias` as Vite applies it (plugins/index.ts): ahead of
//! every app plugin and the core resolver, the first matching entry rewrites
//! the specifier, and the rewritten id resolves through the rest of the
//! pipeline. A rewritten id nothing resolves stays the answer, as in
//! rolldown's viteAliasPlugin: the import then fails to load, loudly, instead
//! of reaching the later resolvers as the original bare `@/x` and shipping to
//! the browser unresolved.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rolldown_plugin::{
    HookResolveIdArgs, HookResolveIdOutput, HookResolveIdReturn, Plugin, PluginContext,
    PluginContextResolveOptions,
};

use super::facts::AliasEntry;

#[derive(Debug)]
pub(crate) struct AppAliasPlugin {
    pub entries: Vec<AliasEntry>,
}

impl Plugin for AppAliasPlugin {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:app-alias")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::ResolveId
    }

    async fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        let Some(updated) = self.entries.iter().find_map(|e| e.apply(args.specifier)) else {
            return Ok(None);
        };
        let resolved = ctx
            .resolve(
                &updated,
                args.importer,
                Some(PluginContextResolveOptions {
                    import_kind: args.kind,
                    is_entry: args.is_entry,
                    skip_self: true,
                    ..Default::default()
                }),
            )
            .await?;
        if let Ok(found) = resolved {
            return Ok(Some(HookResolveIdOutput::from_resolved_id(found)));
        }
        if !Path::new(&updated).is_absolute() {
            eprintln!(
                "oj: rewrote {} to {updated} but was not an absolute path and was not handled by other plugins. This will lead to duplicated modules for the same path. To avoid duplicating modules, you should resolve to an absolute path.",
                args.specifier
            );
        }
        Ok(Some(HookResolveIdOutput::from_id(updated)))
    }
}

/// The Start manifest of a production server bundle.
///
/// `tanstack-start-manifest:v` is answered by the app's own Start, whose
/// manifest plugins a build hosts: the routes' preloads and scripts built
/// from the client bundle, under Vite's id (`\0tanstack-start-manifest:v`),
/// so a plugin's `transform` sees the module it sees under `vite build`. That
/// manifest names no stylesheet: oj links the client's sheets itself and
/// settles their URLs after the client bundle is written (a plugin's late CSS
/// replaces a sheet). So the framework's import goes to a wrapper oj writes
/// (`_tanstack-start-manifest_v.ts`, named for the chunk name Vite's virtual
/// manifest module gets), which imports the manifest by the same specifier
/// and adds the sheets to the root route. With no Start plugin answering,
/// the wrapper's import ends at oj's own manifest through the alias.
#[derive(Debug)]
pub(crate) struct StartManifestSheets {
    pub wrapper: std::path::PathBuf,
}

pub(crate) const START_MANIFEST: &str = "tanstack-start-manifest:v";

impl StartManifestSheets {
    /// The wrapper module: `sheets` in link order, `client_entry` for the
    /// Start versions that read it at the top level (1.167 and earlier).
    pub fn module(sheets: &[String], client_entry: &str) -> String {
        format!(
            r#"import {{ tsrStartManifest as startManifest }} from "{START_MANIFEST}";
const sheets = {sheets};
const clientEntry = {entry};
const hrefOf = (sheet) => (typeof sheet === "string" ? sheet : sheet?.href);
export const tsrStartManifest = () => {{
  const manifest = startManifest();
  const routes = (manifest.routes ??= {{}});
  const root = (routes.__root__ ??= {{}});
  // The root links every sheet, in the order oj linked them; what Start
  // listed for a route (from the chunks' `importedCss`) is one of them, so
  // it goes from that route and stays with the root alone.
  const ours = new Set(sheets);
  const others = (list) => (list ?? []).filter((sheet) => !ours.has(hrefOf(sheet)));
  const otherAssets = (list) => (list ?? []).filter((asset) => !ours.has(asset?.attrs?.href));
  for (const [id, route] of Object.entries(routes)) {{
    if (id === "__root__" || !route) continue;
    if (route.css) route.css = others(route.css);
    if (route.assets) route.assets = otherAssets(route.assets);
  }}
  root.css = [...sheets, ...others(root.css)];
  root.assets = [
    ...otherAssets(root.assets),
    ...sheets.map((href) => ({{ tag: "link", attrs: {{ rel: "stylesheet", href }} }})),
  ];
  manifest.clientEntry ??= clientEntry;
  return manifest;
}};
"#,
            sheets = serde_json::json!(sheets),
            entry = serde_json::json!(client_entry),
        )
    }
}

impl Plugin for StartManifestSheets {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:start-manifest-sheets")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::ResolveId | rolldown_plugin::HookUsage::Load
    }

    async fn resolve_id(
        &self,
        _ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        if args.specifier != START_MANIFEST || args.importer == Some(WRAPPER_ID) {
            return Ok(None);
        }
        Ok(Some(HookResolveIdOutput::from_id(WRAPPER_ID)))
    }

    async fn load(
        &self,
        _ctx: rolldown_plugin::SharedLoadPluginContext,
        args: &rolldown_plugin::HookLoadArgs<'_>,
    ) -> rolldown_plugin::HookLoadReturn {
        if args.id != WRAPPER_ID {
            return Ok(None);
        }
        let code = std::fs::read_to_string(&self.wrapper)
            .map_err(|e| anyhow::anyhow!("{}: {e}", self.wrapper.display()))?;
        Ok(Some(rolldown_plugin::HookLoadOutput {
            code: code.into(),
            module_type: Some(rolldown_common::ModuleType::Js),
            ..Default::default()
        }))
    }
}

/// The wrapper's module id: virtual, as Start's own manifest module is
/// (`\0tanstack-start-manifest:v`), so the chunk holding both gets no
/// sourcemap, as under `vite build` (rolldown maps no virtual module), and
/// keeps the name Vite's chunk has (rolldown sanitizes either id to
/// `_tanstack-start-manifest_v`). The manifest keys the chunk by Vite's
/// module, `\0` dropped: [`WRAPPER_VITE_KEY`].
pub(crate) const WRAPPER_ID: &str = "\0tanstack-start-manifest_v";
pub(crate) const WRAPPER_VITE_KEY: &str = "tanstack-start-manifest:v";

/// tsconfig `paths` as the app's Vite applies them, where vite:resolve
/// sits, ahead of rolldown's own resolver, which applies them natively
/// (oxc's order, ahead of packages):
/// `oj_resolver::OjResolver::tsconfig_answer`. `native_after` lets that
/// native resolution take what Vite's resolve plugin leaves, as `vite build`
/// does (a dev server never does).
pub(crate) struct TsconfigPathsPlugin {
    resolver: oj_resolver::OjResolver,
    /// For a `require()`: `require` in place of `import` (getConditions).
    require: oj_resolver::OjResolver,
    native_after: bool,
}

impl TsconfigPathsPlugin {
    pub fn new(resolver: oj_resolver::OjResolver, native_after: bool) -> Self {
        // Standing in for vite-tsconfig-paths, the resolver reads the
        // tsconfigs now, and names the ones it drops as the plugin does.
        oj_server::report_tsconfig_errors(&resolver);
        TsconfigPathsPlugin {
            require: resolver.require_variant(),
            resolver,
            native_after,
        }
    }
}

impl std::fmt::Debug for TsconfigPathsPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TsconfigPathsPlugin")
    }
}

impl Plugin for TsconfigPathsPlugin {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:tsconfig-paths")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::ResolveId | rolldown_plugin::HookUsage::WatchChange
    }

    // A rebuild after a file appears or goes, or a JSON file (a tsconfig, a
    // package.json) changes, sees the files as they are now.
    async fn watch_change(
        &self,
        _ctx: &PluginContext,
        path: &str,
        event: rolldown_common::WatcherChangeKind,
    ) -> rolldown_plugin::HookNoopReturn {
        if path.ends_with(".json") || !matches!(event, rolldown_common::WatcherChangeKind::Update) {
            // The tsconfig projects go only for a change that can reach
            // them; then the tsconfigs the stand-in drops may have changed,
            // and the line about each is due again.
            let changed = [Path::new(path)];
            let dropped =
                self.resolver.clear_cache_for(changed) | self.require.clear_cache_for(changed);
            if dropped {
                oj_server::report_tsconfig_errors(&self.resolver);
            }
        }
        Ok(())
    }

    async fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        let spec = args.specifier;
        let Some(importer) = args.importer else {
            return Ok(None);
        };
        if spec.starts_with('.')
            || spec.starts_with('/')
            || spec.contains('\0')
            || spec.contains(':')
        {
            return Ok(None);
        }
        let file = importer.split(['?', '#']).next().unwrap_or(importer);
        let resolver = if args.kind == rolldown_common::ImportKind::Require {
            &self.require
        } else {
            &self.resolver
        };
        let answer = match resolver.tsconfig_answer(Path::new(file), spec, self.native_after) {
            oj_resolver::TsconfigAnswer::File(answer) => answer,
            oj_resolver::TsconfigAnswer::Bundler => return Ok(None),
            // Vite fails the import; so does this bundle.
            oj_resolver::TsconfigAnswer::Unresolved => {
                return Err(anyhow::anyhow!(
                    "Failed to resolve import \"{spec}\" from \"{file}\". Does the file exist?"
                ))
            }
        };
        let resolved = ctx
            .resolve(
                &answer.to_string_lossy(),
                args.importer,
                Some(PluginContextResolveOptions {
                    import_kind: args.kind,
                    is_entry: args.is_entry,
                    skip_self: true,
                    ..Default::default()
                }),
            )
            .await?;
        Ok(resolved.ok().map(HookResolveIdOutput::from_resolved_id))
    }
}

/// The specifier as written, query on, when the asset step resolves it without the query.
#[derive(Hash, PartialEq, Eq)]
pub(crate) struct QueriedImport;

impl rolldown_plugin::typedmap::TypedMapKey for QueriedImport {
    type Value = String;
}

/// `resolve.dedupe` after the app's plugins: a bare import of a listed
/// package resolves from the app root for every importer, as Vite's resolve
/// plugin does with its `dedupe` option, so a copy nested under a
/// dependency's own node_modules never becomes a second instance. Where the
/// root has no such package or file the importer's own lookup stands; any
/// other error from the root's copy (a subpath its `exports` hide) fails.
#[derive(Debug)]
pub(crate) struct DedupePlugin {
    /// A stand-in importer at the root: a bare id resolves from there as a
    /// package only, never as a path (no importer would fall back to the cwd).
    root_importer: PathBuf,
    dedupe: HashSet<String>,
}

impl DedupePlugin {
    /// None for an empty list.
    pub fn new(root: &Path, dedupe: Vec<String>) -> Option<Self> {
        (!dedupe.is_empty()).then(|| DedupePlugin {
            root_importer: root.join("__oj_importer__.js"),
            dedupe: dedupe.into_iter().collect(),
        })
    }
}

impl Plugin for DedupePlugin {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:dedupe")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::ResolveId
    }

    async fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        use rolldown_common::ImportKind;
        use rolldown_resolver::ResolveError;
        let spec = args.specifier;
        let Some(importer) = args.importer else {
            return Ok(None);
        };
        if !matches!(
            args.kind,
            ImportKind::Import | ImportKind::DynamicImport | ImportKind::Require
        ) || !oj_resolver::dedupes(
            &self.dedupe,
            args.custom.get(&QueriedImport).map_or(spec, String::as_str),
        ) {
            return Ok(None);
        }
        // Through the bundle's resolution (the plugins after this one, then
        // rolldown's resolver), as Vite's resolve plugin resolves a deduped
        // package from the root; never this plugin again.
        let options = |skip_self: bool| {
            Some(rolldown_plugin::PluginContextResolveOptions {
                import_kind: args.kind,
                is_entry: false,
                skip_self,
                custom: std::sync::Arc::clone(&args.custom),
                attributes: args.attributes.clone(),
            })
        };
        let root_importer = self.root_importer.to_string_lossy();
        let from_root = match ctx
            .resolve(spec, Some(&root_importer), options(true))
            .await?
        {
            Ok(resolved) => resolved,
            // A Node built-in stays the bundler's (external on a Node platform).
            Err(ResolveError::NotFound(_) | ResolveError::Builtin { .. }) => return Ok(None),
            // The root's `browser` field maps the package to `false`: an empty module, as rolldown gives it.
            Err(ResolveError::Ignored(path)) => {
                return Ok(Some(HookResolveIdOutput::from_resolved_id(
                    rolldown_common::ResolvedId {
                        id: rolldown_common::ModuleId::new_empty(&path.to_string_lossy()),
                        ..Default::default()
                    },
                )))
            }
            Err(e) => anyhow::bail!(
                "cannot resolve \"{spec}\" from the root's copy of \"{}\" (resolve.dedupe): {e}",
                oj_resolver::package_name(spec)
            ),
        };
        let file = importer.split(['?', '#']).next().unwrap_or(importer);
        if Path::new(file).is_absolute() {
            if let Ok(Ok(own)) = ctx.resolve(spec, Some(file), options(true)).await {
                if own.id == from_root.id {
                    return Ok(None);
                }
            }
        }
        Ok(Some(HookResolveIdOutput::from_resolved_id(from_root)))
    }
}

/// `#tanstack-start-plugin-adapters`, as Start resolves it with no
/// serialization adapters configured: the framework's own
/// `empty-plugin-adapters.js` beside the importing module (start-client-core's
/// and start-server-core's dist each carry one), so the chunk it makes is
/// named as under `vite build`; where no such sibling exists, oj's stub of
/// the same module.
#[derive(Debug)]
pub(crate) struct StartPluginAdapters {
    pub stub: std::path::PathBuf,
}

pub(crate) const START_PLUGIN_ADAPTERS: &str = "#tanstack-start-plugin-adapters";

impl Plugin for StartPluginAdapters {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:start-plugin-adapters")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::ResolveId
    }

    async fn resolve_id(
        &self,
        _ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        if args.specifier != START_PLUGIN_ADAPTERS {
            return Ok(None);
        }
        let sibling = args
            .importer
            .and_then(|from| Path::new(from).parent())
            .map(|dir| dir.join("empty-plugin-adapters.js"))
            .filter(|file| file.is_file());
        let id = sibling.unwrap_or_else(|| self.stub.clone());
        Ok(Some(HookResolveIdOutput::from_id(
            id.to_string_lossy().into_owned(),
        )))
    }
}
