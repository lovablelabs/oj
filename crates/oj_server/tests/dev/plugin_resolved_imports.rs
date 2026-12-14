// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! An import a plugin's `resolveId` answers for is written as the url of
//! what it answered, as Vite's import analysis writes it (`normalizeUrl`:
//! `this.resolve` through the hooks in their order around vite:resolve, then
//! the resolved id's url), so two importers of one module name it by one url
//! and the page evaluates it once. oj wrote such an import as
//! `/@id/<spec>?importer=<file>` and resolved it at request time: one url
//! per importer, so a module-level singleton (a React context, a store) was
//! made once per importer, and a provider from one copy never reached a
//! consumer of the other.
//!
//! The order is Vite's: a hook before the core resolver (`enforce: "pre"`,
//! `order: "pre"`) sees the import first; oj's own resolver answers what it
//! can of the rest; the other hooks see only what it cannot. An answer
//! naming a file is the file's url (its query kept); a virtual id loads by
//! its own url; a remote url is written as is. The last test holds oj's urls
//! to `vite dev`'s on the same app.

use regex::Regex;

use crate::alias_order::ViteDev;
use crate::{App, INDEX_HTML};

/// The urls a served module imports (`from "..."`, `import "..."` and
/// `import("...")`), in order.
fn import_urls(js: &str) -> Vec<String> {
    let re = Regex::new(r#"(?:from|import\(?)\s*"([^"]+)""#).unwrap();
    re.captures_iter(js).map(|c| c[1].to_string()).collect()
}

/// The url `js` imports that has `name` in it.
fn url_of(js: &str, name: &str) -> String {
    import_urls(js)
        .into_iter()
        .find(|url| url.contains(name))
        .unwrap_or_else(|| panic!("no import naming {name}:\n{js}"))
}

/// A `pre` plugin that answers a relative import with the `.web.js` file
/// beside its target when there is one (react-native-web's layout), as in
/// the report.
const WEB_VARIANTS: &str = r#"import { dirname, resolve } from "node:path";
import { existsSync } from "node:fs";

export default [{
  name: "web-variants",
  enforce: "pre",
  resolveId: {
    filter: { id: /^\.\.?\// },
    handler(source, importer) {
      const file = resolve(dirname(importer), source) + ".web.js";
      return existsSync(file) ? file : null;
    },
  },
}];
"#;

const SHARED_APP: &[(&str, &str)] = &[
    (
        "package.json",
        r#"{"name":"plugin-resolved","version":"1.0.0"}"#,
    ),
    ("index.html", INDEX_HTML),
    (
        "src/main.js",
        "import { store as a } from \"./a.js\";\nimport { store as b } from \"./b.js\";\n\
         const lazy = await import(\"./store\");\n\
         window.__same = a === b && a === lazy.store;\n",
    ),
    ("src/a.js", "export * from \"./store\";\n"),
    (
        "src/b.js",
        "export * from \"./store\";\nexport { other } from \"./other\";\n",
    ),
    (
        "src/store.js",
        "export const store = { kind: \"native\" };\n",
    ),
    (
        "src/store.web.js",
        "export const store = { kind: \"web\" };\n",
    ),
    ("src/other.js", "export const other = 1;\n"),
];

fn shared_app(plugins: &str) -> App {
    let mut files = SHARED_APP.to_vec();
    files.push(("oj.plugins.mjs", plugins));
    App::new(&files)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relative_import_a_pre_plugin_answers_is_the_files_url_for_every_importer() {
    let app = shared_app(WEB_VARIANTS);
    let server = app.serve().await;
    let main = server.text("/src/main.js").await;
    let a = server.text("/src/a.js").await;
    let b = server.text("/src/b.js").await;
    for (name, code) in [("main.js", &main), ("a.js", &a), ("b.js", &b)] {
        assert_eq!(
            url_of(code, "store"),
            "/src/store.web.js",
            "{name} names the plugin's file by its own url:\n{code}"
        );
        assert!(
            !code.contains("/@id/") && !code.contains("importer="),
            "{name} has no per-importer url:\n{code}"
        );
    }
    // The plugin declines `./other` (no other.web.js): oj's resolver answers.
    assert_eq!(url_of(&b, "other"), "/src/other.js", "{b}");
    // The file is served by the normal pipeline, as any module is.
    let store = server.text("/src/store.web.js").await;
    assert!(store.contains("\"web\""), "{store}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_virtual_answer_for_a_relative_import_is_one_url_for_every_importer() {
    let plugins = r#"export default [{
  name: "store-virtual",
  enforce: "pre",
  resolveId: {
    filter: { id: /^\.\/store$/ },
    handler() { return "\0virtual:store"; },
  },
  load(id) {
    if (id === "\0virtual:store") return "export const store = { kind: \"virtual\" };\n";
  },
}];
"#;
    let app = shared_app(plugins);
    let server = app.serve().await;
    let a = server.text("/src/a.js").await;
    let b = server.text("/src/b.js").await;
    let url = import_urls(&a).remove(0);
    assert_eq!(
        import_urls(&b)[0],
        url,
        "one url for both importers:\n{a}\n{b}"
    );
    assert!(
        !url.contains("importer=") && !url.contains("/@id/"),
        "the url carries no importer: {url}"
    );
    let module = server.text(&url).await;
    assert!(
        module.contains("\"virtual\""),
        "the plugin loads it: {url}\n{module}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_after_the_core_resolver_sees_only_the_imports_oj_cannot_resolve() {
    // The same plugin without `enforce: "pre"`: in Vite's order it runs
    // after vite:resolve, which answers `./store` with store.js; it sees
    // `./ghost`, for which no ghost.js exists.
    let plugins = WEB_VARIANTS.replace("  enforce: \"pre\",\n", "");
    let mut files = SHARED_APP.to_vec();
    files.push(("oj.plugins.mjs", &plugins));
    files.push(("src/ghost.web.js", "export const ghost = \"web\";\n"));
    files.push(("src/c.js", "export { ghost } from \"./ghost\";\n"));
    let app = App::new(&files);
    let server = app.serve().await;
    let a = server.text("/src/a.js").await;
    assert_eq!(url_of(&a, "store"), "/src/store.js", "{a}");
    let c = server.text("/src/c.js").await;
    assert_eq!(url_of(&c, "ghost"), "/src/ghost.web.js", "{c}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_keeps_its_query_and_a_remote_url_is_written_as_is() {
    let plugins = r#"import { dirname, resolve } from "node:path";

export default [{
  name: "answers",
  enforce: "pre",
  resolveId: {
    filter: { id: /^\.\/(queried|remote)$/ },
    handler(source, importer) {
      if (source === "./remote") return "https://cdn.example/remote.js";
      return resolve(dirname(importer), "queried.web.js") + "?variant=web";
    },
  },
}];
"#;
    let app = App::new(&[
        ("package.json", r#"{"name":"plugin-answers","version":"1.0.0"}"#),
        ("index.html", INDEX_HTML),
        ("oj.plugins.mjs", plugins),
        (
            "src/main.js",
            "import { q } from \"./queried\";\nimport { r } from \"./remote\";\nwindow.__qr = [q, r];\n",
        ),
        ("src/queried.web.js", "export const q = 1;\n"),
    ]);
    let server = app.serve().await;
    let main = server.text("/src/main.js").await;
    assert_eq!(
        url_of(&main, "queried"),
        "/src/queried.web.js?variant=web",
        "{main}"
    );
    assert_eq!(
        url_of(&main, "remote"),
        "https://cdn.example/remote.js",
        "{main}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_import_a_plugin_after_the_core_resolver_claims_is_one_url_for_every_importer() {
    let app = App::new(&[
        ("package.json", r#"{"name":"bare-shared","version":"1.0.0"}"#),
        ("index.html", INDEX_HTML),
        (
            "oj.plugins.mjs",
            "export default [{ name: \"claim\",\n  resolveId(id) { if (id === \"virtual-shared\") return \"\\0virtual-shared\"; },\n  load(id) { if (id === \"\\0virtual-shared\") return \"export const shared = {};\"; },\n}];\n",
        ),
        (
            "src/main.js",
            "import { a } from \"./a.js\";\nimport { b } from \"./b.js\";\nwindow.__same = a === b;\n",
        ),
        ("src/a.js", "import { shared } from \"virtual-shared\";\nexport const a = shared;\n"),
        ("src/b.js", "import { shared } from \"virtual-shared\";\nexport const b = shared;\n"),
    ]);
    let server = app.serve().await;
    let a = server.text("/src/a.js").await;
    let b = server.text("/src/b.js").await;
    let url = import_urls(&a).remove(0);
    assert_eq!(
        import_urls(&b)[0],
        url,
        "one url for both importers:\n{a}\n{b}"
    );
    assert!(
        !url.contains("importer=") && !url.contains("/@id/"),
        "{url}"
    );
    let module = server.text(&url).await;
    assert!(module.contains("shared"), "{url}\n{module}");
}

/// `vite dev` on the same apps writes the same urls.
#[tokio::test(flavor = "multi_thread")]
async fn the_urls_are_the_ones_vite_dev_writes() {
    crate::require_fixture!("vite");
    let vite_config = |plugins: &str| {
        format!(
            "{}\nexport default {{ plugins: [...plugins], optimizeDeps: {{ noDiscovery: true, include: [] }} }};\n",
            plugins.replace("export default [", "const plugins = [")
        )
    };
    let normal = WEB_VARIANTS.replace("  enforce: \"pre\",\n", "");
    let mut files = SHARED_APP.to_vec();
    let pre_config = vite_config(WEB_VARIANTS);
    let normal_config = vite_config(&normal);
    files.push(("vite.config.mjs", &pre_config));
    files.push(("vite.normal.config.mjs", &normal_config));
    files.push(("src/ghost.web.js", "export const ghost = \"web\";\n"));
    files.push(("src/c.js", "export { ghost } from \"./ghost\";\n"));
    let app = App::new(&files);
    app.link_fixture("vite");
    for config in ["vite.config.mjs", "vite.normal.config.mjs"] {
        let mut dev = app.dev();
        dev.config = Some(app.root.join(config));
        let server = crate::serve(dev).await;
        let vite = ViteDev::start(&app.root, config);
        for path in ["/src/main.js", "/src/a.js", "/src/b.js", "/src/c.js"] {
            let ours = import_urls(&server.text(path).await);
            let (status, body) = vite.get(path);
            assert_eq!(status, 200, "vite dev {path}:\n{body}");
            let theirs = import_urls(&body);
            assert_eq!(
                ours, theirs,
                "{config}: {path} imports under oj and under vite"
            );
        }
    }
}

/// Vite's import analysis rethrows a resolveId hook's error and fails the
/// transform. oj's compile cannot ask again, so the import goes to the
/// request-time url, whose response carries the error; the file's other
/// imports of the kind are resolved there too, as before, and still load.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_that_throws_leaves_the_import_to_the_request_which_reports_it() {
    let plugins = r#"export default [{
  name: "thrower",
  enforce: "pre",
  resolveId: {
    filter: { id: [/^\.\/boom$/, /^boom-bare$/, /^\.\/fine\.js$/] },
    handler(source) {
      if (source.startsWith("./fine")) return null;
      throw new Error("kaboom in " + source);
    },
  },
}];
"#;
    let app = App::new(&[
        ("package.json", r#"{"name":"thrower","version":"1.0.0"}"#),
        ("index.html", INDEX_HTML),
        ("oj.plugins.mjs", plugins),
        (
            "src/main.js",
            "import { fine } from \"./fine.js\";\nimport \"./boom\";\nimport \"boom-bare\";\nwindow.__fine = fine;\n",
        ),
        ("src/fine.js", "export const fine = \"FINE\";\n"),
    ]);
    let server = app.serve().await;
    let main = server.text("/src/main.js").await;
    let hex = |s: &str| s.bytes().map(|b| format!("{b:02x}")).collect::<String>();
    let request_time_url = |name: &str| {
        let prefix = format!("/@id/{}?importer=", hex(name));
        import_urls(&main)
            .into_iter()
            .find(|url| url.starts_with(&prefix))
            .unwrap_or_else(|| panic!("no request-time url for {name}:\n{main}"))
    };
    // The request resolves the declined import as before: a redirect to the
    // file's own url.
    let res = server.get(&request_time_url("./fine.js")).await;
    assert_eq!(res.status, 307, "{main}\n{}", res.body);
    let location = res.headers["location"].to_str().unwrap().to_string();
    let fine = server.text(&location).await;
    assert!(fine.contains("FINE"), "{location}\n{fine}");
    for name in ["./boom", "boom-bare"] {
        let url = request_time_url(name);
        let res = server.get(&url).await;
        assert_eq!(res.status, 500, "{name}: {url}\n{}", res.body);
        assert!(
            res.body.contains("kaboom in"),
            "{name}: the response carries the hook's error:\n{}",
            res.body
        );
    }
}

/// An answer naming a style or an asset is marked as oj marks its own
/// resolution of the same file (`?import`, `?url`), as Vite's import
/// analysis marks every import that is neither JS nor CSS `?import`
/// whoever resolved it: the url the page imports is never the bare url an
/// `<img src>` or `<link>` fetches.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_naming_a_style_or_an_asset_is_marked_as_an_own_import_is() {
    let plugins = r#"import { dirname, resolve } from "node:path";

export default [{
  name: "brand",
  enforce: "pre",
  resolveId: {
    filter: { id: /^\.\/brand\.(css|svg)$/ },
    handler(source, importer) {
      const real = source.endsWith(".css") ? "theme.css" : "logo.svg";
      return resolve(dirname(importer), real);
    },
  },
}];
"#;
    let app = App::new(&[
        ("package.json", r#"{"name":"brand","version":"1.0.0"}"#),
        ("index.html", INDEX_HTML),
        ("oj.plugins.mjs", plugins),
        (
            "src/main.js",
            "import \"./theme.css\";\nimport \"./brand.css\";\n\
             import logo from \"./logo.svg\";\nimport brand from \"./brand.svg\";\n\
             window.__logos = [logo, brand];\n",
        ),
        ("src/theme.css", "body { color: red }\n"),
        (
            "src/logo.svg",
            "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>\n",
        ),
    ]);
    let server = app.serve().await;
    let main = server.text("/src/main.js").await;
    let urls = import_urls(&main);
    assert_eq!(urls.len(), 4, "{main}");
    assert_eq!(urls[0], urls[1], "one url for the sheet:\n{main}");
    assert_eq!(urls[2], urls[3], "one url for the svg:\n{main}");
    assert!(
        urls[1].contains('?'),
        "the sheet's import is marked: {main}"
    );
    assert!(urls[3].contains('?'), "the svg's import is marked: {main}");
}

/// vite:resolve answers an import that is already a filesystem path (the
/// form a transform injects), `/@fs/` or bare, so a hook after it never
/// sees one; oj's resolver is that resolver here.
#[tokio::test(flavor = "multi_thread")]
async fn an_absolute_filesystem_path_is_the_core_resolvers_not_a_later_hooks() {
    let plugins = r#"export default [{
  name: "never",
  resolveId: {
    filter: { id: /x\.js$/ },
    handler() { return "\0virtual:never"; },
  },
  load(id) {
    if (id === "\0virtual:never") return "export const x = 'WRONG';\n";
  },
}];
"#;
    let app = App::new(&[
        ("package.json", r#"{"name":"abs","version":"1.0.0"}"#),
        ("index.html", INDEX_HTML),
        ("oj.plugins.mjs", plugins),
        ("src/x.js", "export const x = \"RIGHT\";\n"),
    ]);
    let x = app.root.join("src/x.js");
    app.write(&[(
        "src/main.js",
        &format!(
            "import {{ x as a }} from \"{0}\";\nimport {{ x as b }} from \"/@fs{0}\";\nwindow.__x = [a, b];\n",
            x.display()
        ),
    )]);
    let server = app.serve().await;
    let main = server.text("/src/main.js").await;
    let urls = import_urls(&main);
    assert_eq!(urls.len(), 2, "{main}");
    for url in &urls {
        assert!(
            !url.contains("/@presolve/") && !url.contains("/@id/"),
            "{main}"
        );
        let module = server.text(url).await;
        assert!(module.contains("RIGHT"), "{url}\n{module}");
    }
}
