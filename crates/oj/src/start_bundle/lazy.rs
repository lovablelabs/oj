// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Every `import()` of the hot client bundle goes through the page's module
//! registry instead of a chunk file name fixed when the page loaded, so an
//! open page importing a module for the first time runs its current code and
//! binds to the current instances of the modules it already has, as a page
//! under Vite's dev server does (its `import()` is a request the server
//! answers with the module as it is now).
//!
//! The mechanism is rolldown's: an `import()` whose target id ends in
//! `?rolldown-lazy=1` renders as `__rolldown_runtime__.requestLazy(id, proxy)`
//! and the dev engine compiles the target for the page that asks
//! (`DevEngine::render_patch`). rolldown's own plugin for it
//! (rolldown_plugin_lazy_compilation) leaves the target out of the graph
//! until a page asks; this one keeps it in from the first build (the proxy
//! always imports its target), so the bundle's module closure, its style
//! sheets, the watched files and the hot patches are what they were.

use std::borrow::Cow;
use std::sync::Arc;

use arcstr::ArcStr;
use rolldown_common::{is_lazy_proxy, lazy_proxy_target, ImportKind, LAZY_PROXY_QUERY};
use rolldown_plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs, HookResolveIdOutput,
    HookResolveIdReturn, HookUsage, Plugin, PluginContext, PluginContextResolveOptions,
    SharedLoadPluginContext,
};
use rolldown_utils::dashmap::FxDashMap;

#[derive(Debug, Default)]
pub(crate) struct LazyImports {
    /// Each proxy id and how its target resolved.
    proxies: FxDashMap<ArcStr, Target>,
}

#[derive(Debug)]
struct Target {
    side_effects: Option<rolldown_common::side_effects::HookSideEffects>,
    package_json_path: Option<String>,
}

impl LazyImports {
    fn proxy(id: ArcStr) -> HookResolveIdOutput {
        HookResolveIdOutput {
            module_options_receipt: None,
            js_meta: None,
            id,
            external: None,
            normalize_external_id: None,
            side_effects: None,
            package_json_path: None,
            attributes: None,
        }
    }
}

impl Plugin for LazyImports {
    fn name(&self) -> Cow<'static, str> {
        "oj:start-lazy-imports".into()
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load
    }

    async fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        if is_lazy_proxy(args.specifier) && self.proxies.contains_key(args.specifier) {
            return Ok(Some(Self::proxy(args.specifier.into())));
        }
        if !matches!(args.kind, ImportKind::DynamicImport) || !args.attributes.is_empty() {
            return Ok(None);
        }
        // The proxy's own `import()` of its target is the edge into the real
        // module: the id as it resolved the first time, never resolved again
        // (a virtual id is no specifier any plugin answers).
        if let Some(importer) = args.importer.filter(|i| is_lazy_proxy(i)) {
            if let Some(target) = self.proxies.get(importer) {
                if lazy_proxy_target(importer) == Some(args.specifier) {
                    return Ok(Some(HookResolveIdOutput {
                        side_effects: target.side_effects,
                        package_json_path: target.package_json_path.clone(),
                        ..Self::proxy(args.specifier.into())
                    }));
                }
                return Ok(None);
            }
        }
        // What the specifier does not resolve to is not this plugin's to
        // report: left to the resolution that follows, the import fails the
        // bundle as an unresolved import that names it and its importer, as
        // it does without this plugin.
        let Ok(Ok(target)) = ctx
            .resolve(
                args.specifier,
                args.importer,
                Some(PluginContextResolveOptions {
                    import_kind: ImportKind::DynamicImport,
                    is_entry: false,
                    skip_self: true,
                    custom: Arc::clone(&args.custom),
                    attributes: args.attributes.clone(),
                }),
            )
            .await
        else {
            return Ok(None);
        };
        // An external has no factory in the page's registry.
        if target.external.is_external() {
            return Ok(None);
        }
        let id: ArcStr = if is_lazy_proxy(target.id.as_str()) {
            target.id.as_str().into()
        } else {
            format!("{}{LAZY_PROXY_QUERY}", target.id).into()
        };
        self.proxies.insert(
            id.clone(),
            Target {
                side_effects: target.side_effects,
                package_json_path: target
                    .package_json
                    .as_ref()
                    .map(|p| p.realpath().to_string_lossy().into_owned()),
            },
        );
        Ok(Some(Self::proxy(id)))
    }

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        let Some(target) = lazy_proxy_target(args.id) else {
            return Ok(None);
        };
        if !self.proxies.contains_key(args.id) {
            return Ok(None);
        }
        // Never executed: every `import()` of this id renders as a
        // `requestLazy` call.
        let code = format!("import({});\n", serde_json::to_string(target)?);
        Ok(Some(HookLoadOutput {
            code: ArcStr::from(code),
            module_type: Some(rolldown_common::ModuleType::Js),
            ..Default::default()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A set of module numbers as a page's pull names them: a bitset,
    /// base64url without padding, after the `b` prefix (rolldown's
    /// `HmrNumSet`).
    fn num_set(nums: &[u32]) -> String {
        use base64::Engine as _;
        let mut bytes = vec![0u8; nums.iter().map(|n| *n as usize / 8 + 1).max().unwrap_or(0)];
        for n in nums {
            bytes[*n as usize / 8] |= 1 << (n % 8);
        }
        format!(
            "b{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
        )
    }

    /// The numbers and the epoch the entry chunk's `registerGraph` rows give
    /// the modules, by id, as the page's runtime reads them.
    /// The epoch at the head of `rest`, as the rows print it: a hex literal
    /// (`0x84fd624c`) or a decimal one.
    fn parse_epoch(rest: &str) -> Option<u32> {
        let (digits, radix) = match rest.strip_prefix("0x") {
            Some(hex) => (hex, 16),
            None => (rest, 10),
        };
        let digits: String = digits.chars().take_while(char::is_ascii_hexdigit).collect();
        u32::from_str_radix(&digits, radix).ok()
    }

    fn graph_of(code: &str) -> (std::collections::HashMap<String, u32>, u32) {
        // The rows as rendered, whitespace (the pretty printer's) aside.
        let compact: String = code.chars().filter(|c| !c.is_whitespace()).collect();
        let rows = compact
            .split("registerGraph(")
            .nth(1)
            .and_then(|rest| rest.split("});").next())
            .expect("the entry registers its rows");
        let list = |key: &str| -> Vec<String> {
            let from = rows.find(&format!("{key}:[")).map(|at| at + key.len() + 2);
            let Some(from) = from else { return Vec::new() };
            let to = from + rows[from..].find(']').unwrap();
            rows[from..to]
                .split(',')
                .filter(|s| !s.is_empty())
                // A JSON string (`"\u0000virtual"`), or a number.
                .map(|s| {
                    serde_json::from_str::<String>(s.trim())
                        .unwrap_or_else(|_| s.trim().to_string())
                })
                .collect()
        };
        let ids = list("ids");
        let nums = list("nums");
        let epoch = rows
            .find("epoch:")
            .map(|at| &rows[at + 6..])
            .and_then(parse_epoch)
            .unwrap_or_else(|| panic!("the entry's rows carry the epoch: {rows}"));
        (
            ids.into_iter()
                .zip(nums.into_iter().map(|n| n.parse().unwrap()))
                .collect(),
            epoch,
        )
    }

    /// Rendering a route for a page's `import()` leaves the engine with
    /// nothing to build: the module was in the graph already, so the output
    /// is still current and the next import or edit queues behind no build.
    /// The payload carries the route and the static imports the page has
    /// not run.
    #[tokio::test]
    async fn rendering_a_route_for_a_pull_starts_no_build() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::write(
            dir.join("main.js"),
            "import('./one.js');\nimport('./two.js');\n",
        )
        .unwrap();
        std::fs::write(dir.join("one.js"), "export { dep } from './dep.js';\n").unwrap();
        std::fs::write(dir.join("two.js"), "export const two = 'second';\n").unwrap();
        std::fs::write(dir.join("dep.js"), "export const dep = 'shared';\n").unwrap();

        let builds = Arc::new(AtomicUsize::new(0));
        /// The entry chunk's code and the output's generation.
        type Output = std::sync::Mutex<Option<(String, Option<u32>)>>;
        let output: Arc<Output> = Arc::default();
        let (counted, seen) = (Arc::clone(&builds), Arc::clone(&output));
        let engine = rolldown_dev::DevEngine::new(
            rolldown::BundlerConfig::new(
                rolldown::BundlerOptions {
                    input: Some(vec!["./main.js".to_string().into()]),
                    cwd: Some(dir.clone()),
                    experimental: Some(rolldown::ExperimentalOptions {
                        dev_mode: Some(rolldown_common::DevModeOptions {
                            lazy: Some(false),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                vec![rolldown_plugin::__inner::Pluginable::new_shared(
                    LazyImports::default(),
                )],
            ),
            rolldown_dev::DevOptions {
                on_output: Some(Arc::new(move |result| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    if let Ok(out) = result {
                        let code = out
                            .assets
                            .iter()
                            .find_map(|o| match o {
                                rolldown_common::Output::Chunk(c) if c.is_entry => {
                                    Some(c.code.to_string())
                                }
                                _ => None,
                            })
                            .unwrap_or_default();
                        *seen.lock().unwrap() = Some((code, out.hmr_generation));
                    }
                })),
                watch: Some(rolldown_dev::DevWatchOptions {
                    enabled: Some(false),
                    skip_write: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        engine.run().await.unwrap();
        assert_eq!(builds.load(Ordering::SeqCst), 1, "the first build");
        let (entry, generation) = output.lock().unwrap().clone().expect("an output");
        let (nums, epoch) = graph_of(&entry);
        let generation = generation.expect("a dev output carries its generation");
        // Every `import()` target has a number from the entry's rows, so a
        // page can name it before its first visit.
        let num = |id: &str| nums[id];

        for (name, has) in [
            ("one.js", "shared"),
            ("two.js", "second"),
            ("one.js", "shared"),
        ] {
            // A page that ran the entry alone asks for the route.
            let query = format!(
                "s={epoch}&g={generation}&l={}&e={}&n=1",
                num_set(&[num(name)]),
                num_set(&[num("main.js")])
            );
            let payload = match engine.render_patch(&query).await.unwrap() {
                rolldown_common::HmrPullResponse::Payload(p) => p,
                rolldown_common::HmrPullResponse::Reload { reason } => {
                    panic!("{name}: the pull asked for a reload: {reason}")
                }
            };
            assert!(payload.code.contains(has), "{name}: {}", payload.code);
            assert!(
                payload
                    .code
                    .contains(&format!("registerFactory(\"{name}\"")),
                "{name}: {}",
                payload.code
            );
        }
        // Whatever the pulls queued has run by the time this returns.
        engine.ensure_latest_bundle_output().await.unwrap();
        let state = engine.get_bundle_state().await.unwrap();
        engine.close().await.unwrap();
        assert!(!state.has_stale_output, "the output is still the graph's");
        assert_eq!(
            builds.load(Ordering::SeqCst),
            1,
            "a render for an import started a build"
        );
    }
}
