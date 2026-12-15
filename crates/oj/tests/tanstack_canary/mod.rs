// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The canary fixture: `OJ_TANSTACK_CANARY_FIXTURE` names an installed
//! Start app (a copy of e2e/fixtures/start-app with the latest
//! `@tanstack/react-start`, `@tanstack/react-router`, `vite` and
//! `@vitejs/plugin-react` installed) that the parity tests run over beside
//! the pinned fixtures, so a job can watch the latest release. Each test
//! that takes it prints one `canary:` line naming the installed versions
//! and its verdict.

#![allow(dead_code)]

use std::fmt;
use std::path::{Path, PathBuf};

/// The canary fixture's root, canonical; None when the variable is unset.
/// Set to anything but an installed Start app, a failure: a job that
/// built the fixture wrong should not pass for want of it.
pub fn fixture() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("OJ_TANSTACK_CANARY_FIXTURE")?);
    assert!(
        dir.is_absolute()
            && dir
                .join("node_modules/@tanstack/react-start/package.json")
                .is_file(),
        "OJ_TANSTACK_CANARY_FIXTURE={} is not an installed Start app",
        dir.display()
    );
    Some(dir.canonicalize().unwrap())
}

/// `node_modules/<name>` as Node resolves it from the package at `from`:
/// the first `node_modules` holding it, from `from`'s own up through its
/// parents, by its real path (an install linked into the app counts as
/// the app's).
pub fn package_dir(from: &Path, name: &str) -> Option<PathBuf> {
    let from = from.canonicalize().ok()?;
    from.ancestors().find_map(|dir| {
        let candidate = dir.join("node_modules").join(name);
        candidate
            .join("package.json")
            .is_file()
            .then(|| candidate.canonicalize().ok())
            .flatten()
    })
}

/// The `version` of the package at `dir`.
pub fn version_of(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(json.get("version")?.as_str()?.to_string())
}

/// The versions a Start app installs, as the Start plugin would load them:
/// `@tanstack/start-plugin-core` from `@tanstack/react-start`'s directory,
/// `@tanstack/router-plugin` and `@tanstack/router-generator` from the
/// plugin core's; vite, the React plugin and the router from the root.
/// A link not installed is `?`.
pub struct Versions {
    pub react_start: String,
    pub start_plugin_core: String,
    pub router_plugin: String,
    pub router_generator: String,
    pub react_router: String,
    pub vite: String,
    pub plugin_react: String,
}

pub fn versions(root: &Path) -> Versions {
    let version = |dir: Option<PathBuf>| {
        dir.and_then(|d| version_of(&d))
            .unwrap_or_else(|| "?".to_string())
    };
    let react_start = package_dir(root, "@tanstack/react-start");
    let core = react_start
        .as_deref()
        .and_then(|d| package_dir(d, "@tanstack/start-plugin-core"));
    let plugin = core
        .as_deref()
        .and_then(|d| package_dir(d, "@tanstack/router-plugin"));
    let generator = core
        .as_deref()
        .and_then(|d| package_dir(d, "@tanstack/router-generator"));
    Versions {
        react_start: version(react_start),
        start_plugin_core: version(core),
        router_plugin: version(plugin),
        router_generator: version(generator),
        react_router: version(package_dir(root, "@tanstack/react-router")),
        vite: version(package_dir(root, "vite")),
        plugin_react: version(package_dir(root, "@vitejs/plugin-react")),
    }
}

impl fmt::Display for Versions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "@tanstack/react-start {}, start-plugin-core {}, router-plugin {}, \
             router-generator {}, react-router {}, vite {}, @vitejs/plugin-react {}",
            self.react_start,
            self.start_plugin_core,
            self.router_plugin,
            self.router_generator,
            self.react_router,
            self.vite,
            self.plugin_react
        )
    }
}
