// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::fs;

use super::{build_app, scratch, write_files};

/// A binary asset's `source` in the generateBundle bundle is its bytes (a
/// `Uint8Array`, as rolldown's and Vite's hooks see it), never null: a
/// plugin sizing or hashing an image reads them.
#[tokio::test]
async fn generate_bundle_sees_a_binary_assets_bytes() {
    let root = scratch("gb-binary-asset");
    let png: Vec<u8> = (0..6000u32).map(|i| (i % 251) as u8).collect();
    write_files(
        &root,
        &[
            ("package.json", r#"{"name":"gb-bin","version":"1.0.0"}"#),
            (
                "src/entry.js",
                "import pic from \"./pic.png\";\nconsole.log(pic);\n",
            ),
            (
                "index.html",
                r#"<!doctype html><html><head><title>t</title></head><body><script type="module" src="/src/entry.js"></script></body></html>"#,
            ),
            (
                "oj.plugins.mjs",
                r#"export default [{
  name: "reads-binary-asset",
  generateBundle(options, bundle) {
    const asset = Object.values(bundle).find((o) => o.type === "asset" && o.fileName.endsWith(".png"));
    const verdict = {
      found: !!asset,
      isBytes: !!asset && asset.source instanceof Uint8Array,
      length: asset && asset.source ? asset.source.byteLength ?? asset.source.length : null,
      first: asset && asset.source ? asset.source[0] : null,
    };
    this.emitFile({ type: "asset", fileName: "verdict.json", source: JSON.stringify(verdict) });
  },
}];
"#,
            ),
        ],
    );
    fs::write(root.join("src/pic.png"), &png).unwrap();
    build_app(&root).await.expect("the app builds");
    let raw =
        fs::read_to_string(root.join("dist/verdict.json")).expect("the plugin wrote its verdict");
    let verdict: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(verdict["found"], true, "{raw}");
    assert_eq!(
        verdict["isBytes"], true,
        "the source is a Uint8Array: {raw}"
    );
    assert_eq!(verdict["length"], png.len(), "{raw}");
    assert_eq!(verdict["first"], 0, "{raw}");
}
