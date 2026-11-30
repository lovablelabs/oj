// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::fs;

use super::{build_app, scratch, write_files};

/// The Vite build manifest is in the generateBundle bundle as a
/// `.vite/manifest.json` asset where Vite's manifest plugin puts it: a build
/// post plugin after the app's, its unordered generateBundle emits the file
/// once every unordered hook of the app's plugins has run, so an app hook
/// with `order: "post"` (@crxjs's web-accessible-resources reads it so)
/// finds it and an unordered hook does not. Here one of each records what
/// it finds, with `build.manifest` on (off, the bundle carries no manifest,
/// as Vite's does not).
#[tokio::test]
async fn generate_bundle_sees_the_vite_manifest_asset() {
    let root = scratch("vbm-in-bundle");
    write_files(
        &root,
        &[
            ("package.json", r#"{"name":"vm-app","version":"1.0.0"}"#),
            ("oj.config.json", r#"{"build":{"manifest":true}}"#),
            ("src/entry.js", "export const v = 1;\nconsole.log(v);\n"),
            (
                "index.html",
                r#"<!doctype html><html><head><title>t</title></head><body><script type="module" src="/src/entry.js"></script></body></html>"#,
            ),
            (
                "oj.plugins.mjs",
                r#"export default [{
  name: "reads-vite-manifest",
  generateBundle: {
    order: "post",
    handler(options, bundle) {
      const m = bundle[".vite/manifest.json"];
      if (m && m.type === "asset" && typeof m.source === "string") {
        this.emitFile({ type: "asset", fileName: "seen-manifest.json", source: m.source });
      }
    },
  },
}, {
  name: "lists-before-the-manifest",
  generateBundle(options, bundle) {
    this.emitFile({ type: "asset", fileName: "seen-before.json", source: JSON.stringify(Object.keys(bundle).sort()) });
  },
}];
"#,
            ),
        ],
    );
    build_app(&root).await.expect("the app builds");

    let raw = fs::read_to_string(root.join("dist/seen-manifest.json"))
        .expect("the plugin read .vite/manifest.json from the generateBundle bundle");
    let manifest: serde_json::Value =
        serde_json::from_str(&raw).expect("the re-emitted manifest is json");
    let entry = manifest
        .as_object()
        .and_then(|m| m.values().find(|e| e["isEntry"] == true))
        .unwrap_or_else(|| panic!("the manifest lists an entry:\n{raw}"));
    assert!(
        entry["file"].as_str().is_some_and(|f| f.ends_with(".js")),
        "the entry maps to a js chunk:\n{raw}"
    );
    let before = fs::read_to_string(root.join("dist/seen-before.json"))
        .expect("the unordered hook recorded the bundle's files");
    assert!(
        !before.contains(".vite/manifest.json"),
        "an unordered hook runs before the manifest plugin's, as under Vite:\n{before}"
    );
}
