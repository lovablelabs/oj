// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Source tags (`oj_compiler::source_tags`): in a development serve, every
//! JSX element of an app module carries `data-tsd-source="file:line:col"`,
//! the attribute TanStack Devtools' Vite plugin writes, so an editor maps a
//! rendered element back to its source. Asked for by `--source-tags`, or by
//! that plugin in the config, which oj then does itself with no plugin host.
//! The browser test is the guarantee an editor relies on: every element the
//! page renders resolves to the `<` of its element in the source file.

use std::time::Duration;

use crate::{App, INDEX_HTML};

/// `<div` at column 26, `<span` at column 45.
const APP_JSX: &str = "export const App = () => <div className=\"a\"><span>hi</span></div>;\n";

fn files(config: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "package.json",
            r#"{"name":"tags","private":true}"#.to_string(),
        ),
        ("index.html", INDEX_HTML.to_string()),
        (
            "src/main.js",
            "import { App } from \"./App.jsx\";\nwindow.__APP = App;\n".to_string(),
        ),
        ("src/App.jsx", APP_JSX.to_string()),
        ("vite.config.mjs", config.to_string()),
    ]
}

fn app(config: &str) -> App {
    let files = files(config);
    let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (*a, b.as_str())).collect();
    let app = App::new(&refs);
    // The JSX runtime the compiled modules import.
    app.link_fixture("react");
    app
}

/// A plugin of the shape oj takes over: TanStack Devtools' source tags, with
/// a stand-in transform that tags with the word "stub" (so an element oj
/// tagged is told from one the plugin would have) and leaves a file that
/// uses react-three-fiber alone, as an editor's config asks the plugin to.
const SOURCE_TAGS_PLUGIN: &str = r#"import { readFileSync } from "node:fs";
export default {
  plugins: [{
    name: "@tanstack/devtools:inject-source",
    enforce: "pre",
    apply(config) {
      return config.mode === "development";
    },
    transform: {
      order: "pre",
      filter: { id: { exclude: [/node_modules/] } },
      handler(code, id) {
        // As an editor's matcher: it reads the file at the id, not the code.
        let text = "";
        try {
          text = readFileSync(id.split("?")[0], "utf8");
        } catch {}
        if (text.includes("@react-three/") || /<(?:mesh|group)\b/.test(text)) return null;
        const tagged = code.replace(/<([a-z][\w.]*)/g, '<$1 data-tsd-source="stub"');
        return tagged === code ? null : { code: tagged, map: null };
      },
    },
  }],
};
"#;

#[tokio::test(flavor = "multi_thread")]
async fn the_flag_tags_every_element_of_an_app_module_in_development() {
    crate::require_fixture!("react");
    let app = app("export default {};\n");
    let mut dev = app.dev();
    dev.source_tags = true;
    let server = crate::serve(dev).await;
    let module = server.text("/src/App.jsx").await;
    assert!(
        module.contains("\"data-tsd-source\": \"/src/App.jsx:1:26\"")
            && module.contains("\"data-tsd-source\": \"/src/App.jsx:1:45\""),
        "both elements tagged with their source:\n{module}"
    );

    // Without the flag (and no plugin), nothing is tagged.
    let server = app.serve().await;
    let module = server.text("/src/App.jsx").await;
    assert!(!module.contains("data-tsd-source"), "{module}");
}

/// The flag tags in any mode (an editor's choice); the plugin in the config
/// only in development, as its `apply` says.
#[tokio::test(flavor = "multi_thread")]
async fn a_production_mode_serve_tags_for_the_flag_and_not_for_the_plugin() {
    crate::require_fixture!("react");
    let flagged = app("export default {};\n");
    let mut dev = flagged.dev();
    dev.source_tags = true;
    dev.mode = Some("production".to_string());
    let server = crate::serve(dev).await;
    let module = server.text("/src/App.jsx").await;
    assert!(
        module.contains("\"data-tsd-source\": \"/src/App.jsx:1:26\""),
        "the flag tags in production mode too:\n{module}"
    );

    let plugged = app(SOURCE_TAGS_PLUGIN);
    let mut dev = plugged.dev();
    dev.mode = Some("production".to_string());
    let server = crate::serve(dev).await;
    let module = server.text("/src/App.jsx").await;
    assert!(
        !module.contains("data-tsd-source"),
        "the plugin does not apply in production mode:\n{module}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_plugin_in_the_config_is_done_by_oj_with_no_host_and_its_ignores_kept() {
    crate::require_fixture!("react");
    let app = app(SOURCE_TAGS_PLUGIN);
    // A react-three-fiber file by its elements (its package is not installed).
    app.write(&[("src/Scene.jsx", "export const Scene = () => <mesh />;\n")]);
    let server = app.serve().await;
    assert!(
        server.built.plugin_host.is_none(),
        "the plugin's work is oj's: no host"
    );
    let module = server.text("/src/App.jsx").await;
    assert!(
        module.contains("\"data-tsd-source\": \"/src/App.jsx:1:26\""),
        "oj tags, with its own location, not the plugin's stub:\n{module}"
    );
    assert!(!module.contains("\"stub\""), "{module}");
    let scene = server.text("/src/Scene.jsx").await;
    assert!(
        !scene.contains("data-tsd-source"),
        "a react-three file is left alone, as the plugin leaves it:\n{scene}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_that_moves_an_element_moves_its_tag() {
    crate::require_fixture!("react");
    let app = app("export default {};\n");
    let mut dev = app.dev();
    dev.source_tags = true;
    let server = crate::serve(dev).await;
    let module = server.text("/src/App.jsx").await;
    assert!(module.contains("/src/App.jsx:1:26"), "{module}");
    app.write(&[("src/App.jsx", &format!("// moved down\n{APP_JSX}"))]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let module = server.text("/src/App.jsx").await;
        if module.contains("\"data-tsd-source\": \"/src/App.jsx:2:26\"") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the tag follows the edit:\n{module}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The guarantee an editor relies on: every element the page renders carries
/// a tag, and each tag names the `<` of an element in the source, the
/// caller's element for a component that spreads its props.
#[tokio::test(flavor = "multi_thread")]
async fn every_rendered_element_resolves_to_its_source() {
    if crate::browser::skip() {
        return;
    }
    crate::require_fixture!("react", "react-dom", "scheduler");
    let app_jsx = "export function Card({ title, ...props }) {\n  return <section {...props}><h2>{title}</h2></section>;\n}\nexport function App() {\n  return <main><Card title=\"t\" /><ul>{[1, 2].map((n) => <li key={n}>{n}</li>)}</ul></main>;\n}\n";
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"tags-page","private":true,"dependencies":{"react":"*","react-dom":"*"}}"#,
        ),
        (
            "index.html",
            r#"<!doctype html><html><head><title>t</title></head><body><div id="root"></div><script type="module" src="/src/main.jsx"></script></body></html>"#,
        ),
        (
            "src/main.jsx",
            "import { createRoot } from \"react-dom/client\";\nimport { App } from \"./App.jsx\";\ncreateRoot(document.getElementById(\"root\")).render(<App />);\n",
        ),
        ("src/App.jsx", app_jsx),
        ("vite.config.mjs", "export default {};\n"),
    ]);
    for pkg in ["react", "react-dom", "scheduler"] {
        app.link_fixture(pkg);
    }
    let mut dev = app.dev();
    dev.source_tags = true;
    let server = crate::serve(dev).await;
    let listening = server.listen().await;
    let page =
        crate::browser::Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for(
        "document.querySelectorAll('#root li').length === 2",
        Duration::from_secs(30),
    )
    .await;
    let tags: Vec<(String, Option<String>)> = page
        .eval(
            "Array.from(document.querySelectorAll('#root *')).map((e) => [e.tagName.toLowerCase(), e.getAttribute('data-tsd-source')])",
        )
        .await;
    page.close().await;

    // Each tag names the `<` of the element in the file: the element itself,
    // or the caller's element for `section`, whose own JSX spreads the props.
    fn expected_element(tag: &str) -> &str {
        match tag {
            "section" => "Card",
            other => other,
        }
    }
    assert_eq!(tags.len(), 6, "{tags:?}");
    let source = std::fs::read_to_string(app.root.join("src/App.jsx")).unwrap();
    let lines: Vec<&str> = source.lines().collect();
    for (tag, value) in &tags {
        let value = value
            .as_deref()
            .unwrap_or_else(|| panic!("<{tag}> has no tag: {tags:?}"));
        let (file, line, column) = split_tag(value);
        assert_eq!(file, "/src/App.jsx", "{tags:?}");
        let text = lines[line - 1];
        let units: Vec<u16> = text.encode_utf16().skip(column - 1).take(12).collect();
        let at = String::from_utf16_lossy(&units);
        let element = format!("<{}", expected_element(tag));
        assert!(
            at.starts_with(&element),
            "<{tag}> tagged {value} points at {at:?}, not {element}"
        );
    }
}

fn split_tag(value: &str) -> (&str, usize, usize) {
    let (rest, column) = value.rsplit_once(':').unwrap();
    let (file, line) = rest.rsplit_once(':').unwrap();
    (file, line.parse().unwrap(), column.parse().unwrap())
}

/// A hosted plugin that claims a module has the host strip its JSX before
/// oj's compile (Vite's `vite:oxc` slot); the tags go in ahead of it, as
/// the plugin they stand for runs ahead of every other, and name the
/// original positions.
#[tokio::test(flavor = "multi_thread")]
async fn a_module_a_hosted_plugin_transforms_is_tagged_first() {
    crate::require_fixture!("react");
    let app = app(
        "export default { plugins: [{ name: \"claims-jsx\", transform: { filter: { id: /\\.jsx$/ }, handler(code) { return { code: code.replace(\"hi\", \"hey\"), map: null }; } } }] };\n",
    );
    let mut dev = app.dev();
    dev.source_tags = true;
    let server = crate::serve(dev).await;
    assert!(server.built.plugin_host.is_some(), "the plugin is hosted");
    let module = server.text("/src/App.jsx").await;
    assert!(
        module.contains("\"data-tsd-source\": \"/src/App.jsx:1:26\"")
            && module.contains("\"data-tsd-source\": \"/src/App.jsx:1:45\""),
        "tagged at the original positions, through the host's transform:\n{module}"
    );
    assert!(
        module.contains("\"hey\""),
        "the plugin's own change is there too:\n{module}"
    );
}

/// StyleX reprints a module before the compile (`enforce: 'pre'`); the tags
/// go in ahead of it and name the source's positions, not the reprint's.
#[tokio::test(flavor = "multi_thread")]
async fn a_stylex_module_is_tagged_at_its_source_positions() {
    crate::require_fixture!("react", "vite");
    // `<div` at column 26, `<span` at column 61 of line 3.
    let app_jsx = "import * as stylex from \"@stylexjs/stylex\";\nconst styles = stylex.create({ box: { color: \"red\" } });\nexport const App = () => <div {...stylex.props(styles.box)}><span>hi</span></div>;\n";
    let app = App::new(&[
        ("package.json", r#"{"name":"tags-stylex","version":"1.0.0","type":"module"}"#),
        ("index.html", INDEX_HTML),
        ("src/main.js", "import { App } from \"./App.jsx\";\nwindow.__APP = App;\n"),
        ("src/App.jsx", app_jsx),
        (
            "vite.config.js",
            "import stylex from \"@stylexjs/unplugin\";\nexport default { plugins: [stylex.vite({})] };\n",
        ),
    ]);
    app.link_fixture("vite");
    app.link_fixture("react");
    app.write(crate::stylex::STYLEX_PACKAGES);
    let mut dev = app.dev();
    dev.source_tags = true;
    let server = crate::serve(dev).await;
    let module = server.text("/src/App.jsx").await;
    assert!(
        !module.contains("stylex.create("),
        "StyleX compiled the module:\n{module}"
    );
    assert!(
        module.contains("\"data-tsd-source\": \"/src/App.jsx:3:26\"")
            && module.contains("\"data-tsd-source\": \"/src/App.jsx:3:61\""),
        "tagged at the source's positions, ahead of StyleX's reprint:\n{module}"
    );
}

/// A module a plugin `load`s under a path of the app is tagged on the
/// server as on the client: over a file on disk, and with no file behind it
/// (a generated module only the plugin provides).
#[tokio::test(flavor = "multi_thread")]
async fn a_module_a_plugin_loads_under_a_path_is_tagged_on_the_server_too() {
    crate::require_fixture!("react");
    let app = app(
        "export default { plugins: [{ name: \"loads-jsx\", load(id) { const m = /\\/src\\/(Loaded|Generated)\\.jsx$/.exec(id); return m ? { code: `export const ${m[1]} = () => <p>plugin</p>;\\n`, map: null } : null; } }] };\n",
    );
    app.write(&[(
        "src/Loaded.jsx",
        "export const Loaded = () => <p>disk</p>;\n",
    )]);
    let mut dev = app.dev();
    dev.source_tags = true;
    let server = crate::serve(dev).await;
    // `<p` at column 29 and 32 of the plugin's code.
    let client = server.text("/src/Loaded.jsx").await;
    assert!(
        client.contains("\"plugin\"")
            && client.contains("\"data-tsd-source\": \"/src/Loaded.jsx:1:29\""),
        "the client module is the plugin's, tagged:\n{client}"
    );
    let ssr = server
        .text(&format!(
            "/@ssr-module?id={}",
            app.root.join("src/Generated.jsx").display()
        ))
        .await;
    assert!(
        ssr.contains("\"plugin\"")
            && ssr.contains("\"data-tsd-source\": \"/src/Generated.jsx:1:32\""),
        "the server module is the plugin's, tagged:\n{ssr}"
    );
}

/// A TypeScript module: the types around an element do not move its tag.
#[tokio::test(flavor = "multi_thread")]
async fn a_tsx_module_is_tagged_at_its_elements() {
    crate::require_fixture!("react");
    let app = app("export default {};\n");
    let app_tsx = "type Props = { title: string };\nexport const App = ({ title }: Props): JSX.Element => <div title={title as string}><b>{title!}</b></div>;\n";
    app.write(&[
        ("src/App.tsx", app_tsx),
        (
            "src/main.js",
            "import { App } from \"./App.tsx\";\nwindow.__APP = App;\n",
        ),
    ]);
    let mut dev = app.dev();
    dev.source_tags = true;
    let server = crate::serve(dev).await;
    let module = server.text("/src/App.tsx").await;
    let col = |needle: &str| app_tsx.lines().nth(1).unwrap().find(needle).unwrap() + 1;
    for needle in ["<div", "<b>"] {
        let tag = format!("\"data-tsd-source\": \"/src/App.tsx:2:{}\"", col(needle));
        assert!(module.contains(&tag), "{needle} tagged {tag}:\n{module}");
    }
}

/// Standard base64, as an inline source map is encoded.
fn base64_decode(text: &str) -> Vec<u8> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut out, mut bits, mut have) = (Vec::new(), 0u32, 0);
    for byte in text.bytes().take_while(|b| *b != b'=') {
        let value = ALPHABET.iter().position(|a| *a == byte).expect("base64");
        bits = (bits << 6) | value as u32;
        have += 6;
        if have >= 8 {
            have -= 8;
            out.push((bits >> have) as u8);
        }
    }
    out
}

/// A served module's inline source map.
fn source_map_of(module: &str) -> oxc_sourcemap::SourceMap<'static> {
    let encoded = module
        .rsplit_once("sourceMappingURL=data:application/json;base64,")
        .unwrap_or_else(|| panic!("an inline source map in:\n{module}"))
        .1
        .trim();
    let json = String::from_utf8(base64_decode(encoded)).unwrap();
    oxc_sourcemap::SourceMap::from_json_string(&json)
        .unwrap()
        .into_owned()
}

/// The served module's source map, through the tags put in the text, the
/// host's transform and the compile, points every position at its own
/// column of the original: a lookup takes the nearest token before a
/// position as is, so the tags' map carries a token per word.
#[tokio::test(flavor = "multi_thread")]
async fn the_map_of_a_module_tagged_in_its_text_keeps_the_sources_columns() {
    crate::require_fixture!("react");
    // A plugin whose filter claims the module (the host strips its JSX) and
    // whose transform leaves it.
    let app = app(
        "export default { plugins: [{ name: \"claims-jsx\", transform: { filter: { id: /\\.jsx$/ }, handler() { return null; } } }] };\n",
    );
    let mut dev = app.dev();
    dev.source_tags = true;
    let server = crate::serve(dev).await;
    assert!(server.built.plugin_host.is_some(), "the plugin is hosted");
    let module = server.text("/src/App.jsx").await;
    assert!(
        module.contains("\"data-tsd-source\": \"/src/App.jsx:1:45\""),
        "tagged:\n{module}"
    );
    let map = source_map_of(&module);
    let table = map.generate_lookup_table();
    let original = |line: usize, column: usize| {
        let token = map
            .lookup_token(&table, line as u32, column as u32)
            .unwrap_or_else(|| panic!("a token at {line}:{column} in:\n{module}"));
        (token.get_src_line(), token.get_src_col())
    };
    // The `span` element's call and its text, both after a tag on the line.
    let (line, text) = module
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("\"span\""))
        .unwrap_or_else(|| panic!("the span's call in:\n{module}"));
    assert_eq!(
        original(line, text.find("_jsxDEV").unwrap()),
        (0, APP_JSX.find("<span").unwrap() as u32),
        "the span's call maps to its element:\n{module}"
    );
    let (line, text) = module
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("\"hi\""))
        .unwrap_or_else(|| panic!("the text in:\n{module}"));
    assert_eq!(
        original(line, text.find("\"hi\"").unwrap()),
        (0, APP_JSX.find("hi").unwrap() as u32),
        "the text maps to its own column:\n{module}"
    );
}

/// The CJS interop rewrite puts its bindings at the start of the file and
/// rewrites a dynamic import in place, on the line: the tags name the
/// source's columns all the same, on the client as on the server.
#[tokio::test(flavor = "multi_thread")]
async fn a_module_the_cjs_interop_rewrites_is_tagged_at_its_source_columns() {
    crate::require_fixture!("react");
    let app = app("export default {};\n");
    let app_jsx =
        "import kit from \"plain-cjs\"; export const App = () => <div>{kit.a}<i /></div>;\n";
    app.write(&[
        ("src/App.jsx", app_jsx),
        (
            "node_modules/plain-cjs/package.json",
            r#"{"name":"plain-cjs","version":"1.0.0","main":"index.js"}"#,
        ),
        ("node_modules/plain-cjs/index.js", "exports.a = \"a\";\n"),
    ]);
    let mut dev = app.dev();
    dev.source_tags = true;
    let server = crate::serve(dev).await;
    let col = |needle: &str| app_jsx.find(needle).unwrap() + 1;
    let client = server.text("/src/App.jsx").await;
    let ssr = server
        .text(&format!(
            "/@ssr-module?id={}",
            app.root.join("src/App.jsx").display()
        ))
        .await;
    assert!(
        client.contains("__ojcjs"),
        "the module took the interop rewrite:\n{client}"
    );
    for needle in ["<div", "<i"] {
        let tag = format!("\"data-tsd-source\": \"/src/App.jsx:1:{}\"", col(needle));
        assert!(
            client.contains(&tag),
            "{needle} on the client, {tag}:\n{client}"
        );
        assert!(ssr.contains(&tag), "{needle} on the server, {tag}:\n{ssr}");
    }
}
