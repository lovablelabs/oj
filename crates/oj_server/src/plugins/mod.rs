// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use oj_resolver::OjResolver;

pub const PLUGIN_HOST_JS: &str = include_str!("../assets/plugin-host.mjs");
/// Sibling module the plugin host and preseed optimizer child import as `./discovered-deps.mjs`.
pub const DISCOVERED_DEPS_JS: &str = include_str!("../assets/discovered-deps.mjs");
/// Sibling module (`./vite-config-node.mjs`) of every script that has Vite load
/// the app's config file: the plugin host, the extractor, the preseed child and
/// the Start scripts.
pub const VITE_CONFIG_NODE_JS: &str = include_str!("../assets/vite-config-node.mjs");
pub const NATIVE_PLUGINS_JS: &str = include_str!("../assets/native-plugins.mjs");
/// Sibling module (`./vite-html.mjs`) of the plugin host: Vite's dev HTML transform.
pub const VITE_HTML_JS: &str = include_str!("../assets/vite-html.mjs");
pub const SOURCEMAP_COMBINE_JS: &str = include_str!("../assets/sourcemap-combine.mjs");
/// Vite's own picomatch and tinyglobby, loaded from the app's vite: a Start
/// asset, which the plugin host imports as `./start/vite-globs.mjs`.
pub const VITE_GLOBS_JS: &str = include_str!("../assets/start/vite-globs.mjs");
/// The picomatch and tinyglobby releases `vite-globs.mjs` falls back to,
/// bundled into one module.
pub const GLOB_LIBS_JS: &str = include_str!("../assets/start/glob-libs.mjs");

/// Writes `start/vite-globs.mjs` and its fallback under the cache root, where
/// the plugin host and the dep optimizer (both at the root) import them, and
/// where the Start scripts are written beside them.
pub(crate) fn ensure_glob_assets(cache_root: &Path) -> std::io::Result<()> {
    let dir = cache_root.join("start");
    ensure_asset(&dir, "vite-globs.mjs", VITE_GLOBS_JS)?;
    ensure_asset(&dir, "glob-libs.mjs", GLOB_LIBS_JS)
}
/// Sibling module (`./plugin-host-boot.mjs`) of the plugin host: what its
/// engine runs before the host module is imported.
pub const PLUGIN_HOST_BOOT_JS: &str = include_str!("../assets/plugin-host-boot.mjs");

/// Idempotent, atomic materialization of an embedded asset into `dir`. The
/// tmp name is unique per call: the plugin host and the config extractor
/// write the same sibling from two threads of one process at boot, and a
/// shared tmp let one rename it away before the other's rename.
pub(crate) fn ensure_asset(dir: &Path, name: &str, bytes: &str) -> std::io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = dir.join(name);
    if std::fs::read(&path).ok().as_deref() == Some(bytes.as_bytes()) {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!("{name}.tmp-{}-{seq}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &path)
}
pub const VITE_EXTRACT_JS: &str = include_str!("../assets/vite-extract.mjs");

/// The host's `getServeInfo` report: how requests are served.
#[derive(Debug, Default, Clone, Copy)]
pub struct ServeInfo {
    /// Loopback port of the configureServer middleware stack, when any plugin
    /// registered a middleware.
    pub middleware_port: Option<u16>,
    /// Real runner-backed Vite DevEnvironments were built (the Environment-API
    /// path): documents are served by the plugin middleware.
    pub runner_environments: bool,
}

impl ServeInfo {
    /// The `{ middlewarePort, runnerEnvironments }` shape, shared by the host's
    /// `getServeInfo` RPC reply and its `{ ojServeInfo: ... }` stdout push.
    pub(crate) fn from_json(v: &serde_json::Value) -> ServeInfo {
        ServeInfo {
            middleware_port: v
                .get("middlewarePort")
                .and_then(|p| p.as_u64())
                .and_then(|p| u16::try_from(p).ok()),
            runner_environments: v
                .get("runnerEnvironments")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
        }
    }
}

#[derive(Debug)]
pub struct EmittedFile {
    pub file_name: String,
    /// The file's bytes (a text's UTF-8, a binary's as emitted).
    pub source: Vec<u8>,
}

/// A plugin resolveId result as Rollup keeps it: the id, whether it is
/// external (`true`, or `"absolute"` / `"relative"` for how it is written),
/// and its side-effect flag when the plugin set one.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedId {
    pub id: String,
    pub external: Option<serde_json::Value>,
    pub module_side_effects: Option<bool>,
    /// The module's `package.json`, as rolldown's resolved id carries it
    /// (`packageJsonPath`): what tells an ESM module from a CommonJS one
    /// where the file's extension does not (`"type": "module"`).
    pub package_json_path: Option<String>,
}

impl ResolvedId {
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        Some(Self {
            id: v.get("id")?.as_str()?.to_string(),
            external: v.get("external").cloned(),
            module_side_effects: v.get("moduleSideEffects").and_then(|b| b.as_bool()),
            package_json_path: v
                .get("packageJsonPath")
                .and_then(|p| p.as_str())
                .filter(|p| !p.is_empty())
                .map(str::to_string),
        })
    }

    /// Whether the result is external, in any of Rollup's spellings.
    pub fn is_external(&self) -> bool {
        match &self.external {
            Some(serde_json::Value::Bool(b)) => *b,
            Some(serde_json::Value::String(s)) => s == "absolute" || s == "relative",
            _ => false,
        }
    }
}

/// A chunk a plugin asked oj to emit via `this.emitFile({ type: "chunk" })`.
#[derive(Debug, Clone)]
pub struct ChunkEmit {
    pub ref_id: String,
    pub id: String,
    pub name: Option<String>,
    pub file_name: Option<String>,
    /// The emit's `preserveSignature`, as written (`"strict"`,
    /// `"allow-extension"`, `"exports-only"`, `false`); none takes the
    /// build's `preserveEntrySignatures`.
    pub preserve_signature: Option<serde_json::Value>,
}

impl ChunkEmit {
    fn from_value(m: &serde_json::Value) -> Option<Self> {
        Some(Self {
            ref_id: m.get("referenceId")?.as_str()?.to_string(),
            id: m.get("id")?.as_str()?.to_string(),
            name: m.get("name").and_then(|x| x.as_str()).map(str::to_string),
            file_name: m
                .get("fileName")
                .and_then(|x| x.as_str())
                .map(str::to_string),
            preserve_signature: m.get("preserveSignature").filter(|v| !v.is_null()).cloned(),
        })
    }
}

#[inline]
pub fn plugins_file(root: &Path) -> Option<std::path::PathBuf> {
    ["oj.plugins.mjs", "oj.plugins.js"]
        .into_iter()
        .map(|f| root.join(f))
        .find(|p| p.is_file())
}

pub enum PluginSource {
    OjPlugins(std::path::PathBuf),
    ViteConfig(std::path::PathBuf),
}

#[inline]
/// `config` is the CLI's `--config` (resolved against the app root); named, it
/// replaces Vite's default probe entirely.
pub fn vite_config_file(root: &Path, config: Option<&Path>) -> Option<std::path::PathBuf> {
    if let Some(p) = config {
        return p.is_file().then(|| p.to_path_buf());
    }
    // Vite's DEFAULT_CONFIG_FILES order: first existing wins.
    [
        "vite.config.js",
        "vite.config.mjs",
        "vite.config.ts",
        "vite.config.cjs",
        "vite.config.mts",
        "vite.config.cts",
    ]
    .into_iter()
    .map(|f| root.join(f))
    .find(|p| p.is_file())
}

#[inline]
pub fn plugin_source(root: &Path, config: Option<&Path>) -> Option<PluginSource> {
    if config.is_some() {
        return vite_config_file(root, config).map(PluginSource::ViteConfig);
    }
    if let Some(p) = plugins_file(root) {
        return Some(PluginSource::OjPlugins(p));
    }
    vite_config_file(root, config).map(PluginSource::ViteConfig)
}

mod extract;
mod hook_plan;
mod host;
pub(crate) mod route_split_gate;
pub(crate) mod start_compile;
pub(crate) mod static_config;
pub(crate) mod static_start_config;
pub use self::extract::*;
pub use self::hook_plan::*;
pub use self::host::*;
pub use route_split_gate::{
    installed_router_plugin_version, native_route_split_version, start_routes_split_in_host,
    NATIVE_ROUTE_SPLIT_FIRST_PATCH, NATIVE_ROUTE_SPLIT_MINORS,
};
pub use static_start_config::{start_router_generator, start_router_plugin};

// Extraction contract through the REAL in-process engine: one V8 isolate per
// case, serialized on one lock (env-knob tests must hold it too).
#[cfg(test)]
mod engine_extraction_tests;
#[cfg(test)]
mod ensure_asset_tests;
#[cfg(test)]
mod hook_plan_tests;
#[cfg(test)]
mod hook_watch_tests;
#[cfg(test)]
mod host_filter_tests;
#[cfg(test)]
mod import_protection_pass_tests;
#[cfg(test)]
mod plugin_meta_tests;
#[cfg(test)]
pub(crate) mod test_roots;
#[cfg(test)]
mod vite_values_tests;
