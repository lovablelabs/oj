// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A plugin that opens the app's own Vite dev server during `oj build` and
//! loads an app module through it, as a sitemap or llms.txt plugin does in
//! `closeBundle`: the module imports a CommonJS dependency which `require()`s
//! an ES-module-only package that has imports of its own. Vite's module runner
//! registers a module customization hook, and deno_node then took deno_core's
//! import-with-source path for that require, which instantiates the module
//! without loading its imports ("Cannot resolve module \"./Tokenizer.js\" from
//! ..."). The engine's prelude (oj_js's node_require_esm.mjs) loads such a
//! module by its URL instead.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The start-app fixture's install (its `vite`), or None to skip.
fn node_modules() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/start-app/node_modules")
        .canonicalize()
        .ok()
        .filter(|d| d.join("vite/package.json").is_file());
    if dir.is_none() {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "OJ_REQUIRE_FIXTURES is set but the start-app fixture is not installed"
        );
        eprintln!("skipping: npm ci --prefix e2e/fixtures/start-app");
    }
    dir
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn a_plugins_dev_server_loads_a_cjs_dependency_that_requires_an_esm_only_package() {
    let Some(modules) = node_modules() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::os::unix::fs::symlink(&modules, root.join("node_modules")).unwrap();
    write(
        &root.join("package.json"),
        r##"{"name":"require-esm","private":true,"type":"module","imports":{"#vendor/*":"./vendor/*"}}"##,
    );
    write(
        &root.join("index.html"),
        "<!doctype html><script type=\"module\" src=\"/src/main.js\"></script>\n",
    );
    write(&root.join("src/main.js"), "console.log(\"hi\");\n");
    // The app module the plugin loads: it imports an ES-module bridge that
    // imports the CommonJS package by its bare name, so Vite's dev server
    // externalizes the package (a subpath import of the CommonJS file itself
    // would be served as source, where `require` is undefined).
    write(
        &root.join("src/catalog.server.js"),
        "import { clean } from \"#vendor/html-tools/index.js\";\nexport const value = clean(\"<b>x</b>\");\n",
    );
    write(
        &root.join("vendor/html-tools/index.js"),
        "import tools from \"cjs-sanitizer\";\nexport const clean = tools.clean;\n",
    );
    // The CommonJS package, requiring an ES-module-only package from the
    // node_modules beside it, whose entry imports a sibling module.
    write(
        &root.join("vendor/html-tools/node_modules/cjs-sanitizer/package.json"),
        r#"{"name":"cjs-sanitizer","version":"1.0.0","main":"index.js"}"#,
    );
    write(
        &root.join("vendor/html-tools/node_modules/cjs-sanitizer/index.js"),
        "const { parse } = require(\"esm-parser\");\nmodule.exports = { clean: (s) => parse(s).text };\n",
    );
    write(
        &root.join("vendor/html-tools/node_modules/esm-parser/package.json"),
        r#"{"name":"esm-parser","version":"1.0.0","type":"module","exports":{".":{"default":"./dist/index.js"}}}"#,
    );
    write(
        &root.join("vendor/html-tools/node_modules/esm-parser/dist/index.js"),
        "import { tokenize } from \"./Tokenizer.js\";\nexport function parse(s) { return { text: tokenize(s).join(\"\") }; }\n",
    );
    write(
        &root.join("vendor/html-tools/node_modules/esm-parser/dist/Tokenizer.js"),
        "export function tokenize(s) { return s.replace(/<[^>]*>/g, \"\").split(\"\"); }\n",
    );
    write(
        &root.join("vite.config.js"),
        r#"export default {
  logLevel: "error",
  plugins: [{
    name: "catalog",
    apply: "build",
    async closeBundle() {
      const vite = await import("vite");
      const server = await vite.createServer({
        configFile: false,
        root: process.cwd(),
        appType: "custom",
        logLevel: "error",
        server: { middlewareMode: true, hmr: false, watch: null },
        optimizeDeps: { noDiscovery: true },
      });
      try {
        const m = await server.ssrLoadModule("/src/catalog.server.js");
        console.log("CATALOG " + m.value);
      } finally {
        await server.close();
      }
    },
  }],
};
"#,
    );
    let out = Command::new(env!("CARGO_BIN_EXE_oj"))
        .arg("build")
        .arg(&root)
        .current_dir(&root)
        .output()
        .unwrap();
    let log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "oj build failed:\n{log}");
    assert!(
        log.contains("CATALOG x"),
        "the plugin's dev server loaded the module through the CommonJS dependency and its ESM-only package:\n{log}"
    );
}
