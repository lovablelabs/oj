// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! An object-form `resolveId` whose `filter.id` is a string glob (Vite's
//! pluginFilter: picomatch, `dot: true`) or a flagged RegExp claims the
//! imports it matches, even ones that exist on disk, when the plugin runs
//! before Vite's core resolver (`enforce: "pre"`): Vite offers every import
//! to those hooks first, so oj's resolver steps aside. A plugin after the
//! core resolver sees only what vite:resolve leaves, so a file on disk is
//! oj's whatever the filter says. An exclude-only filter claims nothing, like
//! a function-form hook: oj resolves a file on disk itself and offers the
//! plugin only what it cannot resolve.

use regex::Regex;

use crate::{App, INDEX_HTML};

const PLUGINS: &str = r#"export default [
  {
    name: "glob-filtered",
    enforce: "pre",
    resolveId: {
      filter: { id: "**/*.magic" },
      handler(id) { return "\0magic:" + id; },
    },
    load: {
      filter: { id: /^\0magic:/ },
      handler(id) { return "export default " + JSON.stringify("glob " + id.slice(7)) + ";\n"; },
    },
  },
  {
    name: "flag-filtered",
    enforce: "pre",
    resolveId: {
      filter: { id: /\.MAGIC2$/i },
      handler(id) { return "\0magic2:" + id; },
    },
    load: {
      filter: { id: /^\0magic2:/ },
      handler(id) { return "export default " + JSON.stringify("flag " + id.slice(8)) + ";\n"; },
    },
  },
  {
    name: "exclude-only",
    resolveId: {
      filter: { id: { exclude: /\.css$/ } },
      handler(id) { return id.endsWith(".magic3") ? "\0magic3:" + id : null; },
    },
    load: {
      filter: { id: /^\0magic3:/ },
      handler(id) { return "export default " + JSON.stringify("excl " + id.slice(8)) + ";\n"; },
    },
  },
];
"#;

/// The app of these tests, with `plugins` as its plugin list.
fn app(plugins: &str) -> App {
    App::new(&[
        ("package.json", r#"{"name":"filter-globs","version":"1.0.0"}"#),
        (
            "src/main.js",
            "import a from \"/src/thing.magic\";\nimport b from \"/src/other.magic2\";\nimport c from \"/src/third.magic3\";\nimport d from \"/src/missing.magic3\";\nwindow.__R = [a, b, c, d];\n",
        ),
        ("src/thing.magic", "export default \"disk\";\n"),
        ("src/other.magic2", "export default \"disk\";\n"),
        ("src/third.magic3", "export default \"disk\";\n"),
        ("index.html", INDEX_HTML),
        ("oj.plugins.mjs", plugins),
    ])
}

/// The urls `main` imports, in order.
fn urls(main: &str) -> Vec<String> {
    Regex::new(r#"from "([^"]+)""#)
        .unwrap()
        .captures_iter(main)
        .map(|c| c[1].to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn glob_and_flagged_id_filters_claim_and_exclude_only_falls_back() {
    let app = app(PLUGINS);
    let server = app.serve().await;
    let main = server.text("/src/main.js").await;
    let urls = urls(&main);
    assert_eq!(urls.len(), 4, "four imports rewritten:\n{main}");
    let a = server.text(&urls[0]).await;
    assert!(
        a.contains("glob /src/thing.magic"),
        "the glob-filtered plugin resolved and loaded it ({}):\n{a}",
        urls[0]
    );
    let b = server.text(&urls[1]).await;
    assert!(
        b.contains("flag /src/other.magic2"),
        "the case-insensitive RegExp filter claimed it ({}):\n{b}",
        urls[1]
    );
    let c = server.text(&urls[2]).await;
    assert!(
        c.contains("\"disk\""),
        "an exclude-only filter leaves a file on disk to oj's resolver ({}):\n{c}",
        urls[2]
    );
    let d = server.text(&urls[3]).await;
    assert!(
        d.contains("excl /src/missing.magic3"),
        "an import oj cannot resolve still falls back to it ({}):\n{d}",
        urls[3]
    );
}

// The same filters on plugins after the core resolver: vite:resolve answers
// a file on disk first, so the hooks never see it (under `vite dev` the
// three imports are the files, `?import`-marked); the one no file answers
// still reaches them.
#[tokio::test(flavor = "multi_thread")]
async fn a_filter_on_a_plugin_after_the_core_resolver_claims_no_file_on_disk() {
    let app = app(&PLUGINS.replace("    enforce: \"pre\",\n", ""));
    let server = app.serve().await;
    let main = server.text("/src/main.js").await;
    let urls = urls(&main);
    assert_eq!(urls.len(), 4, "four imports rewritten:\n{main}");
    for url in &urls[..3] {
        let module = server.text(url).await;
        assert!(
            module.contains("\"disk\""),
            "a file on disk is oj's resolver's, not the filter's ({url}):\n{module}"
        );
    }
    let d = server.text(&urls[3]).await;
    assert!(
        d.contains("excl /src/missing.magic3"),
        "an import oj cannot resolve still falls back to the plugin ({}):\n{d}",
        urls[3]
    );
}
