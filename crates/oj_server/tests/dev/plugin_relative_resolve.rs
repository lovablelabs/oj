// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A relative import a plugin's resolveId claims is written as the url of
//! the file the plugin resolved it to, as Vite's import analysis writes it,
//! so two importers of one file share one module instance. A `/@id/` url
//! carries its importer: each importer would evaluate its own copy, and a
//! module-level singleton (a React context, a store) would split in two.

use crate::{App, INDEX_HTML};

const CONFIG: &str = r#"import { dirname, resolve } from "node:path";
import { existsSync } from "node:fs";

const webVariants = {
  name: "web-variants",
  enforce: "pre",
  resolveId: {
    filter: { id: /^\.\.?\// },
    handler(source, importer) {
      const file = resolve(dirname(importer), source) + ".web.js";
      return existsSync(file) ? file : null;
    },
  },
};

export default { plugins: [webVariants] };
"#;

#[tokio::test(flavor = "multi_thread")]
async fn plugin_resolved_relative_import_is_one_url_for_every_importer() {
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"plugin-relative","version":"1.0.0"}"#,
        ),
        ("vite.config.mjs", CONFIG),
        ("src/main.js", "import \"./a.js\";\nimport \"./b.js\";\n"),
        ("src/a.js", "export * from \"./store\";\n"),
        (
            "src/b.js",
            "export * from \"./store\";\nexport { other } from \"./other\";\n",
        ),
        ("src/store.js", "export const store = \"native\";\n"),
        ("src/store.web.js", "export const store = \"web\";\n"),
        ("src/other.js", "export const other = 1;\n"),
        ("index.html", INDEX_HTML),
    ]);
    let server = app.serve().await;
    server.text("/").await;

    let a = server.text("/src/a.js").await;
    let b = server.text("/src/b.js").await;
    for (name, code) in [("a.js", &a), ("b.js", &b)] {
        assert!(
            code.contains("\"/src/store.web.js"),
            "{name} imports the plugin's file by its own url:\n{code}"
        );
        assert!(
            !code.contains("/@id/"),
            "{name} keeps no per-importer url:\n{code}"
        );
    }
    // The plugin declines `./other`: oj's resolver answers it.
    assert!(
        b.contains("\"/src/other.js"),
        "a declined import resolves natively:\n{b}"
    );
}
