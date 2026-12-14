// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Where TanStack Start keeps its routes and generated route tree. Start
//! resolves both from `tanstackStart({ srcDirectory, router })`
//! (start-plugin-core's `parseStartConfig`: `<srcDirectory>/<routesDirectory>`
//! and `<srcDirectory>/<generatedRouteTree>`, default `src/routes` and
//! `src/routeTree.gen.ts`) and passes them to the router generator inline, so
//! they win over tsr.config.json. Extraction records the paths and options
//! that generator ran with when the app's config resolved
//! (`vite_start_router`).

use std::path::{Path, PathBuf};

use crate::OjConfig;

/// The routes directory and generated route tree Start's router generator
/// ran with, absolute, and the generator options it ran with that are data
/// (`virtualRouteConfig`, `indexToken`, `quoteStyle`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StartRouterPaths {
    pub routes_directory: PathBuf,
    pub generated_route_tree: PathBuf,
    pub options: serde_json::Map<String, serde_json::Value>,
}

/// Start's routes directory for the app at `root`.
pub fn start_routes_dir(config: &OjConfig, root: &Path) -> PathBuf {
    match &config.vite_start_router {
        Some(paths) => root.join(&paths.routes_directory),
        None => root.join("src").join("routes"),
    }
}

/// Start's generated route tree for the app at `root`.
pub fn start_route_tree(config: &OjConfig, root: &Path) -> PathBuf {
    match &config.vite_start_router {
        Some(paths) => root.join(&paths.generated_route_tree),
        None => root.join("src").join("routeTree.gen.ts"),
    }
}

/// The code splitter options the app sets that only Start's own splitter
/// runs: a `splitBehavior` function (extraction records it as the word
/// "function", a function being no data) and `compilerPlugins`, the hooks
/// router-plugin calls on the Babel AST of each route it compiles. Empty
/// for a config setting neither (`defaultBehavior` is data oj's splitter
/// reads; `deleteNodes` and `addHmr` are Start's own).
pub fn start_splitter_options_for_host(config: &OjConfig) -> Vec<&'static str> {
    let Some(options) = config
        .vite_start_router
        .as_ref()
        .and_then(|r| r.options.get("codeSplittingOptions"))
        .and_then(|o| o.as_object())
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if options.get("splitBehavior").is_some_and(|v| !v.is_null()) {
        out.push("splitBehavior");
    }
    if options
        .get("compilerPlugins")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty())
    {
        out.push("compilerPlugins");
    }
    out
}

/// Whether a Start app's routes are split by Start's own code splitter
/// plugins on the plugin host (the three `tanstack-router:code-splitter:*`
/// plugins per environment and the router generator whose run lists their
/// routes), as under Vite, rather than by oj's splitter: when the config
/// sets a splitter option only they can run
/// ([`start_splitter_options_for_host`]).
pub fn start_routes_split_in_host(config: &OjConfig) -> bool {
    !start_splitter_options_for_host(config).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_router_options(options: serde_json::Value) -> OjConfig {
        OjConfig {
            vite_start_router: Some(StartRouterPaths {
                routes_directory: "src/routes".into(),
                generated_route_tree: "src/routeTree.gen.ts".into(),
                options: options.as_object().cloned().unwrap_or_default(),
            }),
            ..Default::default()
        }
    }

    // A `splitBehavior` function (recorded as "function") and a non-empty
    // `compilerPlugins` list send the routes to Start's splitter on the
    // host; `defaultBehavior`, Start's own `deleteNodes` and `addHmr`, an
    // empty list and a config with no recorded generator run do not.
    #[test]
    fn the_splitter_options_only_starts_splitter_runs_keep_it_on_the_host() {
        assert!(start_splitter_options_for_host(&OjConfig::default()).is_empty());
        assert!(!start_routes_split_in_host(&OjConfig::default()));
        let data_only = with_router_options(serde_json::json!({
            "codeSplittingOptions": {
                "defaultBehavior": [["component"]],
                "deleteNodes": ["ssr"],
                "addHmr": true,
                "compilerPlugins": []
            }
        }));
        assert!(start_splitter_options_for_host(&data_only).is_empty());
        assert!(!start_routes_split_in_host(&data_only));
        let both = with_router_options(serde_json::json!({
            "codeSplittingOptions": {
                "splitBehavior": "function",
                "compilerPlugins": [{ "name": "mine" }]
            }
        }));
        assert_eq!(
            start_splitter_options_for_host(&both),
            ["splitBehavior", "compilerPlugins"]
        );
        assert!(start_routes_split_in_host(&both));
        let plugins_only = with_router_options(serde_json::json!({
            "codeSplittingOptions": { "compilerPlugins": [{}] }
        }));
        assert_eq!(
            start_splitter_options_for_host(&plugins_only),
            ["compilerPlugins"]
        );
    }

    #[test]
    fn start_defaults_without_a_recorded_generator_run() {
        let root = Path::new("/app");
        let config = OjConfig::default();
        assert_eq!(start_routes_dir(&config, root), root.join("src/routes"));
        assert_eq!(
            start_route_tree(&config, root),
            root.join("src/routeTree.gen.ts")
        );
    }

    #[test]
    fn the_recorded_paths_win() {
        let root = Path::new("/app");
        let config = OjConfig {
            vite_start_router: Some(StartRouterPaths {
                routes_directory: "/app/app/pages".into(),
                generated_route_tree: "/app/app/tree.gen.ts".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(start_routes_dir(&config, root), root.join("app/pages"));
        assert_eq!(
            start_route_tree(&config, root),
            root.join("app/tree.gen.ts")
        );
    }
}
