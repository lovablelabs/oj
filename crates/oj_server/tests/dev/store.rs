// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The oj store under the dev server when the store itself misbehaves or is
//! shared: a poisoned or corrupt entry, two servers on one store at once,
//! and a compile input that changed between sessions. (A store that cannot
//! be written or is deleted underneath is `oj_cache`'s to test: the run's
//! store is every test's here.)

use std::path::PathBuf;
use std::time::Duration;

use crate::listen::{close, frame_matching, is_reload};
use crate::App;

/// An app whose entry carries `marker`, so its store entries are this
/// test's alone in the run's shared store.
fn app(marker: &str) -> App {
    App::new(&[
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!(
                "import {{ util }} from \"./util\";\nexport const main = util + \"-{marker}\";\n"
            ),
        ),
        (
            "src/util.ts",
            &format!("export const util: string = \"util-{marker}\";\n"),
        ),
    ])
}

fn dev(app: &App) -> oj_server::DevServer {
    oj_server::DevServer {
        store: true,
        ..app.dev()
    }
}

/// The shared store's entries whose text contains `needle`.
fn shared_entries(needle: &str) -> Vec<PathBuf> {
    fn walk(dir: &std::path::Path, needle: &str, out: &mut Vec<PathBuf>) {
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

/// Cache writes are asynchronous: waits until `needle` names at least
/// `count` shared entries.
async fn wait_for_entries(needle: &str, count: usize) -> Vec<PathBuf> {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let found = shared_entries(needle);
        if found.len() >= count {
            return found;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{needle}: {} shared entries, wanted {count}",
            found.len()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// Garbage under a key, and an entry that names another checkout (a store
// copied from elsewhere, another oj's write): the server serves a fresh
// compile and the store ends up with a good entry, never the poison.
#[tokio::test(flavor = "multi_thread")]
async fn a_poisoned_shared_entry_is_recompiled_not_served() {
    let marker = "poison-store";
    let app = app(marker);
    {
        let server = crate::serve(dev(&app)).await;
        assert!(server.text("/src/main.ts").await.contains(marker));
    }
    let entries = wait_for_entries(marker, 1).await;
    let entry = entries
        .iter()
        .find(|p| std::fs::read_to_string(p).unwrap().contains("util-"))
        .cloned()
        .unwrap_or_else(|| entries[0].clone());
    let good = std::fs::read(&entry).unwrap();

    for poison in [
        b"{ not json at all".to_vec(),
        good[..good.len() / 2].to_vec(),
        serde_json::to_vec(&oj_cache::CachedModule {
            code: "import x from \"/@fs//other/checkout/x.js\"; export const main = \"POISON\";"
                .into(),
            imports: vec!["/@fs//other/checkout/x.js".into()],
            kind: "esm".into(),
            ..Default::default()
        })
        .unwrap(),
    ] {
        std::fs::write(&entry, &poison).unwrap();
        let server = crate::serve(dev(&app)).await;
        let main = server.text("/src/main.ts").await;
        assert!(main.contains(marker), "{main}");
        assert!(!main.contains("POISON"), "{main}");
        assert!(!main.contains("/other/checkout"), "{main}");
        drop(server);
        // The poison is gone: removed on read, and the recompile rewrote it.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let now = std::fs::read(&entry).unwrap_or_default();
            if now != poison && !now.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the poisoned entry was neither removed nor rewritten"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let module: oj_cache::CachedModule =
            serde_json::from_slice(&std::fs::read(&entry).unwrap()).unwrap();
        assert!(module.is_relocatable());
        assert!(!module.code.contains("POISON"));
    }
}

// Two servers of two checkouts on one store at once, hammered in parallel:
// both serve the same bytes for every module, whichever compiled first.
#[tokio::test(flavor = "multi_thread")]
async fn two_servers_on_one_store_serve_identical_bytes() {
    let marker = "twin-store";
    let (a, b) = (app(marker), app(marker));
    let extra: Vec<(String, String)> = (0..12)
        .map(|i| {
            (
                format!("src/m{i}.ts"),
                format!("import {{ util }} from \"./util\";\nexport const m{i} = util + {i};\n"),
            )
        })
        .collect();
    for app in [&a, &b] {
        let files: Vec<(&str, &str)> = extra
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        app.write(&files);
    }
    let (sa, sb) = tokio::join!(crate::serve(dev(&a)), crate::serve(dev(&b)));
    let mut urls = vec!["/src/main.ts".to_string(), "/src/util.ts".to_string()];
    urls.extend((0..12).map(|i| format!("/src/m{i}.ts")));
    async fn fetch_all(server: &crate::Server, urls: Vec<String>) -> Vec<String> {
        let mut out = Vec::new();
        for url in urls {
            out.push(server.text(&url).await);
        }
        out
    }
    for round in 0..3 {
        let (from_a, from_b) = tokio::join!(
            fetch_all(&sa, urls.clone()),
            fetch_all(&sb, urls.iter().rev().cloned().collect::<Vec<_>>())
        );
        let from_b: Vec<String> = from_b.into_iter().rev().collect();
        for ((url, ta), tb) in urls.iter().zip(&from_a).zip(&from_b) {
            assert_eq!(ta, tb, "round {round}: {url} differs between the servers");
            if url.ends_with("main.ts") || url.ends_with("util.ts") {
                assert!(ta.contains(marker), "{url}: {ta}");
            } else {
                assert!(ta.contains("util"), "{url}: {ta}");
            }
            for root in [&a.root, &b.root] {
                let root = root.to_string_lossy();
                assert!(!ta.contains(&*root), "{url} names the checkout {root}");
            }
        }
    }
    drop((sa, sb));
    // Each module is one shared entry: the twin never wrote a duplicate.
    let entries = wait_for_entries(marker, 1).await;
    let mut codes: Vec<String> = entries
        .iter()
        .map(|p| {
            serde_json::from_slice::<oj_cache::CachedModule>(&std::fs::read(p).unwrap())
                .unwrap()
                .code
        })
        .collect();
    let total = codes.len();
    codes.sort();
    codes.dedup();
    assert_eq!(
        codes.len(),
        total,
        "two entries hold the same compiled bytes"
    );
}

// A compile input outside the module changed between sessions (tsconfig,
// package.json, the config graph: the salt of every key): the second session
// misses, compiles under its own key and leaves both entries in the store,
// never a stale hit under the old one.
#[tokio::test(flavor = "multi_thread")]
async fn a_config_edit_between_sessions_is_a_miss() {
    let marker = "config-salt-store";
    let app = app(marker);
    app.write(&[("tsconfig.json", "{\"compilerOptions\":{}}")]);
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/main.ts").await
    };
    let first = session().await;
    // Both modules name the marker (util's string, main's suffix).
    let before = wait_for_entries(marker, 2).await.len();
    assert_eq!(session().await, first, "an unchanged session hits");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(shared_entries(marker).len(), before, "a hit writes nothing");
    app.write(&[(
        "tsconfig.json",
        "{\"compilerOptions\":{\"useDefineForClassFields\":true}}",
    )]);
    assert_eq!(session().await, first, "the same source still serves");
    let after = wait_for_entries(marker, before + 2).await;
    assert_eq!(
        after.len(),
        before + 2,
        "both modules again, under the new salt"
    );
    app.write(&[("package.json", "{\"name\":\"renamed\"}")]);
    session().await;
    assert_eq!(
        wait_for_entries(marker, before + 4).await.len(),
        before + 4,
        "package.json is in the salt too"
    );
}

// A stylesheet inlines the files it `@import`s: inputs of its entry that
// change without the sheet's own bytes. An edit to one between sessions is
// a miss that serves the new content, never the old inlined bytes; the
// unchanged sheet still hits.
#[tokio::test(flavor = "multi_thread")]
async fn a_css_import_edited_between_sessions_is_a_miss() {
    let marker = "css-import-store";
    let app = App::new(&[
        (
            "index.html",
            "<!doctype html><link rel=\"stylesheet\" href=\"/src/index.css\">",
        ),
        (
            "src/index.css",
            &format!("@import \"./vars.css\";\n.{marker} {{ color: var(--c); }}\n"),
        ),
        ("src/vars.css", ":root { --c: red; }\n"),
    ]);
    app.settle();
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/index.css").await
    };
    let first = session().await;
    assert!(first.contains("red"), "{first}");
    let before = wait_for_entries(marker, 1).await.len();
    assert_eq!(session().await, first, "unchanged imports hit");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(shared_entries(marker).len(), before, "a hit writes nothing");
    app.write(&[("src/vars.css", ":root { --c: blue; }\n")]);
    let second = session().await;
    assert!(
        second.contains("blue") && !second.contains("red"),
        "the sheet's old import was served:\n{second}"
    );
}

// The nearest tsconfig decides a file's class-field semantics, and the key
// carries the decision: an edit to a nested tsconfig between sessions is a
// miss with the new output, not a hit under the old settings.
#[tokio::test(flavor = "multi_thread")]
async fn a_nested_tsconfig_edit_between_sessions_is_a_miss() {
    let marker = "nested-tsconfig-store";
    let app = App::new(&[
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/tsconfig.json",
            r#"{"compilerOptions":{"target":"ES2022","useDefineForClassFields":false}}"#,
        ),
        (
            "src/main.ts",
            &format!("export class Box {{ label = \"{marker}\"; }}\n"),
        ),
    ]);
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/main.ts").await
    };
    let first = session().await;
    wait_for_entries(marker, 1).await;
    assert_eq!(session().await, first, "unchanged settings hit");
    app.write(&[(
        "src/tsconfig.json",
        r#"{"compilerOptions":{"target":"ES2022","useDefineForClassFields":true}}"#,
    )]);
    // What a restart does: the compiler's tsconfig lookups start over.
    oj_compiler::tsconfig::clear_cache();
    let second = session().await;
    assert_ne!(
        second, first,
        "the nested tsconfig's new semantics were not served"
    );
    assert!(second.contains(marker));
}

/// A checkout laid out as a workspace: a hoisted `node_modules` above the
/// app, as pnpm and yarn workspaces leave it. `App::new`'s dir is the
/// workspace; the app the server runs is `mono/app` under it.
fn workspace_app(marker: &str) -> (App, PathBuf) {
    let app = App::new(&[
        (
            "mono/node_modules/hoisted/package.json",
            r#"{"name":"hoisted","version":"1.0.0","type":"module","main":"index.js"}"#,
        ),
        (
            "mono/node_modules/hoisted/index.js",
            "export const hoisted = \"hoisted\";\n",
        ),
        ("mono/node_modules/hoisted/data.json", "{\"n\":1}\n"),
        (
            "mono/app/package.json",
            r#"{"name":"app","version":"1.0.0"}"#,
        ),
        (
            "mono/app/index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "mono/app/src/main.ts",
            &format!(
                "import {{ hoisted }} from \"hoisted\";\nimport data from \"hoisted/data.json\";\nexport const main = hoisted + data.n + \"-{marker}\";\n"
            ),
        ),
        ("secret.txt", "not for serving\n"),
    ]);
    let root = app.root.join("mono/app");
    (app, root)
}

fn dev_at(app: &App, root: &std::path::Path) -> oj_server::DevServer {
    oj_server::DevServer {
        root: root.to_path_buf(),
        store: true,
        ..app.dev()
    }
}

// A file of a dependency hoisted above the app root that the optimizer
// leaves alone (its JSON) is served at `/@fs/@mono/<rel>`, the same URL in
// every checkout of the workspace, so the importer's entry is shared: the
// second checkout serves the first's bytes and writes no entry of its own,
// and the hoisted file serves under that URL in both.
#[tokio::test(flavor = "multi_thread")]
async fn a_hoisted_dependency_is_shared_across_workspace_checkouts() {
    let marker = "hoisted-store";
    let (a, root_a) = workspace_app(marker);
    let (b, root_b) = workspace_app(marker);
    let main_a = {
        let server = crate::serve(dev_at(&a, &root_a)).await;
        let main = server.text("/src/main.ts").await;
        assert!(
            main.contains("/@fs/@mono/node_modules/hoisted/data.json"),
            "the hoisted import is workspace-relative:\n{main}"
        );
        assert!(!main.contains(&*a.root.to_string_lossy()), "{main}");
        let dep = server
            .get("/@fs/@mono/node_modules/hoisted/data.json")
            .await;
        assert_eq!(dep.status, 200);
        main
    };
    let before = wait_for_entries(marker, 1).await.len();
    let server = crate::serve(dev_at(&b, &root_b)).await;
    assert_eq!(
        server.text("/src/main.ts").await,
        main_a,
        "the second checkout serves the first's bytes"
    );
    let dep = server
        .get("/@fs/@mono/node_modules/hoisted/data.json")
        .await;
    assert_eq!(
        dep.status, 200,
        "the @mono URL resolves against B's workspace"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        shared_entries(marker).len(),
        before,
        "B compiled main.ts again"
    );
}

// `/@fs/@mono/` resolves against the workspace, never past it: a traversal
// that would reach a file beside the workspace is refused like any other
// `/@fs` path outside the allow list.
#[tokio::test(flavor = "multi_thread")]
async fn a_mono_url_cannot_climb_out_of_the_workspace() {
    let (app, root) = workspace_app("mono-traversal");
    let server = crate::serve(dev_at(&app, &root)).await;
    server.text("/src/main.ts").await;
    for url in [
        "/@fs/@mono/../secret.txt",
        "/@fs/@mono/node_modules/../../secret.txt",
        "/@fs/@mono/%2e%2e/secret.txt",
    ] {
        let response = server.get(url).await;
        assert_ne!(
            response.status, 200,
            "{url} served a file outside the workspace"
        );
        assert!(
            !response.body.contains("not for serving"),
            "{url} leaked the file"
        );
    }
}

/// The `/@oj-deps/` URLs a served module imports.
fn dep_urls(code: &str) -> Vec<String> {
    code.split('"')
        .filter(|s| s.starts_with("/@oj-deps/"))
        .map(str::to_string)
        .collect()
}

/// An app with a pre-bundled dependency of its own, `served-dep`, whose
/// entry `src/main.ts` imports it.
fn dep_app(marker: &str, dep_body: &str) -> App {
    App::new(&[
        ("package.json", r#"{"name":"dep-urls","version":"1.0.0"}"#),
        (
            "node_modules/served-dep/package.json",
            r#"{"name":"served-dep","version":"1.0.0","type":"module","main":"index.js"}"#,
        ),
        ("node_modules/served-dep/index.js", dep_body),
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!(
                "import {{ dep }} from \"served-dep\";\nexport const main = dep + \"-{marker}\";\n"
            ),
        ),
    ])
}

/// The dep URLs `main.ts` imports once the optimizer committed its bundle
/// (the URLs are provisional until then).
async fn committed_dep_urls(server: &crate::Server, app: &App) -> Vec<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let urls = dep_urls(&server.text("/src/main.ts").await);
        let manifest = oj_cache::cache_root(&app.root).join("deps");
        let committed = std::fs::read_dir(&manifest)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".json"));
        if committed && !urls.is_empty() {
            return urls;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the optimizer never committed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// Two checkouts bundle the same dependency bytes: with the ledger in the
// store, both mint the same immutable URLs, so the modules compiled against
// them are one entry. A checkout whose dependency differs never serves its
// bytes under a URL the others hand out.
#[tokio::test(flavor = "multi_thread")]
async fn checkouts_bundling_the_same_dependency_mint_the_same_urls() {
    let marker = "dep-urls-store";
    let same = "export const dep = 1;\n";
    let (a, b) = (dep_app(marker, same), dep_app(marker, same));
    let urls_a = {
        let server = crate::serve(dev(&a)).await;
        committed_dep_urls(&server, &a).await
    };
    let urls_b = {
        let server = crate::serve(dev(&b)).await;
        committed_dep_urls(&server, &b).await
    };
    assert_eq!(urls_a, urls_b, "same bytes, same URLs across checkouts");
    let other = dep_app(marker, "export const dep = 2;\n");
    let server = crate::serve(dev(&other)).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let urls_other = loop {
        let urls = committed_dep_urls(&server, &other).await;
        if urls.iter().all(|u| !urls_a.contains(u)) {
            break urls;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "other bytes kept a URL the first checkouts serve: {urls:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(urls_other.len(), urls_a.len());
    assert!(server.text(&urls_other[0]).await.contains("2"));
}

// Without the store there is no ledger: each session mints its own dep
// versions, as Vite's sessionTimestamp does, and never re-reads a bundle to
// vouch for its bytes.
#[tokio::test(flavor = "multi_thread")]
async fn without_the_store_each_session_mints_its_own_dep_urls() {
    let app = dep_app("dep-urls-no-store", "export const dep = 1;\n");
    let session = || async {
        let server = crate::serve(app.dev()).await;
        committed_dep_urls(&server, &app).await
    };
    let first = session().await;
    // A warm restart keeps the manifest's versions, as Vite's does; a cold
    // one (the deps cache cleared) has no ledger to vouch for the bytes.
    assert_eq!(session().await, first, "a warm restart keeps its versions");
    std::fs::remove_dir_all(oj_cache::cache_root(&app.root).join("deps")).unwrap();
    let second = session().await;
    assert_eq!(first.len(), second.len());
    assert_ne!(
        first, second,
        "a cold session without the store reused a version"
    );
    assert!(
        !oj_cache::cache_root(&app.root).join("dep-ledger").exists(),
        "a ledger was written without the store"
    );
}

// An `import.meta.glob` expansion is a store entry's input too: a file added
// under the pattern while no server ran makes the next session's hit a miss
// (the glob row re-expands against this checkout), never a stale listing.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_added_under_a_glob_between_sessions_is_a_miss() {
    let marker = "glob-trace-store";
    let app = App::new(&[
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!("export const pages = import.meta.glob(\"./pages/*.ts\");\nexport const tag = \"{marker}\";\n"),
        ),
        ("src/pages/a.ts", "export default 1;\n"),
    ]);
    let first = {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/main.ts").await
    };
    assert!(first.contains("./pages/a.ts"), "{first}");
    assert!(!first.contains("./pages/b.ts"));
    wait_for_entries(marker, 1).await;
    app.write(&[("src/pages/b.ts", "export default 2;\n")]);
    let server = crate::serve(dev(&app)).await;
    let second = server.text("/src/main.ts").await;
    assert!(
        second.contains("./pages/b.ts"),
        "the stored expansion was served without the new page:\n{second}"
    );
}

/// A config whose plugin reads an optional side file during `transform` and
/// takes a default when it is missing: `transforms.log` counts its runs.
const OPTIONAL_THEME_PLUGIN: &str = r#"import fs from "node:fs";
const here = new URL(".", import.meta.url).pathname;
export default {
  plugins: [{
    name: "optional-theme",
    transform(code, id) {
      if (!id.split("?")[0].endsWith("/src/main.ts")) return null;
      fs.appendFileSync(here + "transforms.log", id + "\n");
      let theme = "default";
      try {
        theme = fs.readFileSync(here + "theme.txt", "utf8").trim();
      } catch {}
      return { code: code.replace("__THEME__", theme), map: null };
    },
  }],
};
"#;

fn transforms(app: &App) -> usize {
    std::fs::read_to_string(app.root.join("transforms.log"))
        .unwrap_or_default()
        .lines()
        .count()
}

// A side file the plugin looked for and did not find is an input of the
// entry too: the fallback it took is baked in. Creating the file between
// sessions is a miss (the row records the absence), so the next session
// transforms again and serves the file's value, as Vite would.
#[tokio::test(flavor = "multi_thread")]
async fn a_side_file_created_after_a_transform_missed_it_is_a_miss() {
    let marker = "optional-theme-store";
    let app = App::new(&[
        ("vite.config.mjs", OPTIONAL_THEME_PLUGIN),
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!("export const theme = \"__THEME__-{marker}\";\n"),
        ),
    ]);
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/main.ts").await
    };
    let first = session().await;
    assert!(first.contains(&format!("default-{marker}")), "{first}");
    assert_eq!(transforms(&app), 1);
    wait_for_entries(marker, 1).await;
    assert!(session().await.contains(&format!("default-{marker}")));
    assert_eq!(transforms(&app), 1, "a warm hit runs no transform");
    app.write(&[("theme.txt", "dark\n")]);
    let third = session().await;
    assert!(
        third.contains(&format!("dark-{marker}")),
        "the entry compiled without the file was served after it appeared:\n{third}"
    );
    assert_eq!(transforms(&app), 2);
    // The file read is now a traced input: an edit misses too.
    wait_for_entries(&format!("dark-{marker}"), 1).await;
    app.write(&[("theme.txt", "light\n")]);
    assert!(session().await.contains(&format!("light-{marker}")));
    assert_eq!(transforms(&app), 3);
}

// A plugin that collects state from every module's transform (UnoCSS's
// shape) sees no module a persistent hit skips: with one active, app modules
// compile each session and are never persisted; the session still works.
#[tokio::test(flavor = "multi_thread")]
async fn app_modules_compile_each_session_under_a_collector_plugin() {
    let marker = "collector-store";
    let app = App::new(&[
        (
            "vite.config.mjs",
            r#"import fs from "node:fs";
const here = new URL(".", import.meta.url).pathname;
export default {
  plugins: [{
    name: "unocss:collector",
    transform(code, id) {
      if (id.split("?")[0].endsWith("/src/main.ts")) fs.appendFileSync(here + "transforms.log", id + "\n");
      return null;
    },
  }],
};
"#,
        ),
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!("export const main = \"{marker}\";\n"),
        ),
    ]);
    for session in 1..=3 {
        let server = crate::serve(dev(&app)).await;
        assert!(server.text("/src/main.ts").await.contains(marker));
        assert_eq!(
            transforms(&app),
            session,
            "session {session} transformed afresh"
        );
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        shared_entries(marker).is_empty(),
        "an app module was persisted under a collector plugin"
    );
}

// A source file outside the app root but in the workspace (a monorepo
// package) is named by its `/@fs/@mono/<rel>` url in its own debug info
// (the sourcemap's `sources`), so its entry carries no checkout's path, goes
// to the shared store, and the second checkout hits it.
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_package_source_is_path_free_and_shared() {
    let marker = "ws-package-store";
    let checkout =
        || {
            App::new(&[
            ("mono/node_modules/.keep", ""),
            (
                "mono/packages/ui/label.ts",
                &format!("export const label: string = \"{marker}\";\n"),
            ),
            ("mono/app/package.json", r#"{"name":"app","version":"1.0.0"}"#),
            (
                "mono/app/index.html",
                "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
            ),
            (
                "mono/app/src/main.ts",
                "import { label } from \"../../packages/ui/label\";\nexport const main = label;\n",
            ),
        ])
        };
    let (a, b) = (checkout(), checkout());
    let url = "/@fs/@mono/packages/ui/label.ts";
    let label_a = {
        let server = crate::serve(dev_at(&a, &a.root.join("mono/app"))).await;
        let main = server.text("/src/main.ts").await;
        assert!(main.contains(url), "{main}");
        let label = server.get(url).await;
        assert_eq!(label.status, 200, "{}", label.body);
        assert!(label.body.contains(marker));
        label.body
    };
    let entries = wait_for_entries(marker, 1).await;
    let package = entries
        .iter()
        .map(|p| {
            serde_json::from_slice::<oj_cache::CachedModule>(&std::fs::read(p).unwrap()).unwrap()
        })
        .find(|m| m.code.contains("label"))
        .expect("the package's entry is in the shared store");
    let map = package.map_json.clone().unwrap_or_default();
    assert!(map.contains(url), "the map names the served url: {map}");
    for root in [&a.root, &b.root] {
        let root = root.to_string_lossy();
        assert!(!map.contains(&*root), "the map names {root}: {map}");
        assert!(!package.code.contains(&*root));
    }
    let before = entries.len();
    let server = crate::serve(dev_at(&b, &b.root.join("mono/app"))).await;
    server.text("/src/main.ts").await;
    assert_eq!(server.get(url).await.body, label_a, "B serves A's bytes");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        shared_entries(marker).len(),
        before,
        "B compiled the package again"
    );
}

// An import the entry resolved to a file that moved since (`./util` to
// `util/index.ts` on a branch switch, the importer untouched): the next
// session misses, resolves anew and serves the file where it is, instead of
// a hit whose import 404s.
#[tokio::test(flavor = "multi_thread")]
async fn an_import_whose_target_moved_between_sessions_is_a_miss() {
    let marker = "moved-import-store";
    let app = app(marker);
    let first = {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/main.ts").await
    };
    assert!(first.contains("\"/src/util.ts\""), "{first}");
    wait_for_entries(marker, 2).await;
    std::fs::create_dir_all(app.root.join("src/util")).unwrap();
    std::fs::rename(
        app.root.join("src/util.ts"),
        app.root.join("src/util/index.ts"),
    )
    .unwrap();
    let server = crate::serve(dev(&app)).await;
    let second = server.text("/src/main.ts").await;
    assert!(
        second.contains("\"/src/util/index.ts\""),
        "the entry with the old resolution was served:\n{second}"
    );
    assert_eq!(server.get("/src/util/index.ts").await.status, 200);
}

/// A config whose plugin rewrites the side file it reads during
/// `transform`: the entry's output comes from the file as it was, its
/// digest from the file as it is.
const REWRITING_THEME_PLUGIN: &str = r#"import fs from "node:fs";
const here = new URL(".", import.meta.url).pathname;
export default {
  plugins: [{
    name: "rewriting-theme",
    transform(code, id) {
      if (!id.split("?")[0].endsWith("/src/main.ts")) return null;
      const theme = fs.readFileSync(here + "theme.txt", "utf8").trim();
      fs.writeFileSync(here + "theme.txt", theme + "+");
      return { code: code.replace("__THEME__", theme), map: null };
    },
  }],
};
"#;

// A module hard-invalidated by an edit this session compiles under a key
// that carries the process's invalidation counter: no other session
// computes it, so the entry stays in memory. The next session compiles the
// edited file cold and persists it under the key everyone computes. The
// socket's frame says the watcher has invalidated the module: a request
// ahead of the watcher reads the edited source and compiles it under the
// key every session computes, which is the cold case.
#[tokio::test(flavor = "multi_thread")]
async fn an_in_session_edits_recompile_is_not_persisted_but_the_next_sessions_is() {
    let before = "inv-before-store";
    let after = "inv-after-store";
    let app = App::new(&[
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!("export const main = \"{before}\";\n"),
        ),
    ]);
    {
        let server = crate::serve(dev(&app)).await;
        let listening = server.listen().await;
        let (mut socket, _) = server.ws(listening.addr, "/__ws", None).await;
        assert!(server.text("/src/main.ts").await.contains(before));
        wait_for_entries(before, 1).await;
        app.write(&[(
            "src/main.ts",
            &format!("export const main = \"{after}\";\n"),
        )]);
        frame_matching(&mut socket, "the edit's reload frame", is_reload).await;
        close(socket).await;
        assert!(
            server.text("/src/main.ts").await.contains(after),
            "the edit serves once the watcher has it"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            shared_entries(after).is_empty(),
            "an edit's recompile was persisted under this session's key"
        );
    }
    let server = crate::serve(dev(&app)).await;
    assert!(server.text("/src/main.ts").await.contains(after));
    wait_for_entries(after, 1).await;
}

// A transform that read hundreds of files (a scanner over the tree) makes
// an entry whose warm hit would cost as much as the compile: it stays in
// memory, served all the same.
#[tokio::test(flavor = "multi_thread")]
async fn an_entry_with_hundreds_of_trace_rows_stays_in_memory() {
    let marker = "many-rows-store";
    let mut files: Vec<(String, String)> = (0..300)
        .map(|i| (format!("side/f{i}.txt"), format!("{i}\n")))
        .collect();
    files.push((
        "vite.config.mjs".into(),
        r#"import fs from "node:fs";
const here = new URL(".", import.meta.url).pathname;
export default {
  plugins: [{
    name: "scanner",
    transform(code, id) {
      if (!id.split("?")[0].endsWith("/src/main.ts")) return null;
      let n = 0;
      for (const f of fs.readdirSync(here + "side")) n += fs.readFileSync(here + "side/" + f, "utf8").length;
      return { code: code.replace("__N__", String(n)), map: null };
    },
  }],
};
"#
        .into(),
    ));
    files.push((
        "index.html".into(),
        "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>".into(),
    ));
    files.push((
        "src/main.ts".into(),
        format!("export const n = __N__; export const m = \"{marker}\";\n"),
    ));
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let app = App::new(&refs);
    let server = crate::serve(dev(&app)).await;
    let body = server.text("/src/main.ts").await;
    assert!(body.contains(marker) && !body.contains("__N__"), "{body}");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(
        shared_entries(marker).is_empty(),
        "an entry with hundreds of rows was persisted"
    );
}

// A side file written while the transform that read it ran (here by the
// transform itself; an editor's save in the same instant is the same race)
// is digested as it is now, next to output built from what it was. Such an
// entry is never persisted: the next session transforms again.
#[tokio::test(flavor = "multi_thread")]
async fn a_side_file_written_during_its_transform_is_not_persisted() {
    let marker = "unsettled-theme-store";
    let app = App::new(&[
        ("vite.config.mjs", REWRITING_THEME_PLUGIN),
        ("theme.txt", "dark\n"),
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!("export const theme = \"__THEME__-{marker}\";\n"),
        ),
    ]);
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/main.ts").await
    };
    assert!(session().await.contains(&format!("dark-{marker}")));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        shared_entries(marker).is_empty(),
        "an entry whose side file was written under it was persisted"
    );
    assert!(!crate::warm_transform_virtual::cached_module_contains(
        &oj_cache::cache_root(&app.root),
        marker
    ));
    let second = session().await;
    assert!(
        second.contains(&format!("dark+-{marker}")),
        "the entry built from the older file was served:\n{second}"
    );
}

// The app's plugin file is in the salt when it is an `oj.plugins.mjs` (run
// in a vite config's place): an edit to it between sessions is a miss, and
// the edited plugin's output is served.
#[tokio::test(flavor = "multi_thread")]
async fn an_oj_plugins_file_edit_between_sessions_is_a_miss() {
    let marker = "oj-plugins-salt-store";
    let plugin = |tag: &str| {
        format!(
            r#"export default [{{
  name: "tagger",
  transform(code, id) {{
    if (!id.split("?")[0].endsWith("/src/main.ts")) return null;
    return {{ code: code.replace("__TAG__", "{tag}"), map: null }};
  }},
}}];
"#
        )
    };
    let app = App::new(&[
        ("oj.plugins.mjs", &plugin("one")),
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!("export const tag = \"__TAG__-{marker}\";\n"),
        ),
    ]);
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/main.ts").await
    };
    assert!(session().await.contains(&format!("one-{marker}")));
    wait_for_entries(marker, 1).await;
    app.write(&[("oj.plugins.mjs", &plugin("two"))]);
    let second = session().await;
    assert!(
        second.contains(&format!("two-{marker}")),
        "the entry of the old plugin file was served:\n{second}"
    );
}

// Tracing coverage

/// Dates `rel` a while back: a side input written in the seconds before a
/// compile counts as written under it (the racy mtime window), and the
/// entry is not persisted. The fixtures here are older than that.
fn settle(app: &App, rel: &str) {
    std::fs::File::open(app.root.join(rel))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(10))
        .unwrap();
}

/// A config whose plugin lists a directory during `transform` and bakes the
/// entry count in: a route or icon enumerator's shape.
const LISTING_PLUGIN: &str = r#"import fs from "node:fs";
const here = new URL(".", import.meta.url).pathname;
export default {
  plugins: [{
    name: "icon-count",
    transform(code, id) {
      if (!id.split("?")[0].endsWith("/src/main.ts")) return null;
      const count = fs.readdirSync(here + "icons").length;
      return { code: code.replace("__COUNT__", String(count)), map: null };
    },
  }],
};
"#;

// A directory the plugin listed is an input of the entry: the listing is
// traced as a directory row, and a file added under it between sessions is
// a miss, so the next session counts it.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_added_under_a_listed_directory_between_sessions_is_a_miss() {
    let marker = "listed-dir-store";
    let app = App::new(&[
        ("vite.config.mjs", LISTING_PLUGIN),
        ("icons/a.svg", "<svg/>"),
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!("export const icons = \"__COUNT__-{marker}\";\n"),
        ),
    ]);
    settle(&app, "icons");
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/main.ts").await
    };
    let first = session().await;
    assert!(first.contains(&format!("\"1-{marker}\"")), "{first}");
    wait_for_entries(marker, 1).await;
    app.write(&[("icons/b.svg", "<svg/>")]);
    let second = session().await;
    assert!(
        second.contains(&format!("\"2-{marker}\"")),
        "the entry with the old listing was served:\n{second}"
    );
}

/// A config whose plugin checks for a side file during `transform` without
/// reading it: the check's answer picks the output.
const FLAG_PLUGIN: &str = r#"import fs from "node:fs";
const here = new URL(".", import.meta.url).pathname;
export default {
  plugins: [{
    name: "flag-check",
    transform(code, id) {
      if (!id.split("?")[0].endsWith("/src/main.ts")) return null;
      const flag = fs.existsSync(here + "flag.txt") ? "a" : "b";
      return { code: code.replace("__FLAG__", flag), map: null };
    },
  }],
};
"#;

// An existence check is a file row with the read's meaning: the file the
// plugin looked for and did not find is a digest-less row, and a session
// that finds it is a miss.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_created_after_a_transform_checked_for_it_is_a_miss() {
    let marker = "flag-check-store";
    let app = App::new(&[
        ("vite.config.mjs", FLAG_PLUGIN),
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!("export const flag = \"__FLAG__-{marker}\";\n"),
        ),
    ]);
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/main.ts").await
    };
    let first = session().await;
    assert!(first.contains(&format!("\"b-{marker}\"")), "{first}");
    wait_for_entries(marker, 1).await;
    app.write(&[("flag.txt", "")]);
    let second = session().await;
    assert!(
        second.contains(&format!("\"a-{marker}\"")),
        "the entry built without the flag was served after it appeared:\n{second}"
    );
}

/// A config whose plugin reads its side file by a file URL, as a module
/// next to its own source does (`new URL("./x", import.meta.url)`).
const URL_THEME_PLUGIN: &str = r#"import fs from "node:fs";
export default {
  plugins: [{
    name: "url-theme",
    transform(code, id) {
      if (!id.split("?")[0].endsWith("/src/main.ts")) return null;
      const theme = fs.readFileSync(new URL("./theme.txt", import.meta.url), "utf8").trim();
      return { code: code.replace("__THEME__", theme), map: null };
    },
  }],
};
"#;

// A read by URL is traced like one by path: the file's edit between
// sessions is a miss.
#[tokio::test(flavor = "multi_thread")]
async fn a_side_file_read_by_url_and_edited_between_sessions_is_a_miss() {
    let marker = "url-theme-store";
    let app = App::new(&[
        ("vite.config.mjs", URL_THEME_PLUGIN),
        ("theme.txt", "dark\n"),
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!("export const theme = \"__THEME__-{marker}\";\n"),
        ),
    ]);
    settle(&app, "theme.txt");
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/main.ts").await
    };
    let first = session().await;
    assert!(first.contains(&format!("\"dark-{marker}\"")), "{first}");
    wait_for_entries(marker, 1).await;
    app.write(&[("theme.txt", "light\n")]);
    let second = session().await;
    assert!(
        second.contains(&format!("\"light-{marker}\"")),
        "the entry built from the old file was served:\n{second}"
    );
}

// CSS tracing

/// `rel`, requested as the page's stylesheet: the served module carries
/// the sheet's text.
fn sheet_app(marker: &str, rel: &str, body: &str, files: &[(&str, &str)]) -> App {
    let app = App::new(&[
        (
            "index.html",
            &format!("<!doctype html><link rel=\"stylesheet\" href=\"/{rel}\">"),
        ),
        (rel, &format!("{body}\n.{marker} {{ margin: 0; }}\n")),
    ]);
    app.write(files);
    app
}

// A Sass `@use "theme"` answered by a package was looked for beside the
// importer first; those candidates are inputs of the entry (digest-less
// rows). A partial created at one of them between sessions shadows the
// package, so the next session is a miss and serves the partial, as a
// server without the store does.
#[tokio::test(flavor = "multi_thread")]
async fn a_sass_partial_added_that_shadows_a_module_is_a_miss() {
    let marker = "sass-shadow-store";
    let app = sheet_app(
        marker,
        "src/styles/main.scss",
        "@use \"theme\";\n.t { color: theme.$c; }",
        &[("node_modules/theme/_index.scss", "$c: red;\n")],
    );
    settle(&app, "node_modules/theme/_index.scss");
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/styles/main.scss").await
    };
    let first = session().await;
    assert!(first.contains("red"), "{first}");
    wait_for_entries(marker, 1).await;
    assert!(session().await.contains("red"), "unchanged inputs hit");
    app.write(&[("src/styles/_theme.scss", "$c: blue;\n")]);
    let second = session().await;
    // The dev compile prints the color as `#00f`.
    assert!(
        (second.contains("#00f") || second.contains("blue")) && !second.contains("red"),
        "the entry built before the partial shadowed the package was served:\n{second}"
    );
}

// The same for a CSS `@import "x"`: `x` and `x.css` beside the importer
// are tried before the package, so a sheet created there between sessions
// is a miss that serves the local sheet.
#[tokio::test(flavor = "multi_thread")]
async fn a_css_sheet_added_that_shadows_a_package_import_is_a_miss() {
    let marker = "css-shadow-store";
    let app = sheet_app(
        marker,
        "src/index.css",
        "@import \"x\";",
        &[
            (
                "node_modules/x/package.json",
                r#"{"name":"x","style":"x.css"}"#,
            ),
            ("node_modules/x/x.css", ".pkg { color: red; }\n"),
        ],
    );
    settle(&app, "node_modules/x/x.css");
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/index.css").await
    };
    let first = session().await;
    assert!(first.contains(".pkg"), "{first}");
    wait_for_entries(marker, 1).await;
    assert!(session().await.contains(".pkg"), "unchanged inputs hit");
    app.write(&[("src/x.css", ".local { color: blue; }\n")]);
    let second = session().await;
    assert!(
        second.contains(".local") && !second.contains(".pkg"),
        "the entry built before the local sheet shadowed the package was served:\n{second}"
    );
}

/// A PostCSS config whose plugin injects a side file's text without
/// declaring it (postcss-url's inlining, a home-grown plugin): the read is
/// the engine's TracingFs to see.
const SIDE_FILE_POSTCSS: &str = r#"import { readFileSync } from "node:fs";
const here = new URL(".", import.meta.url).pathname;
export default {
  plugins: [{
    postcssPlugin: "side",
    Once(root) {
      root.append(`.${readFileSync(here + "side.txt", "utf8").trim()} { margin: 0; }`);
    },
  }],
};
"#;

// A file a PostCSS plugin read on its own is an input of the sheet: edited
// between sessions, the entry is a miss and the new text is served.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_a_postcss_plugin_read_and_edited_between_sessions_is_a_miss() {
    crate::require_fixture!("postcss");
    let marker = "postcss-side-store";
    let app = sheet_app(
        marker,
        "src/index.css",
        ".a { color: red; }",
        &[
            (
                "package.json",
                r#"{"name":"postcss-side","version":"1.0.0"}"#,
            ),
            ("postcss.config.mjs", SIDE_FILE_POSTCSS),
            ("side.txt", "dark\n"),
        ],
    );
    app.link_fixture("postcss");
    settle(&app, "side.txt");
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/index.css").await
    };
    let first = session().await;
    assert!(first.contains(".dark"), "{first}");
    wait_for_entries(marker, 1).await;
    assert!(session().await.contains(".dark"), "unchanged inputs hit");
    app.write(&[("side.txt", "light\n")]);
    let second = session().await;
    assert!(
        second.contains(".light") && !second.contains(".dark"),
        "the entry built from the old side file was served:\n{second}"
    );
}

/// A PostCSS config whose plugin declares a `dir-dependency` and bakes the
/// count of the files under it in, as an icon-sprite plugin does.
const DIR_DEPENDENCY_POSTCSS: &str = r#"import { readdirSync } from "node:fs";
const here = new URL(".", import.meta.url).pathname;
export default {
  plugins: [{
    postcssPlugin: "icons",
    Once(root, { result }) {
      const count = readdirSync(here + "icons").filter((n) => n.endsWith(".svg")).length;
      root.append(`.icons-${count} { margin: 0; }`);
      result.messages.push({ type: "dir-dependency", plugin: "icons", dir: here + "icons", glob: "*.svg", parent: result.opts.from });
    },
  }],
};
"#;

// A declared `dir-dependency` is a listing row for its directory, not the
// files matched at compile time: a file added under it between sessions is
// a miss, and the next session counts it.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_added_under_a_postcss_dir_dependency_between_sessions_is_a_miss() {
    crate::require_fixture!("postcss");
    let marker = "postcss-dir-dep-store";
    let app = sheet_app(
        marker,
        "src/index.css",
        ".a { color: red; }",
        &[
            (
                "package.json",
                r#"{"name":"postcss-dir-dep","version":"1.0.0"}"#,
            ),
            ("postcss.config.mjs", DIR_DEPENDENCY_POSTCSS),
            ("icons/a.svg", "<svg/>"),
        ],
    );
    app.link_fixture("postcss");
    settle(&app, "icons");
    settle(&app, "icons/a.svg");
    let session = || async {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/index.css").await
    };
    let first = session().await;
    assert!(first.contains(".icons-1"), "{first}");
    let entries = wait_for_entries(marker, 1).await;
    // The row is the directory's listing (stored workspace-relative), with
    // the matched file's row beside it.
    let entry = std::fs::read_to_string(&entries[0]).unwrap();
    assert!(
        entry.contains("\"dir:ws:icons\"") && entry.contains("\"ws:icons/a.svg\""),
        "no listing row for the declared directory:\n{entry}"
    );
    assert!(session().await.contains(".icons-1"), "unchanged inputs hit");
    app.write(&[("icons/b.svg", "<svg/>")]);
    let second = session().await;
    assert!(
        second.contains(".icons-2"),
        "the entry with the old listing was served:\n{second}"
    );
}

// ---- `oj store verify`: rebuild and compare ----

fn verifying(app: &App) -> oj_server::DevServer {
    oj_server::DevServer {
        verify: true,
        ..dev(app)
    }
}

/// A transform whose output carries a fresh random stamp: the same inputs
/// never compile to the same bytes twice.
const STAMPING_PLUGIN: &str = r#"export default {
  plugins: [{
    name: "stamping",
    transform(code, id) {
      if (!id.split("?")[0].endsWith("/src/main.ts")) return null;
      return { code: code + "\n// stamp " + Math.random() + "\n", map: null };
    },
  }],
};
"#;

fn stamped_app(marker: &str) -> App {
    App::new(&[
        ("vite.config.mjs", STAMPING_PLUGIN),
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!("export const main = \"{marker}\";\n"),
        ),
    ])
}

// Under verification a second session recompiles every hit and compares:
// a pure app reproduces, every module is counted, nothing diverges, and
// the store keeps one entry per module.
#[tokio::test(flavor = "multi_thread")]
async fn a_verifying_session_recompiles_every_hit_and_a_pure_app_reproduces() {
    let marker = "verify-pure-store";
    let app = app(marker);
    {
        let server = crate::serve(dev(&app)).await;
        server.text("/src/main.ts").await;
        server.text("/src/util.ts").await;
        assert!(server.built.flush_store(Duration::from_secs(10)).await);
        assert_eq!(
            server.built.verification(),
            oj_server::store_verify::Verification::default(),
            "a session without the flag verifies nothing"
        );
    }
    assert_eq!(shared_entries(marker).len(), 2);
    let server = crate::serve(verifying(&app)).await;
    assert!(server.text("/src/main.ts").await.contains(marker));
    assert!(server.text("/src/util.ts").await.contains(marker));
    let found = server.built.verification();
    assert_eq!(found.checked, 2, "both hits were recompiled");
    assert!(found.diverged.is_empty(), "{found:?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        shared_entries(marker).len(),
        2,
        "a verified hit writes no second entry"
    );
}

// An impure transform diverges: the module is reported with the plugins
// that ran, the fresh output is served, the entry on disk stands, and the
// recompile is not persisted beside it.
#[tokio::test(flavor = "multi_thread")]
async fn an_impure_transform_is_reported_served_fresh_and_not_persisted_again() {
    let marker = "verify-impure-store";
    let app = stamped_app(marker);
    let first = {
        let server = crate::serve(dev(&app)).await;
        let text = server.text("/src/main.ts").await;
        assert!(text.contains("// stamp 0."), "{text}");
        assert!(server.built.flush_store(Duration::from_secs(10)).await);
        text
    };
    assert_eq!(shared_entries(marker).len(), 1);
    let second = {
        let server = crate::serve(verifying(&app)).await;
        let text = server.text("/src/main.ts").await;
        let found = server.built.verification();
        assert_eq!(found.checked, 1);
        assert_eq!(found.diverged.len(), 1, "{found:?}");
        let d = &found.diverged[0];
        assert_eq!(d.url, "/src/main.ts");
        assert!(
            d.detail.starts_with("code differs from line "),
            "{}",
            d.detail
        );
        assert!(d.plugins.iter().any(|p| p == "stamping"), "{:?}", d.plugins);
        text
    };
    assert_ne!(second, first, "the fresh output is what is served");
    assert!(second.contains(marker));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let entries = shared_entries(marker);
    assert_eq!(entries.len(), 1, "the divergent recompile was persisted");
    let stored: oj_cache::CachedModule =
        serde_json::from_slice(&std::fs::read(&entries[0]).unwrap()).unwrap();
    assert!(
        first.contains(
            stored
                .code
                .trim_end_matches('\n')
                .rsplit("// stamp ")
                .next()
                .unwrap()
        ),
        "the entry on disk is the first session's"
    );
    // A plain third session serves the entry, as every other session would.
    let server = crate::serve(dev(&app)).await;
    assert_eq!(server.text("/src/main.ts").await, first);
}

// Verification counts what the store served: under a collector plugin app
// modules compile each session, so there is nothing to compare.
#[tokio::test(flavor = "multi_thread")]
async fn verification_counts_only_what_the_store_served() {
    let marker = "verify-collector-store";
    let app = App::new(&[
        (
            "vite.config.mjs",
            r#"export default {
  plugins: [{ name: "unocss:collector", transform() { return null; } }],
};
"#,
        ),
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            &format!("export const main = \"{marker}\";\n"),
        ),
    ]);
    {
        let server = crate::serve(dev(&app)).await;
        assert!(server.text("/src/main.ts").await.contains(marker));
        assert!(server.built.flush_store(Duration::from_secs(10)).await);
    }
    let server = crate::serve(verifying(&app)).await;
    assert!(server.text("/src/main.ts").await.contains(marker));
    let found = server.built.verification();
    assert_eq!(found.checked, 0, "nothing was served from the store");
    assert!(found.diverged.is_empty());
}

// A flush resolves once every entry handed to the writer is on disk: what
// a verify run (and a test) relies on instead of sleeping.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_flush_resolves_once_every_entry_is_on_disk() {
    let marker = "verify-flush-store";
    let app = app(marker);
    let files: Vec<(String, String)> = (0..24)
        .map(|i| {
            (
                format!("src/m{i}.ts"),
                format!("export const m{i} = \"{marker}-{i}\";\n"),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    app.write(&refs);
    let server = crate::serve(dev(&app)).await;
    assert!(
        server.built.flush_store(Duration::ZERO).await,
        "nothing compiled: nothing to wait for"
    );
    for i in 0..24 {
        server.text(&format!("/src/m{i}.ts")).await;
    }
    assert!(server.built.flush_store(Duration::from_secs(10)).await);
    assert_eq!(
        shared_entries(&format!("{marker}-")).len(),
        24,
        "every entry is on disk the moment the flush returns"
    );
}

fn verify_request(app: &App) -> oj_server::store_verify::VerifyRequest {
    oj_server::store_verify::VerifyRequest {
        root: app.root.clone(),
        config: None,
        mode: None,
        rolldown: tokio::runtime::Handle::current(),
    }
}

// The command's run, in process: two sessions on the store. A pure app
// passes with every module served and checked; an impure one fails and
// names the module.
#[tokio::test(flavor = "multi_thread")]
async fn a_verify_run_passes_a_pure_app_and_fails_an_impure_one() {
    let pure = app("verify-run-pure-store");
    let run = oj_server::store_verify::run(verify_request(&pure))
        .await
        .expect("the run completes");
    assert_eq!(run.compiled, 2, "{run}");
    assert!(run.persisted, "{run}");
    assert_eq!(run.modules, 2, "{run}");
    assert_eq!(run.verification.checked, 2, "{run}");
    assert_eq!(run.unshared(), 0, "{run}");
    assert!(run.passed(), "{run}");
    assert!(run.wire.is_empty());
    let text = run.to_string();
    assert!(
        text.contains(
            "second session: 2 modules, 2 served from the store and recompiled, 0 compiled afresh"
        ),
        "{text}"
    );
    assert!(text.contains("every hit reproduced"), "{text}");

    let impure = stamped_app("verify-run-impure-store");
    let run = oj_server::store_verify::run(verify_request(&impure))
        .await
        .expect("the run completes");
    assert!(!run.passed(), "{run}");
    assert_eq!(run.verification.checked, 1, "{run}");
    assert_eq!(run.verification.diverged.len(), 1, "{run}");
    assert_eq!(run.verification.diverged[0].url, "/src/main.ts");
    assert_eq!(
        run.verification.diverged[0].plugins,
        vec!["stamping".to_string()]
    );
    let text = run.to_string();
    assert!(
        text.contains("diverged: /src/main.ts: code differs from line"),
        "{text}"
    );
    assert!(text.contains("(plugins: stamping)"), "{text}");
    assert!(text.ends_with("1 modules did not reproduce\n"), "{text}");
}

// A run on an app the store cannot share passes, and says it checked
// nothing rather than claiming a reproduction it never tested.
#[tokio::test(flavor = "multi_thread")]
async fn a_verify_run_with_nothing_shared_says_so() {
    let app = App::new(&[
        (
            "vite.config.mjs",
            r#"export default {
  plugins: [{ name: "unocss:collector", transform() { return null; } }],
};
"#,
        ),
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/main.ts\"></script>",
        ),
        (
            "src/main.ts",
            "export const main = \"verify-run-unshared\";\n",
        ),
    ]);
    let run = oj_server::store_verify::run(verify_request(&app))
        .await
        .expect("the run completes");
    assert!(run.passed(), "{run}");
    assert_eq!(run.verification.checked, 0, "{run}");
    assert_eq!(run.unshared(), run.modules, "{run}");
    assert!(run.to_string().contains("nothing to verify"), "{run}");
}

// A root that is not there is an error, not a run of two sessions on the
// current directory.
#[tokio::test(flavor = "multi_thread")]
async fn a_verify_run_on_a_missing_root_is_an_error() {
    let err = oj_server::store_verify::run(oj_server::store_verify::VerifyRequest {
        root: std::path::PathBuf::from("/nonexistent/oj-verify-root"),
        config: None,
        mode: None,
        rolldown: tokio::runtime::Handle::current(),
    })
    .await
    .expect_err("no root, no run");
    assert!(err.to_string().contains("app root not found"), "{err}");
}

// A plugin that learns something about a file from its plain id's transform
// and serves it under a query variant (the router code-splitter: a route
// file's shared bindings, found while transforming `route.tsx`, emitted for
// `route.tsx?tsr-shared=1`). When the plain file is a store hit its transform
// never ran in this session, and a variant compiled fresh now (first asked
// for in this session) must still see what the plain transform would have
// taught the plugin: the server replays it first.
#[tokio::test(flavor = "multi_thread")]
async fn a_variant_compiled_after_its_plain_file_hit_sees_the_plain_transform() {
    let marker = "variant-store";
    let app = App::new(&[
        (
            "vite.config.mjs",
            r#"const learned = new Map();
export default {
  plugins: [{
    name: "splitter",
    transform(code, id) {
      const [base, query] = id.split("?");
      if (!base.endsWith("/src/page.ts")) return null;
      if (!query) { learned.set(base, ["shared"]); return null; }
      const names = learned.get(base);
      if (!names) return null;
      return { code: names.map((n) => `export const ${n} = "${n}-from-plain";`).join("\n"), map: null };
    },
  }],
};
"#,
        ),
        (
            "index.html",
            "<!doctype html><script type=\"module\" src=\"/src/page.ts\"></script>",
        ),
        (
            "src/page.ts",
            &format!("export const page = \"{marker}\";\n"),
        ),
    ]);
    // Session 1: the plain file alone, compiled and persisted.
    {
        let server = crate::serve(dev(&app)).await;
        assert!(server.text("/src/page.ts").await.contains(marker));
    }
    wait_for_entries(marker, 1).await;
    // Session 2: the plain file hits; the variant has never been compiled.
    let variant = {
        let server = crate::serve(dev(&app)).await;
        assert!(server.text("/src/page.ts").await.contains(marker));
        server.text("/src/page.ts?shared=1").await
    };
    assert!(
        variant.contains("shared-from-plain"),
        "the variant compiled after a plain-file hit: {variant}"
    );
    // Session 3: both hit, and the variant is the same module.
    let server = crate::serve(dev(&app)).await;
    assert!(server.text("/src/page.ts").await.contains(marker));
    assert_eq!(server.text("/src/page.ts?shared=1").await, variant);
}

// A checkout that first booted without the store (or on an older tool)
// holds a manifest stamped with that session's own dep version. Once the
// store is on, the version is the inputs' alone, so its modules key with
// every other checkout's, and the ledger vouches for the bytes as it would
// for a commit.
#[tokio::test(flavor = "multi_thread")]
async fn a_checkout_that_booted_without_the_store_mints_the_shared_dep_urls_once_it_is_on() {
    let marker = "dep-urls-late-store";
    let same = "export const dep = 1;\n";
    let (a, b) = (dep_app(marker, same), dep_app(marker, same));
    let without = {
        let server = crate::serve(a.dev()).await;
        committed_dep_urls(&server, &a).await
    };
    let urls_a = {
        let server = crate::serve(dev(&a)).await;
        committed_dep_urls(&server, &a).await
    };
    let urls_b = {
        let server = crate::serve(dev(&b)).await;
        committed_dep_urls(&server, &b).await
    };
    assert_ne!(without, urls_a, "the no-store session's version was kept");
    assert_eq!(
        urls_a, urls_b,
        "the late-store checkout keys apart from a fresh one"
    );
    // And the version it now serves is the one its next session starts from.
    let server = crate::serve(dev(&a)).await;
    assert_eq!(committed_dep_urls(&server, &a).await, urls_a);
}

// A plugin hands the optimizer absolute entries (TanStack Start's client
// entry under the app root): two checkouts must still mint one dep version.
#[tokio::test(flavor = "multi_thread")]
async fn absolute_optimizer_entries_keep_dep_urls_shared_across_checkouts() {
    let marker = "dep-urls-abs-entries";
    let with_entries = |app: &App| {
        std::fs::write(
            app.root.join("vite.config.mjs"),
            "import { fileURLToPath } from \"node:url\";\nexport default { optimizeDeps: { entries: [fileURLToPath(new URL(\"./src/main.ts\", import.meta.url))] } };\n",
        )
        .unwrap();
    };
    let (a, b) = (
        dep_app(marker, "export const dep = 1;\n"),
        dep_app(marker, "export const dep = 1;\n"),
    );
    with_entries(&a);
    with_entries(&b);
    let urls_a = {
        let server = crate::serve(dev(&a)).await;
        committed_dep_urls(&server, &a).await
    };
    let server = crate::serve(dev(&b)).await;
    assert_eq!(committed_dep_urls(&server, &b).await, urls_a);
}
