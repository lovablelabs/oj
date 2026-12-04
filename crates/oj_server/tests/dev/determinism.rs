// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! What the store may share is what compiles to the same bytes in every
//! checkout: a matrix of module kinds (TypeScript under tsconfig semantics,
//! JSX with a pre-bundled runtime, a CSS module, JSON, assets by import and
//! by `import.meta.url`, `?raw`/`?url`, inlined env, a hot module, a dynamic
//! import, a glob, a worker) served in a second checkout from the first's
//! entries, byte for byte, debug info included; the same bytes a server
//! without the store compiles; and the one kind that legitimately differs
//! per checkout (an import from outside the root and the workspace, served
//! under `/@fs/<abs>`), which never leaves the checkout's own cache.

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;

use crate::App;

/// A file of every kind the dev pipeline compiles, each naming `marker` in
/// its output (in its source, or in its file name where the output carries
/// only that), so the store entries under test are this app's alone.
fn matrix_files(marker: &str) -> Vec<(String, String)> {
    let m = marker;
    let mut files = vec![
        (
            "package.json".into(),
            r#"{"name":"matrix","version":"1.0.0"}"#.into(),
        ),
        (
            "package-lock.json".into(),
            r#"{"lockfileVersion":3}"#.into(),
        ),
        (
            "tsconfig.json".into(),
            r#"{"compilerOptions":{"useDefineForClassFields":true,"verbatimModuleSyntax":true,"jsx":"react-jsx"}}"#.into(),
        ),
        (".env".into(), format!("VITE_MARKER={m}:env\n")),
        (
            "index.html".into(),
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>".into(),
        ),
        (
            "src/main.ts".into(),
            format!(
                "import {{ Plain }} from \"./plain\";\nimport {{ Comp }} from \"./Comp\";\nimport {{ cls }} from \"./styled\";\nimport data from \"./data.json\";\nimport {{ urls }} from \"./assets\";\nimport {{ env }} from \"./env\";\nimport {{ hot }} from \"./hot\";\nimport {{ pages, load }} from \"./dyn\";\nimport {{ worker }} from \"./worker\";\nexport const main = [Plain, Comp, cls, data, urls, env, hot, pages, load, worker, \"{m}:main\"];\n"
            ),
        ),
        (
            "src/plain.ts".into(),
            format!(
                "import type {{ Kind }} from \"./kinds\";\nexport enum Color {{ Red = \"red\", Blue = \"blue\" }}\nexport class Plain {{\n  kind: Kind = \"plain\";\n  declare only: string;\n  static tag = \"{m}:plain\";\n  #secret = 1;\n  get secret() {{ return this.#secret; }}\n}}\nexport const plain = new Plain() satisfies Plain;\n"
            ),
        ),
        (
            "src/kinds.ts".into(),
            format!("export type Kind = \"plain\" | \"{m}:kinds\";\nexport const kinds = \"{m}:kinds\";\n"),
        ),
        (
            "src/Comp.tsx".into(),
            format!(
                "export function Comp(props: {{ n: number }}) {{\n  return <div className=\"c\" data-tag=\"{m}:tsx\">{{props.n}}<span>x</span></div>;\n}}\n"
            ),
        ),
        (
            "src/styled.ts".into(),
            format!("import s from \"./styles.module.css\";\nexport const cls = s.button + \"{m}:styled\";\n"),
        ),
        (
            "src/styles.module.css".into(),
            format!(".button {{ color: red; content: \"{m}:css\"; }}\n.button:hover {{ color: blue; }}\n"),
        ),
        ("src/data.json".into(), format!("{{\"marker\":\"{m}:json\",\"n\":[1,2,3]}}\n")),
        (
            "src/assets.ts".into(),
            format!(
                "import logo from \"./logo-{m}.svg\";\nimport note from \"./note-{m}.txt?raw\";\nimport noteUrl from \"./note-{m}.txt?url\";\nexport const urls = [logo, note, noteUrl, new URL(\"./logo-{m}.svg\", import.meta.url).href];\n"
            ),
        ),
        (
            format!("src/logo-{m}.svg"),
            format!("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\" data-tag=\"{m}:svg\"/>\n"),
        ),
        (format!("src/note-{m}.txt"), format!("note {m}:raw\n")),
        (
            "src/env.ts".into(),
            "export const env = [import.meta.env.VITE_MARKER, import.meta.env.MODE, import.meta.env.DEV];\n".into(),
        ),
        (
            "src/hot.ts".into(),
            format!("export const hot = \"{m}:hot\";\nif (import.meta.hot) {{\n  import.meta.hot.accept();\n}}\n"),
        ),
        (
            "src/dyn.ts".into(),
            format!(
                "export const pages = import.meta.glob(\"./pages-{m}/*.ts\");\nexport const load = () => import(\"./plain\");\n"
            ),
        ),
        (format!("src/pages-{m}/a.ts"), format!("export const a = \"{m}:page-a\";\n")),
        (format!("src/pages-{m}/b.ts"), format!("export const b = \"{m}:page-b\";\n")),
        (
            "src/worker.ts".into(),
            format!(
                "export const worker = () => new Worker(new URL(\"./w-{m}.ts\", import.meta.url), {{ type: \"module\" }});\n"
            ),
        ),
        (format!("src/w-{m}.ts"), format!("self.postMessage(\"{m}:worker\");\n")),
    ];
    // The automatic JSX runtime, pre-bundled like any dependency: a stub is
    // enough, and identical in every checkout, as an install would be.
    files.extend([
        (
            "node_modules/react/package.json".into(),
            r#"{"name":"react","version":"19.0.0","type":"module","exports":{".":"./index.js","./jsx-runtime":"./jsx-runtime.js","./jsx-dev-runtime":"./jsx-dev-runtime.js"}}"#.into(),
        ),
        ("node_modules/react/index.js".into(), "export default {};\n".into()),
        (
            "node_modules/react/jsx-runtime.js".into(),
            "export const Fragment = Symbol(\"f\");\nexport const jsx = (t, p) => ({ t, p });\nexport const jsxs = jsx;\n".into(),
        ),
        (
            "node_modules/react/jsx-dev-runtime.js".into(),
            "export const Fragment = Symbol(\"f\");\nexport const jsxDEV = (t, p) => ({ t, p });\n".into(),
        ),
    ]);
    files
}

fn matrix_app(marker: &str) -> App {
    let files = matrix_files(marker);
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    App::new(&refs)
}

/// The served urls of the matrix, the dependency's runtime left to the
/// modules that import it (its url is content-derived, see
/// `dep_urls_are_identical` below).
fn matrix_urls(marker: &str) -> Vec<String> {
    let m = marker;
    [
        "/src/main.ts".to_string(),
        "/src/plain.ts".into(),
        "/src/kinds.ts".into(),
        "/src/Comp.tsx".into(),
        "/src/styled.ts".into(),
        "/src/styles.module.css".into(),
        "/src/data.json".into(),
        "/src/assets.ts".into(),
        format!("/src/note-{m}.txt?raw"),
        format!("/src/note-{m}.txt?url"),
        format!("/src/logo-{m}.svg?import"),
        "/src/env.ts".into(),
        "/src/hot.ts".into(),
        "/src/dyn.ts".into(),
        format!("/src/pages-{m}/a.ts"),
        "/src/worker.ts".into(),
        format!("/src/w-{m}.ts?worker_file&type=module"),
    ]
    .to_vec()
}

fn dev(app: &App, store: bool) -> oj_server::DevServer {
    oj_server::DevServer { store, ..app.dev() }
}

/// Waits for the optimizer to commit its bundle (dep urls are provisional
/// until then), so every fetch after it sees the final urls.
async fn committed(app: &App) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let deps = oj_cache::cache_root(&app.root).join("deps");
    loop {
        let manifest = std::fs::read_dir(&deps)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".json"));
        if manifest {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the optimizer never committed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Every matrix url's body, fetched once the optimizer committed, and again
/// until two fetches agree (a commit mid-way re-versions the dep urls).
async fn snapshot(server: &crate::Server, app: &App, marker: &str) -> Vec<(String, String)> {
    let urls = matrix_urls(marker);
    // The entry first: it discovers the runtime the tsx module imports.
    server.text("/src/main.ts").await;
    server.text("/src/Comp.tsx").await;
    committed(app).await;
    let fetch = || async {
        let mut out = Vec::new();
        for url in &urls {
            out.push((url.clone(), server.text(url).await));
        }
        out
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut last = fetch().await;
    loop {
        let again = fetch().await;
        if again == last {
            return again;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the bytes never settled"
        );
        last = again;
    }
}

/// The inline sourcemap a served module ends with, when it has one.
fn inline_map(body: &str) -> Option<serde_json::Value> {
    let (_, b64) = body.rsplit_once("//# sourceMappingURL=data:application/json;base64,")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Fails when `body` (or its decoded sourcemap) names any of `roots`.
fn assert_path_free(url: &str, body: &str, roots: &[&Path]) {
    for root in roots {
        let root = root.to_string_lossy();
        assert!(
            !body.contains(&*root),
            "{url} names the checkout {root}:\n{body}"
        );
    }
    // Every source of the map is named by its served path.
    if let Some(map) = inline_map(body) {
        let sources = map["sources"].as_array().cloned().unwrap_or_default();
        assert!(!sources.is_empty(), "{url}: a map with no sources");
        for source in sources {
            let source = source.as_str().unwrap_or("");
            assert!(
                source.starts_with("/src/"),
                "{url}: sourcemap source {source:?} is not a served path"
            );
        }
    }
}

/// The shared store's entries whose text contains `needle`.
fn shared_entries(needle: &str) -> Vec<PathBuf> {
    fn walk(dir: &Path, needle: &str, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = e.path();
            if path.is_dir() {
                walk(&path, needle, out);
            } else if path.extension().is_some_and(|x| x == "json")
                && std::fs::read_to_string(&path).is_ok_and(|s| s.contains(needle))
            {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(&crate::store_modules_dir(), needle, &mut out);
    out
}

/// The count of shared entries naming `needle` once it stops growing (cache
/// writes are asynchronous).
async fn settled_entries(needle: &str) -> usize {
    let mut last = shared_entries(needle).len();
    let mut stable_since = std::time::Instant::now();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = shared_entries(needle).len();
        if now != last {
            last = now;
            stable_since = std::time::Instant::now();
        } else if stable_since.elapsed() > Duration::from_millis(600) {
            return last;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "entries never settled"
        );
    }
}

// Every module kind of the matrix, compiled in checkout A, serves in checkout
// B with the same bytes (sourcemap included), from the store: B writes no
// entry of its own, and every entry A wrote is admissible to the shared
// store. Each kind's output names the checkout by its served path only.
#[tokio::test(flavor = "multi_thread")]
async fn every_module_kind_serves_the_same_bytes_in_a_second_checkout() {
    let marker = "matrix-twin";
    let (a, b) = (matrix_app(marker), matrix_app(marker));
    let from_a = {
        let server = crate::serve(dev(&a, true)).await;
        snapshot(&server, &a, marker).await
    };
    let written_by_a = settled_entries(marker).await;
    assert!(
        written_by_a >= 12,
        "{written_by_a} entries from {} urls",
        from_a.len()
    );
    for entry in shared_entries(marker) {
        let module: oj_cache::CachedModule =
            serde_json::from_slice(&std::fs::read(&entry).unwrap()).unwrap();
        assert!(
            module.is_relocatable(),
            "{}: not admissible, yet shared",
            entry.display()
        );
    }
    let from_b = {
        let server = crate::serve(dev(&b, true)).await;
        snapshot(&server, &b, marker).await
    };
    let roots = [a.root.as_path(), b.root.as_path()];
    for ((url, body_a), (_, body_b)) in from_a.iter().zip(&from_b) {
        assert_path_free(url, body_a, &roots);
        assert_eq!(body_a, body_b, "{url} differs between the checkouts");
        assert!(
            body_a.contains(marker),
            "{url} does not name the marker:\n{body_a}"
        );
    }
    // The kinds whose output embeds something beyond their own source: the
    // dependency url, the class map, the env, the glob listing, the worker
    // url, the asset urls.
    let body = |url: &str| {
        from_a
            .iter()
            .find(|(u, _)| u == url)
            .map(|(_, b)| b.as_str())
            .unwrap_or_else(|| panic!("{url} not in the snapshot"))
    };
    assert!(
        body("/src/Comp.tsx").contains("/@oj-deps/react_jsx-dev-runtime.mjs?v="),
        "{}",
        body("/src/Comp.tsx")
    );
    assert!(
        body("/src/styles.module.css").contains("_button_"),
        "{}",
        body("/src/styles.module.css")
    );
    assert!(
        body("/src/env.ts").contains(&format!("\"{marker}:env\"")),
        "{}",
        body("/src/env.ts")
    );
    assert!(
        body("/src/dyn.ts").contains(&format!("./pages-{marker}/a.ts")),
        "{}",
        body("/src/dyn.ts")
    );
    assert!(
        body("/src/worker.ts").contains(&format!("/src/w-{marker}.ts?worker")),
        "{}",
        body("/src/worker.ts")
    );
    assert!(
        body("/src/assets.ts").contains(&format!("/src/logo-{marker}.svg")),
        "{}",
        body("/src/assets.ts")
    );
    assert!(
        body("/src/plain.ts").contains("#secret") || body("/src/plain.ts").contains("WeakMap"),
        "{}",
        body("/src/plain.ts")
    );
    // B served the store's entries: it wrote none of its own.
    assert_eq!(
        settled_entries(marker).await,
        written_by_a,
        "checkout B wrote entries of its own"
    );
}

// A server without the store compiles the same bytes the store serves: the
// persistent path changes no output, so a hit and a fresh compile agree.
#[tokio::test(flavor = "multi_thread")]
async fn the_store_changes_no_bytes() {
    let marker = "matrix-plain";
    let (with_store, without) = (matrix_app(marker), matrix_app(marker));
    let stored = {
        let server = crate::serve(dev(&with_store, true)).await;
        snapshot(&server, &with_store, marker).await
    };
    settled_entries(marker).await;
    // A second session of the stored checkout: hits throughout.
    let hits = {
        let server = crate::serve(dev(&with_store, true)).await;
        snapshot(&server, &with_store, marker).await
    };
    let fresh = {
        let server = crate::serve(dev(&without, false)).await;
        snapshot(&server, &without, marker).await
    };
    // Dep URL versions are the one planned difference: the store's ledger
    // derives them from the bundle's bytes, a server without it from its
    // session, as Vite does.
    let unversioned = |s: &str| {
        let mut out = String::new();
        let mut rest = s;
        while let Some(i) = rest.find("?v=") {
            out.push_str(&rest[..i + 3]);
            rest = &rest[i + 3..];
            let end = rest
                .find(|c: char| !c.is_ascii_hexdigit())
                .unwrap_or(rest.len());
            rest = &rest[end..];
        }
        out.push_str(rest);
        out
    };
    for (((url, a), (_, b)), (_, c)) in stored.iter().zip(&hits).zip(&fresh) {
        assert_eq!(a, b, "{url}: the hit differs from the compile it stored");
        assert_eq!(
            unversioned(a),
            unversioned(c),
            "{url}: the store's bytes differ from a plain compile"
        );
    }
}

// What a module inlines from outside its source is in its key: an `.env`
// edit between sessions serves the new value, a mode of its own its file's,
// and the default mode's entry is still there when it comes back.
#[tokio::test(flavor = "multi_thread")]
async fn an_env_edit_between_sessions_serves_the_new_value_and_a_mode_its_own() {
    let marker = "matrix-env";
    let app = matrix_app(marker);
    app.write(&[(".env.staging", &format!("VITE_MARKER={marker}:staging\n"))]);
    let env_of = |mode: Option<&str>| {
        let dev = oj_server::DevServer {
            mode: mode.map(str::to_string),
            ..dev(&app, true)
        };
        async move {
            let server = crate::serve(dev).await;
            server.text("/src/env.ts").await
        }
    };
    let first = env_of(None).await;
    assert!(first.contains(&format!("\"{marker}:env\"")), "{first}");
    assert!(first.contains("\"development\""), "{first}");
    settled_entries(marker).await;
    assert_eq!(env_of(None).await, first, "an unchanged env hits");
    app.write(&[(".env", &format!("VITE_MARKER={marker}:edited\n"))]);
    let edited = env_of(None).await;
    assert!(
        edited.contains(&format!("\"{marker}:edited\"")),
        "stale env served:\n{edited}"
    );
    let staging = env_of(Some("staging")).await;
    assert!(
        staging.contains(&format!("\"{marker}:staging\"")),
        "{staging}"
    );
    assert!(staging.contains("\"staging\""), "{staging}");
    assert_eq!(
        env_of(None).await,
        edited,
        "the default mode's entry is its own"
    );
    // Each value compiled to an entry of its own: none replaced another.
    settled_entries(marker).await;
    for value in ["env", "edited", "staging"] {
        assert_eq!(
            shared_entries(&format!("\\\"{marker}:{value}\\\"")).len(),
            1,
            "the {value} value's entry"
        );
    }
}

/// The checkout's own cache (what `put_local` writes to).
fn local_entries(app: &App, needle: &str) -> bool {
    crate::warm_transform_virtual::cached_module_contains(&oj_cache::cache_root(&app.root), needle)
}

// An import from outside the root and the workspace (a library beside the
// checkouts) is served under `/@fs/<abs>`: the same bytes in two checkouts
// that see the same file, yet pinned to this machine, so the importer never
// leaves the checkout's own cache. Each checkout compiles its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_module_pinned_to_its_checkout_is_served_right_and_never_shared() {
    let marker = "matrix-pinned";
    let app_of = || {
        App::new(&[
            ("package.json", r#"{"name":"pinned","version":"1.0.0"}"#),
            (
                "vite.config.js",
                "export default { server: { fs: { allow: [\"..\"] } } };\n",
            ),
            (
                "index.html",
                "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
            ),
            (
                "src/main.ts",
                &format!("import {{ ext }} from \"../../ext-{marker}/x\";\nexport const main = ext + \"-{marker}:main\";\n"),
            ),
        ])
    };
    let (a, b) = (app_of(), app_of());
    // Beside both roots, under no workspace.
    let ext = a.root.parent().unwrap().join(format!("ext-{marker}"));
    std::fs::create_dir_all(&ext).unwrap();
    std::fs::write(
        ext.join("x.ts"),
        format!("export const ext: string = \"{marker}:ext\";\n"),
    )
    .unwrap();
    let serve = |app: &App| {
        let dev = dev(app, true);
        async move {
            let server = crate::serve(dev).await;
            let main = server.text("/src/main.ts").await;
            let import = main
                .split('"')
                .find(|s| s.starts_with("/@fs/"))
                .unwrap_or_else(|| panic!("no /@fs import:\n{main}"))
                .to_string();
            let ext = server.text(&import).await;
            (main, import, ext)
        }
    };
    let (main_a, import_a, ext_a) = serve(&a).await;
    let (main_b, import_b, ext_b) = serve(&b).await;
    assert_eq!(import_a, format!("/@fs{}/x.ts", ext.display()));
    assert_eq!(import_b, import_a, "one file, one url");
    assert_eq!(main_a, main_b, "the same file imported from two checkouts");
    assert_eq!(ext_a, ext_b);
    assert!(ext_a.contains(&format!("{marker}:ext")), "{ext_a}");
    settled_entries(marker).await;
    assert!(
        shared_entries(&format!("{marker}:main")).is_empty(),
        "an importer pinned by /@fs reached the shared store"
    );
    for app in [&a, &b] {
        assert!(
            local_entries(app, &format!("{marker}:main")),
            "{}: the pinned importer is not in the checkout's own cache",
            app.root.display()
        );
    }
}
