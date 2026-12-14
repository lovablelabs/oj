// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Whether a Start app's routes are split by oj's own route code splitter
//! (`oj_compiler::route_split`) or by Start's splitter plugins on the
//! plugin host, as under Vite: by what the config asks of the splitter,
//! and by which `@tanstack/router-plugin` the app installs.

use std::ops::RangeInclusive;
use std::path::Path;

/// The router-plugin 1.x minors whose code splitter oj's follows. The port
/// is checked statement by statement against 1.168.43's own snapshot
/// fixtures (`oj_compiler::route_split::ported_tests`), and the refresh
/// code it adds to a dev client's route calls `router._replaceRouteChunk`,
/// which the router a 1.168 Start installs has (from
/// [`NATIVE_ROUTE_SPLIT_FIRST_PATCH`] on). Another minor's splitter may
/// write something else, or write for another router, so an app on one
/// keeps Start's splitter plugins on the plugin host. For a bump: refresh
/// the fixture copy to the new version, port what changed, then raise the
/// upper bound here.
pub const NATIVE_ROUTE_SPLIT_MINORS: RangeInclusive<u64> = 168..=168;

/// The first patch of the lowest minor the gate admits whose splitter the
/// port follows: router-plugin 1.168.24 is where the refresh code's
/// `router._replaceRouteChunk` and `_refreshRoute` arrived, with
/// router-core 1.171.16; 1.168.0 to 1.168.23 write an older refresh block
/// for a router without them, so an app on one keeps Start's splitter on
/// the host. From 1.168.24 to 1.168.48 the splitter's sources are the same.
pub const NATIVE_ROUTE_SPLIT_FIRST_PATCH: u64 = 24;

/// The version of the `@tanstack/router-plugin` the Start plugin loads
/// ([`super::start_router_plugin`]: the copy start-plugin-core imports),
/// or None when a link of the chain is not installed or the package's
/// manifest has no version.
pub fn installed_router_plugin_version(root: &Path) -> Option<String> {
    let dir = super::start_router_plugin(root)?;
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let pkg: serde_json::Value = serde_json::from_str(&text).ok()?;
    pkg.get("version")?.as_str().map(String::from)
}

/// Whether oj's splitter writes what this router-plugin version's would.
pub fn native_route_split_version(version: &str) -> bool {
    let mut parts = version.split(['.', '-']).map(|p| p.parse::<u64>().ok());
    match (
        parts.next().flatten(),
        parts.next().flatten(),
        parts.next().flatten(),
    ) {
        (Some(1), Some(minor), Some(patch)) => {
            NATIVE_ROUTE_SPLIT_MINORS.contains(&minor)
                && (minor != *NATIVE_ROUTE_SPLIT_MINORS.start()
                    || patch >= NATIVE_ROUTE_SPLIT_FIRST_PATCH)
        }
        _ => false,
    }
}

/// The versions the gate admits, as a line says them: `1.168.24 on`, or
/// `1.167.24 through 1.168`.
fn followed_minors() -> String {
    let (start, end) = (
        NATIVE_ROUTE_SPLIT_MINORS.start(),
        NATIVE_ROUTE_SPLIT_MINORS.end(),
    );
    let first = NATIVE_ROUTE_SPLIT_FIRST_PATCH;
    if start == end {
        format!("1.{start}.{first} on")
    } else {
        format!("1.{start}.{first} through 1.{end}")
    }
}

/// Why a Start app's routes are split by Start's own splitter plugins on
/// the plugin host (the three `tanstack-router:code-splitter:*` plugins per
/// environment and the router generator whose run lists their routes), as
/// under Vite, rather than by oj's: None when oj's splits them. The config
/// sets a splitter option only Start's splitter can run
/// (`oj_config::start_splitter_options_for_host`), or the installed
/// `@tanstack/router-plugin` is one whose splitter oj's port does not
/// follow ([`NATIVE_ROUTE_SPLIT_MINORS`]), a version oj cannot read
/// included. A host told so keeps those plugins in; one that is not runs
/// none of Start's.
pub fn start_routes_split_in_host(root: &Path, config: &oj_config::OjConfig) -> Option<String> {
    let options = oj_config::start_splitter_options_for_host(config);
    if !options.is_empty() {
        let named: Vec<String> = options
            .iter()
            .map(|o| format!("codeSplittingOptions.{o}"))
            .collect();
        return Some(format!("{} set", named.join(" and ")));
    }
    match installed_router_plugin_version(root) {
        None => Some("@tanstack/router-plugin version unknown".to_string()),
        Some(version) if !native_route_split_version(&version) => Some(format!(
            "@tanstack/router-plugin {version} installed, oj's splitter follows {}",
            followed_minors()
        )),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn pkg(dir: &Path, name: &str, version: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            format!(r#"{{"name":"{name}","version":"{version}"}}"#),
        )
        .unwrap();
    }

    /// Start's chain under `from` as npm nests it when the hoisted copies
    /// differ: react-start, start-plugin-core under it, router-plugin under
    /// that, with `version`; the router generator hoisted.
    fn chain(from: &Path, version: &str) -> PathBuf {
        let nm = from.join("node_modules/@tanstack");
        let react_start = nm.join("react-start");
        pkg(&react_start, "@tanstack/react-start", "1.168.44");
        let core = react_start.join("node_modules/@tanstack/start-plugin-core");
        pkg(&core, "@tanstack/start-plugin-core", "1.171.34");
        let plugin = core.join("node_modules/@tanstack/router-plugin");
        pkg(&plugin, "@tanstack/router-plugin", version);
        pkg(
            &nm.join("router-generator"),
            "@tanstack/router-generator",
            "1.167.28",
        );
        plugin
    }

    fn with_router_options(options: serde_json::Value) -> oj_config::OjConfig {
        oj_config::OjConfig {
            vite_start_router: Some(oj_config::StartRouterPaths {
                routes_directory: "src/routes".into(),
                generated_route_tree: "src/routeTree.gen.ts".into(),
                options: options.as_object().cloned().unwrap_or_default(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn the_gate_reads_the_major_and_minor() {
        assert!(native_route_split_version("1.168.24"));
        assert!(native_route_split_version("1.168.43"));
        assert!(native_route_split_version("1.168.48"));
        // 1.168.0 to 1.168.23 add a refresh block for a router without
        // `_replaceRouteChunk` (router-core 1.171.15 and before).
        assert!(!native_route_split_version("1.168.0"));
        assert!(!native_route_split_version("1.168.23"));
        assert!(!native_route_split_version("1.168"));
        assert!(native_route_split_version("1.168.99-beta.2"));
        assert!(!native_route_split_version("1.167.28"));
        assert!(!native_route_split_version("1.169.0"));
        assert!(!native_route_split_version("2.168.0"));
        assert!(!native_route_split_version("0.168.0"));
        assert!(!native_route_split_version("1"));
        assert!(!native_route_split_version("next"));
        assert!(!native_route_split_version(""));
    }

    #[test]
    fn the_version_is_the_chains_router_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app");
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(
            installed_router_plugin_version(&root),
            None,
            "nothing installed"
        );
        // A hoisted copy alone is not what start-plugin-core imports: the
        // chain has to reach it.
        pkg(
            &root.join("node_modules/@tanstack/router-plugin"),
            "@tanstack/router-plugin",
            "1.168.48",
        );
        assert_eq!(
            installed_router_plugin_version(&root),
            None,
            "no chain to it"
        );
        let nested = chain(&root, "1.168.30");
        assert_eq!(
            installed_router_plugin_version(&root).as_deref(),
            Some("1.168.30"),
            "the nested copy start-plugin-core resolves, not the hoisted one"
        );
        std::fs::remove_dir_all(nested.parent().unwrap().parent().unwrap()).unwrap();
        assert_eq!(
            installed_router_plugin_version(&root).as_deref(),
            Some("1.168.48"),
            "with no nested copy, the hoisted one is what it resolves"
        );
        std::fs::write(
            root.join("node_modules/@tanstack/router-plugin/package.json"),
            r#"{"name":"@tanstack/router-plugin"}"#,
        )
        .unwrap();
        assert_eq!(
            installed_router_plugin_version(&root),
            None,
            "no version to read"
        );
    }

    #[test]
    fn the_version_is_the_config_packages_chain_when_the_app_has_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app");
        chain(&root, "1.170.2");
        let package = root
            .join("node_modules")
            .join(super::super::static_start_config::CONFIG_PACKAGE);
        pkg(&package, "config-package", "0.3.0");
        chain(&package, "1.168.43");
        assert_eq!(
            installed_router_plugin_version(&root).as_deref(),
            Some("1.168.43"),
            "the package's own chain, as the Start plugin it imports resolves"
        );
    }

    #[test]
    fn the_routes_split_in_host_for_the_options_or_the_version() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app");
        std::fs::create_dir_all(&root).unwrap();
        let plain = oj_config::OjConfig::default();
        assert_eq!(
            start_routes_split_in_host(&root, &plain).as_deref(),
            Some("@tanstack/router-plugin version unknown"),
            "nothing installed: the host's splitter, as under Vite"
        );
        let plugin = chain(&root, "1.168.30");
        assert_eq!(
            start_routes_split_in_host(&root, &plain),
            None,
            "oj's splitter"
        );
        let options = with_router_options(serde_json::json!({
            "codeSplittingOptions": { "splitBehavior": "function" }
        }));
        assert_eq!(
            start_routes_split_in_host(&root, &options).as_deref(),
            Some("codeSplittingOptions.splitBehavior set"),
            "an option only Start's splitter runs, whatever the version"
        );
        let data_only = with_router_options(serde_json::json!({
            "codeSplittingOptions": { "defaultBehavior": [["component"]] }
        }));
        assert_eq!(start_routes_split_in_host(&root, &data_only), None);
        for version in ["1.167.28", "1.168.23", "1.170.2"] {
            pkg(&plugin, "@tanstack/router-plugin", version);
            let why = format!(
                "@tanstack/router-plugin {version} installed, oj's splitter follows {}",
                followed_minors()
            );
            assert_eq!(
                start_routes_split_in_host(&root, &plain).as_deref(),
                Some(why.as_str()),
                "{version}"
            );
            assert_eq!(
                start_routes_split_in_host(&root, &options).as_deref(),
                Some("codeSplittingOptions.splitBehavior set"),
                "the option is said first"
            );
        }
    }
}
