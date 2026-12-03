// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! An editor's source-tagging plugin, done natively in a serve. Config
//! extraction asked the instance what it does (native-plugins.mjs
//! `isSourceTaggingPlugin`, vite-extract.mjs `sourceTagging`), the plugin
//! host leaves it out, and this module does its two things. (1) Its `pre`
//! resolveId answers `react/jsx-dev-runtime` from every importer but its own
//! module with a virtual module its `load` returns (a wrapper of React's
//! jsxDEV that records each element's source on the DOM node): the import
//! rewrite sends the specifier to that module's URL, Vite's for a `\0` id,
//! and the server compiles the module like any other, so its own import of
//! the runtime reaches the pre-bundle. (2) Its buildStart writes the app's
//! resolved Tailwind theme to `src/tailwind.config.lov.json` and its
//! configureServer rewrites it when `tailwind.config.ts` or a v4 CSS entry
//! changes: an engine job (`source-tagging-theme.mjs`) does the same with
//! the app's own packages. Off the boot's path: the plugin's buildStart ran
//! before Vite listened, but the file is read by an editor on demand, not
//! by the page.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::ServerState;

/// The file the virtual module compiles under: a compile needs a path for
/// its graph node and `import.meta.hot`; nothing is read from it.
const SYNTHETIC_FILE: &str = "__oj_source_tagging_jsx_dev_runtime.js";

/// Vite's spelling of a `\0` in a `/@id/` URL (dev_html's placeholder).
const NULL_BYTE_PLACEHOLDER: &str = "__x00__";

const THEME_SCRIPT: &str = "source-tagging-theme.mjs";
const THEME_JS: &str = include_str!("assets/source-tagging-theme.mjs");

pub(crate) fn synthetic_file(state: &ServerState) -> PathBuf {
    state.root.join(SYNTHETIC_FILE)
}

/// The URL `spec` imported by `importer` is rewritten to: the virtual
/// module's, for `react/jsx-dev-runtime` from every module but that one (the
/// plugin's `!importer.includes("\0jsx-source")`).
pub(crate) fn jsx_dev_runtime_url(
    state: &ServerState,
    spec: &str,
    importer: &str,
) -> Option<String> {
    let runtime = state.source_tagging.as_ref()?.jsx_dev_runtime.as_ref()?;
    if spec != "react/jsx-dev-runtime" || Path::new(importer) == synthetic_file(state) {
        return None;
    }
    Some(format!(
        "/@id/{}",
        runtime.id.replacen('\0', NULL_BYTE_PLACEHOLDER, 1)
    ))
}

/// The module's code when `id` (a decoded `/@id/` request, query and all)
/// names the plugin's module.
pub(crate) fn jsx_dev_runtime_source(state: &ServerState, id: &str) -> Option<String> {
    let runtime = state.source_tagging.as_ref()?.jsx_dev_runtime.as_ref()?;
    (id.split('?').next() == Some(runtime.id.as_str())).then(|| runtime.code.clone())
}

/// The files whose change rewrites the theme, the plugin's watch list:
/// `tailwind.config.ts` and the v4 CSS entry candidates.
fn watched_files(root: &Path) -> [PathBuf; 5] {
    [
        "tailwind.config.ts",
        "src/styles.css",
        "src/index.css",
        "src/globals.css",
        "src/app.css",
    ]
    .map(|rel| root.join(rel))
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// Writes the theme now and after every change to a watched file, when the
/// config's tagger does; on a thread of its own.
pub(crate) fn spawn_tailwind_theme(state: &Arc<ServerState>) {
    if !state
        .source_tagging
        .as_ref()
        .is_some_and(|tagger| tagger.tailwind_theme)
    {
        return;
    }
    let package = state
        .source_tagging
        .as_ref()
        .and_then(|tagger| tagger.package.clone());
    let events = state.watch_feed.subscribe();
    let root = state.root.clone();
    let _ = std::thread::Builder::new()
        .name("oj-source-tagging-theme".into())
        .spawn(move || {
            write_theme(&root, package.as_deref());
            let watched = watched_files(&root);
            let hit = |event: &notify::Event| {
                event
                    .paths
                    .iter()
                    .any(|p| watched.iter().any(|w| same_file(w, p)))
            };
            while let Ok(event) = events.recv() {
                if !hit(&event) {
                    continue;
                }
                // An editor's save is a burst of events: one write for it.
                std::thread::sleep(Duration::from_millis(50));
                while events.try_recv().is_ok() {}
                write_theme(&root, package.as_deref());
            }
        });
}

/// One run of the theme job: the plugin's `run()`, in oj's engine, with the
/// app's own `@tailwindcss/node` (v4) or esbuild and `tailwindcss` (v3),
/// resolved from `package` (the plugin's) first.
fn write_theme(root: &Path, package: Option<&str>) {
    let cache = oj_cache::cache_root(root);
    let _ = std::fs::create_dir_all(&cache);
    if crate::plugins::ensure_asset(&cache, THEME_SCRIPT, THEME_JS).is_err() {
        return;
    }
    let script = cache.join(THEME_SCRIPT);
    let payload = serde_json::json!({ "root": root.to_string_lossy(), "package": package });
    match crate::plugins::run_engine_job_in_process(
        root,
        &script,
        "run",
        payload,
        Some(Duration::from_secs(120)),
    ) {
        Ok(out) => {
            if let Some(error) = out.get("error").and_then(|e| e.as_str()) {
                eprintln!("oj: source tagging: the tailwind theme was not written: {error}");
            } else if let Some(wrote) = out.get("wrote").and_then(|w| w.as_str()) {
                let shown = Path::new(wrote)
                    .strip_prefix(root)
                    .unwrap_or(Path::new(wrote));
                println!("  source tagging: wrote {}", shown.display());
            }
        }
        Err(error) => {
            eprintln!("oj: source tagging: the tailwind theme job failed: {error}");
        }
    }
}
