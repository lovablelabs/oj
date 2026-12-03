// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! An editor's source-tagging plugin (native-plugins.mjs) is done natively:
//! the import of `react/jsx-dev-runtime` every JSX module takes goes to the
//! plugin's own module, served at Vite's URL for its `\0` id and compiled
//! like any module (its import of the real runtime reaches the pre-bundle),
//! with no plugin host; and the resolved Tailwind theme the plugin writes for
//! the editor is written at boot and again when the Tailwind config changes,
//! by Tailwind v4's design system or v3's resolveConfig.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::{App, INDEX_HTML};

/// The plugin's shape (the hooks of the known one), answering the JSX dev
/// runtime with `runtime` and watching the Tailwind config.
fn config(runtime: &str) -> String {
    format!(
        r#"export default {{
  plugins: [{{
    name: "lovable-plugin",
    enforce: "pre",
    configResolved() {{}},
    async buildStart() {{}},
    configureServer(server) {{
      server.watcher.on("change", () => {{}});
    }},
    resolveId(id, importer) {{
      if (id === "react/jsx-dev-runtime" && !importer?.includes("\0jsx-source")) return "\0jsx-source/jsx-dev-runtime";
      return null;
    }},
    load(id) {{
      return id === "\0jsx-source/jsx-dev-runtime" ? {runtime:?} : null;
    }},
  }}],
}};
"#
    )
}

/// A wrapper of the real runtime, as the known plugin's is.
const RUNTIME: &str = "import * as R from \"react/jsx-dev-runtime\";\nexport const Fragment = R.Fragment;\nexport function jsxDEV(type, props, key, isStatic, source, self) {\n  globalThis.__tagged = (globalThis.__tagged ?? 0) + 1;\n  return R.jsxDEV(type, props, key, isStatic, source, self);\n}\n";

async fn wait_until(mut ready: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn theme_json(out: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(out).ok()?).ok()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_jsx_dev_runtime_import_goes_to_the_plugins_module_with_no_host() {
    crate::require_fixture!("react");
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"tagging","private":true,"dependencies":{"react":"*"}}"#,
        ),
        ("index.html", INDEX_HTML),
        ("src/App.jsx", "export const App = () => <div>hi</div>;\n"),
        (
            "src/main.js",
            "import { App } from \"./App.jsx\";\nwindow.__APP = App;\n",
        ),
        ("vite.config.mjs", &config(RUNTIME)),
    ]);
    app.link_fixture("react");
    let server = app.serve().await;
    assert!(
        server.built.plugin_host.is_none(),
        "the plugin's work is oj's: no host"
    );

    let module = server.text("/src/App.jsx").await;
    assert!(
        module.contains("\"/@id/__x00__jsx-source/jsx-dev-runtime\""),
        "the JSX runtime import goes to the plugin's module:\n{module}"
    );

    let runtime = server.get("/@id/__x00__jsx-source/jsx-dev-runtime").await;
    assert_eq!(runtime.status, 200, "{}", runtime.body);
    assert!(
        runtime.body.contains("__tagged"),
        "the plugin's code is served:\n{}",
        runtime.body
    );
    assert!(
        !runtime.body.contains("__x00__jsx-source"),
        "its own runtime import is not sent back to itself:\n{}",
        runtime.body
    );
    assert!(
        runtime.body.contains("jsx-dev-runtime"),
        "its runtime import reaches the pre-bundle:\n{}",
        runtime.body
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_tailwind_theme_is_written_at_boot_and_again_when_the_css_changes() {
    crate::require_fixture!("tailwindcss", "@tailwindcss/node");
    let css = |color: &str| {
        format!("@import \"tailwindcss\";\n@theme {{\n  --color-brand: {color};\n}}\n")
    };
    let app = App::new(&[
        ("package.json", r#"{"name":"tagging-theme","private":true}"#),
        ("index.html", INDEX_HTML),
        ("src/main.js", "document.body.dataset.ok = \"1\";\n"),
        ("src/index.css", &css("#123456")),
        ("vite.config.mjs", &config("export {};")),
    ]);
    // The whole fixture install: @tailwindcss/node needs its own deps beside it.
    let node_modules = crate::fixture("tailwindcss")
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    std::os::unix::fs::symlink(node_modules, app.root.join("node_modules")).unwrap();
    let server = app.serve().await;

    let out = app.root.join("src/tailwind.config.lov.json");
    let brand = || {
        theme_json(&out).and_then(|json| {
            json["theme"]["colors"]["brand"]
                .as_str()
                .map(str::to_string)
        })
    };
    wait_until(
        || brand().as_deref() == Some("#123456"),
        "the theme written at boot",
    )
    .await;

    app.write(&[("src/index.css", &css("#654321"))]);
    wait_until(
        || brand().as_deref() == Some("#654321"),
        "the theme rewritten after the CSS change",
    )
    .await;
    drop(server);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_v3_tailwind_config_is_bundled_and_resolved_by_the_apps_tailwind() {
    crate::require_fixture!("esbuild", "@esbuild");
    let app = App::new(&[
        ("package.json", r#"{"name":"tagging-v3","private":true}"#),
        ("index.html", INDEX_HTML),
        ("src/main.js", "document.body.dataset.ok = \"1\";\n"),
        ("src/brand.ts", "export const brand: string = \"#abcdef\";\n"),
        (
            "tailwind.config.ts",
            "import type { Config } from \"tailwindcss\";\nimport { brand } from \"./src/brand\";\nexport default { content: [\"./src/**/*.tsx\"], theme: { extend: { colors: { brand } } }, plugins: [require(\"./plugin.cjs\")] } satisfies Config;\n",
        ),
        ("plugin.cjs", "module.exports = { name: \"stub\" };\n"),
        // A v3 `tailwindcss` stand-in: the fixture installs v4, which has no
        // resolveConfig.
        (
            "node_modules/tailwindcss/package.json",
            r#"{"name":"tailwindcss","version":"3.4.17","main":"index.js"}"#,
        ),
        ("node_modules/tailwindcss/index.js", "module.exports = {};\n"),
        (
            "node_modules/tailwindcss/resolveConfig.js",
            "module.exports = (config) => ({ resolved: true, ...config });\n",
        ),
        ("vite.config.mjs", &config("export {};")),
    ]);
    app.link_fixture("esbuild");
    // esbuild's binary package, whatever this platform's is.
    for entry in std::fs::read_dir(crate::fixture("@esbuild").unwrap()).unwrap() {
        let name = entry.unwrap().file_name();
        app.link_fixture(&format!("@esbuild/{}", name.to_string_lossy()));
    }
    let server = app.serve().await;

    let out = app.root.join("src/tailwind.config.lov.json");
    wait_until(|| out.exists(), "the theme written at boot").await;
    let json = theme_json(&out).expect("a JSON theme");
    assert_eq!(json["resolved"], true, "{json}");
    assert_eq!(
        json["theme"]["extend"]["colors"]["brand"], "#abcdef",
        "{json}"
    );
    assert_eq!(json["plugins"][0]["name"], "stub", "{json}");
    assert!(
        !app.root.join(".lov.tailwind.config.js").exists(),
        "the bundled config is removed once read"
    );
    drop(server);
}

/// `config` with `extra` plugins after the source-tagging one.
fn config_with(runtime: &str, extra: &str) -> String {
    config(runtime).replace("  }],\n};", &format!("  }}, {extra}],\n}};"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hosted_plugin_beside_it_keeps_a_host_that_leaves_the_tagging_plugin_out() {
    crate::require_fixture!("react");
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"tagging-hosted","private":true,"dependencies":{"react":"*"}}"#,
        ),
        ("index.html", INDEX_HTML),
        ("src/App.jsx", "export const App = () => <div>hi</div>;\n"),
        (
            "src/main.js",
            "import { App } from \"./App.jsx\";\nwindow.__APP = App;\n",
        ),
        (
            "vite.config.mjs",
            &config_with(
                RUNTIME,
                "{ name: \"user-plugin\", transform(code, id) { return null; } }",
            ),
        ),
    ]);
    app.link_fixture("react");
    let server = app.serve().await;
    let host = server
        .built
        .plugin_host
        .as_ref()
        .expect("the user's plugin keeps a host");
    assert_eq!(
        host.plugin_names().await,
        ["user-plugin"],
        "the host leaves the source-tagging plugin out"
    );
    let module = server.text("/src/App.jsx").await;
    assert!(
        module.contains("\"/@id/__x00__jsx-source/jsx-dev-runtime\""),
        "the JSX runtime import still goes to the plugin's module:\n{module}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lookalike_with_a_hook_oj_does_not_know_stays_hosted_and_oj_leaves_the_runtime_alone() {
    crate::require_fixture!("react");
    let plugin = config(RUNTIME).replace(
        "    load(id) {",
        "    transform(code, id) { return null; },\n    load(id) {",
    );
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"tagging-lookalike","private":true,"dependencies":{"react":"*"}}"#,
        ),
        ("index.html", INDEX_HTML),
        ("src/App.jsx", "export const App = () => <div>hi</div>;\n"),
        (
            "src/main.js",
            "import { App } from \"./App.jsx\";\nwindow.__APP = App;\n",
        ),
        ("vite.config.mjs", &plugin),
    ]);
    app.link_fixture("react");
    let server = app.serve().await;
    let host = server
        .built
        .plugin_host
        .as_ref()
        .expect("a plugin with a hook oj does not know keeps a host");
    assert_eq!(host.plugin_names().await, ["lovable-plugin"]);
    let module = server.text("/src/App.jsx").await;
    assert!(
        !module.contains("__x00__jsx-source"),
        "oj does not answer the runtime for a hosted plugin:\n{module}"
    );
}
