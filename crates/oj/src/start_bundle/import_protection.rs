// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Start's import protection in the dev client bundle, where oj checks
//! imports itself (see `oj_server::import_protection`). It sits where
//! Start's plugin does in Vite's order: after the aliases, ahead of the
//! app's other plugins, resolving through them and the bundler.

use std::borrow::Cow;
use std::sync::Arc;

use oj_server::import_protection::{self, After, Before, ImportProtection, Side};
use rolldown_common::ModuleType;
use rolldown_plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs, HookResolveIdOutput,
    HookResolveIdReturn, HookTransformArgs, HookTransformOutput, HookTransformReturn, HookUsage,
    Plugin, PluginContext, PluginContextResolveOptions, SharedLoadPluginContext,
    SharedTransformPluginContext,
};

#[derive(Debug)]
pub(crate) struct ImportProtectionPlugin(pub Arc<ImportProtection>);

/// A violation as the bundle's error. The prefix is the one Vite puts on an
/// error Start's plugin throws, which tools reading the log match on.
pub(crate) fn violation(message: String) -> anyhow::Error {
    anyhow::anyhow!("Error: [plugin:tanstack-start-core:import-protection] {message}")
}

/// Prints the violations `"mock"` warns about, as Vite prints the plugin's.
pub(crate) fn warn(warnings: &[String]) {
    for warning in warnings {
        import_protection::print_warning(warning);
    }
}

impl Plugin for ImportProtectionPlugin {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:start-import-protection")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load | HookUsage::Transform | HookUsage::WatchChange
    }

    async fn watch_change(
        &self,
        _ctx: &PluginContext,
        path: &str,
        _event: rolldown_common::WatcherChangeKind,
    ) -> rolldown_plugin::HookNoopReturn {
        self.0.changed(Side::Client, path);
        Ok(())
    }

    async fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        if let Some(id) = import_protection::resolve_virtual(args.specifier) {
            return Ok(Some(HookResolveIdOutput::from_id(id)));
        }
        let Some(importer) = args.importer else {
            self.0.add_entry(Side::Client, args.specifier);
            return Ok(None);
        };
        match self
            .0
            .before_resolve(Side::Client, importer, args.specifier)
        {
            Before::Pass => Ok(None),
            Before::Virtual(id) => Ok(Some(HookResolveIdOutput::from_id(id))),
            Before::Denied(message) => Err(violation(message)),
            Before::Mocked(mocked) => {
                warn(&mocked.warnings);
                Ok(mocked.id.map(HookResolveIdOutput::from_id))
            }
            Before::Check => {
                let resolved = ctx
                    .resolve(
                        args.specifier,
                        Some(importer),
                        Some(PluginContextResolveOptions {
                            import_kind: args.kind,
                            is_entry: args.is_entry,
                            skip_self: true,
                            custom: Arc::clone(&args.custom),
                            attributes: args.attributes.clone(),
                        }),
                    )
                    .await?;
                // What nothing resolves is the bundle's own error to report
                // (a denied specifier under "mock" is mocked all the same).
                let found = resolved.ok();
                let file = found
                    .as_ref()
                    .filter(|found| !found.external.is_external())
                    .map(|found| found.id.to_string());
                let own = match self
                    .0
                    .after_resolve(Side::Client, importer, args.specifier, file.as_deref())
                    .map_err(violation)?
                {
                    After::Keep => None,
                    After::Mocked(mocked) => {
                        warn(&mocked.warnings);
                        mocked.id
                    }
                };
                Ok(match own {
                    Some(id) => Some(HookResolveIdOutput::from_id(id)),
                    None => found.map(HookResolveIdOutput::from_resolved_id),
                })
            }
        }
    }

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        if let Some(code) = import_protection::load_virtual(args.id) {
            return Ok(Some(HookLoadOutput {
                code: code.into(),
                module_type: Some(ModuleType::Js),
                ..Default::default()
            }));
        }
        // The file's text as it is when the bundle loads it, ahead of its
        // imports' resolution: what a marker import of it is stamped with,
        // and what a change notification compares the file against. Read
        // here and not in `transform`, whose code the pre-group transforms
        // (the source tags, StyleX) have already rewritten.
        // A package's file is not read for it: one that imports a marker
        // (a rare thing, and a file that does not change) goes unstamped,
        // and its marker is cleared and read again on a change like any
        // file's whose stamp is missing.
        if !args.id.starts_with('\0')
            && !args.id.starts_with("virtual:")
            && !rolldown_common::is_lazy_proxy(args.id)
            && !args.id.contains("/node_modules/")
        {
            let file = args.id.split(['?', '#']).next().unwrap_or(args.id);
            if import_protection::is_script(file) {
                if let Ok(text) = std::fs::read_to_string(file) {
                    self.0.read(Side::Client, file, &text);
                }
            }
        }
        Ok(None)
    }

    async fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        Ok(self
            .0
            .self_denial(Side::Client, args.id, args.code)
            .map(|code| HookTransformOutput {
                code: Some(code),
                ..Default::default()
            }))
    }
}
