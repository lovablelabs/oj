// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A pnpm install with `enableGlobalVirtualStore`: every third-party package
//! in `node_modules` is a symlink out of the repository into
//! `<store>/v11/links/@/<name>/<version>/<hash>/node_modules/<name>`, and a
//! package's own dependencies are symlinks beside it in that `node_modules`,
//! never hoisted into the app's. A workspace package stays a symlink into
//! the repository, with its own `node_modules` of store links. So a dep's
//! real path lies outside every root oj knows, its imports resolve only by
//! walking from that real path, and a workspace package's source reaches the
//! page through two symlinks. The layout is built by hand here, as pnpm
//! lays it out, so the test needs no pnpm.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use regex::Regex;

use crate::browser::{self, Page};
use crate::{require_fixture, App};

const INDEX: &str = r#"<!doctype html><html><head><title>t</title></head><body><div id="root"></div><script type="module" src="/src/main.tsx"></script></body></html>"#;

const MAIN: &str = r#"import { createElement } from "react";
import { createRoot } from "react-dom/client";
import { label, version } from "@ws/ui";
import { star } from "@ws/ui/icons/star";
import "@ws/ui/style.css";
import { kit } from "@store/kit";
import "@store/kit/style.css";

createRoot(document.getElementById("root")!).render(
  createElement("p", { className: label(true) }, version, star, kit),
);
document.title = `${version} ${star} ${kit}`;
"#;

fn ui_source(version: &str) -> String {
    format!(
        "import clsx from \"clsx\";\nexport const label = (on: boolean): string => clsx(\"ui\", {{ on }});\nexport const version = \"{version}\";\n"
    )
}

/// The store's directory for `name@version`: pnpm's
/// `links/@/<name>/<version>/<hash>/node_modules/<name>`.
fn store_entry(store: &Path, name: &str, version: &str) -> PathBuf {
    let hash = blake3::hash(format!("{name}@{version}").as_bytes()).to_hex();
    store
        .join("v11/links/@")
        .join(name)
        .join(version)
        .join(hash.as_str())
        .join("node_modules")
        .join(name)
}

/// A relative symlink at `link` to `target`, as pnpm writes them.
fn link(link: &Path, target: &Path) {
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    let rel = pathdiff::diff_paths(target, link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(rel, link).unwrap();
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}

/// The `node_modules` a store entry sits in (two levels up for a scoped
/// name).
fn node_modules_of(pkg: &Path) -> &Path {
    pkg.ancestors()
        .find(|a| a.ends_with("node_modules"))
        .unwrap()
}

/// The store's dependency links beside `pkg`, in its `node_modules`.
fn store_deps(pkg: &Path, deps: &[&Path]) {
    for dep in deps {
        let name = dep.strip_prefix(node_modules_of(dep)).unwrap();
        link(&node_modules_of(pkg).join(name), dep);
    }
}

/// The installed store package `name`, copied from the start-app fixture.
fn installed(store: &Path, name: &str) -> PathBuf {
    let src = crate::fixture(name).unwrap();
    let version = serde_json::from_str::<serde_json::Value>(
        &std::fs::read_to_string(src.join("package.json")).unwrap(),
    )
    .unwrap()["version"]
        .as_str()
        .unwrap()
        .to_string();
    let dst = store_entry(store, name, &version);
    copy_dir(&src, &dst);
    dst
}

struct Mono {
    ws: PathBuf,
    store: PathBuf,
}

/// The workspace and the store beside it (outside the workspace, as pnpm's
/// global store lives under the home directory).
fn build() -> Mono {
    let app = App::new(&[
        ("package.json", r#"{"name":"mono","private":true}"#),
        (
            "pnpm-workspace.yaml",
            "packages:\n  - web\n  - packages/*\nenableGlobalVirtualStore: true\n",
        ),
        ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        ("node_modules/.pnpm/lock.yaml", "lockfileVersion: '9.0'\n"),
        (
            "packages/ui/package.json",
            r#"{"name":"@ws/ui","version":"1.0.0","type":"module","exports":{".":"./src/index.ts","./icons/*":"./src/icons/*.ts","./style.css":"./src/style.css"},"dependencies":{"clsx":"^2.1.1"}}"#,
        ),
        (
            "packages/ui/src/icons/star.ts",
            "export const star = \"star-icon\";\n",
        ),
        (
            "packages/ui/src/style.css",
            ".ui { color: rgb(1, 2, 3); }\n",
        ),
        (
            "web/package.json",
            r#"{"name":"web","private":true,"type":"module","dependencies":{"@store/kit":"1.0.0","@ws/ui":"workspace:*","react":"^19.2.8","react-dom":"^19.2.8"}}"#,
        ),
        ("web/index.html", INDEX),
        ("web/src/main.tsx", MAIN),
    ]);
    let ws = app.root.clone();
    std::fs::write(ws.join("packages/ui/src/index.ts"), ui_source("ui-v1")).unwrap();
    let store = ws.with_file_name(format!(
        "{}-store",
        ws.file_name().unwrap().to_string_lossy()
    ));
    let _ = std::fs::remove_dir_all(&store);

    let react = installed(&store, "react");
    let react_dom = installed(&store, "react-dom");
    let scheduler = installed(&store, "scheduler");
    let clsx = installed(&store, "clsx");
    store_deps(&react_dom, &[&react, &scheduler]);

    // A package of the store with a CommonJS dependency of its own, a
    // stylesheet export and an asset the sheet refers to.
    let kit = store_entry(&store, "@store/kit", "1.0.0");
    write(
        &kit,
        &[
            (
                "package.json",
                r#"{"name":"@store/kit","version":"1.0.0","type":"module","exports":{".":"./index.js","./style.css":"./style.css"},"dependencies":{"kit-dep":"1.0.0"}}"#,
            ),
            (
                "index.js",
                "import { dep } from \"kit-dep\";\nexport const kit = \"kit:\" + dep;\n",
            ),
            ("style.css", ".kit { background: url(./mark.svg); }\n"),
        ],
    );
    // Past the inline limit, so the sheet refers to it by url.
    std::fs::write(
        kit.join("mark.svg"),
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><!--{}--></svg>\n",
            "mark ".repeat(1024)
        ),
    )
    .unwrap();
    let kit_dep = store_entry(&store, "kit-dep", "1.0.0");
    write(
        &kit_dep,
        &[
            (
                "package.json",
                r#"{"name":"kit-dep","version":"1.0.0","main":"index.js"}"#,
            ),
            ("index.js", "module.exports = { dep: \"dep\" };\n"),
        ],
    );
    store_deps(&kit, &[&kit_dep]);

    let nm = ws.join("web/node_modules");
    link(&nm.join("react"), &react);
    link(&nm.join("react-dom"), &react_dom);
    link(&nm.join("@store/kit"), &kit);
    link(&nm.join("@ws/ui"), &ws.join("packages/ui"));
    link(&ws.join("packages/ui/node_modules/clsx"), &clsx);
    Mono { ws, store }
}

async fn serve(mono: &Mono) -> crate::Server {
    let app = App {
        root: mono.ws.clone(),
    };
    let mut dev = app.dev();
    dev.root = mono.ws.join("web");
    crate::serve(dev).await
}

/// The urls the imports of the module at `url` were rewritten to, once
/// every dep named in `settled` comes from the pre-bundle.
async fn imports_of(server: &crate::Server, url: &str, settled: &[&str]) -> Vec<String> {
    let import = Regex::new(r#"import\s+(?:[^"';]*?\s+from\s+)?"([^"]+)""#).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let text = server.text(url).await;
        let urls: Vec<String> = import
            .captures_iter(&text)
            .map(|c| c[1].to_string())
            .collect();
        let ready = settled.iter().all(|needle| {
            urls.iter()
                .any(|u| u.contains(needle) && u.starts_with("/@oj-deps/"))
        });
        if ready {
            return urls;
        }
        assert!(
            Instant::now() < deadline,
            "{settled:?} never served from /@oj-deps:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn url_for<'a>(urls: &'a [String], needle: &str) -> &'a str {
    urls.iter()
        .map(|u| u.as_str())
        .find(|u| u.contains(needle))
        .unwrap_or_else(|| panic!("no import url for {needle} in {urls:?}"))
}

fn bare_imports(text: &str) -> Vec<String> {
    let import = Regex::new(r#"(?:from|import)\s*"([^"./@][^"]*)""#).unwrap();
    import
        .captures_iter(text)
        .map(|c| c[1].to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn store_deps_are_pre_bundled_and_find_their_own_deps_in_the_store() {
    require_fixture!("react", "react-dom", "scheduler", "clsx");
    let mono = build();
    let server = serve(&mono).await;
    let ws = std::fs::canonicalize(&mono.ws).unwrap();
    let store = std::fs::canonicalize(&mono.store).unwrap();

    // Real paths under node_modules: pre-bundled, as Vite's isInNodeModules
    // says of them, wherever the symlink leads.
    let urls = imports_of(
        &server,
        "/src/main.tsx",
        // Bundle names are the dep ids flattened.
        &["react__", "react-dom_client", "store_kit"],
    )
    .await;
    let react_dom = url_for(&urls, "react-dom_client");
    let bundle = server.text(react_dom).await;
    assert!(
        bare_imports(&bundle).is_empty(),
        "react-dom's bundle still imports by bare name (its deps live only beside it in the store): {:?}",
        bare_imports(&bundle)
    );
    let kit = server.text(url_for(&urls, "store_kit")).await;
    assert!(
        kit.contains("kit:") && !bare_imports(&kit).iter().any(|s| s == "kit-dep"),
        "the store package's CommonJS dep was not bundled with it:\n{kit}"
    );

    // The workspace package: a symlink into the repository, outside the
    // root, served from its real path and never pre-bundled.
    let ui = url_for(&urls, "packages/ui/src/index.ts");
    assert!(
        ui.starts_with("/@fs/")
            && ui.contains(&format!("{}/packages/ui/src/index.ts", ws.display())),
        "workspace package url: {ui}"
    );
    let star = url_for(&urls, "icons/star");
    assert!(
        star.ends_with("/packages/ui/src/icons/star.ts"),
        "the wildcard export `./icons/*` resolved to {star}"
    );
    assert!(server.text(star).await.contains("star-icon"));
    // Its own dep comes from the store through its own node_modules, and is
    // pre-bundled like the app's.
    let ui_urls = imports_of(&server, ui, &["clsx"]).await;
    assert!(server
        .text(url_for(&ui_urls, "clsx"))
        .await
        .contains("clsx"));

    // Stylesheets and the asset of a store package: outside every root, yet
    // allowed, as the import reached them.
    let ui_css = url_for(&urls, "packages/ui/src/style.css");
    let ui_sheet = server
        .text(&format!("{}?direct", ui_css.split('?').next().unwrap()))
        .await;
    assert!(
        ui_sheet.contains(".ui") && ui_sheet.contains("color:"),
        "the workspace sheet:\n{ui_sheet}"
    );
    let kit_css = urls
        .iter()
        .map(|u| u.as_str())
        .find(|u| u.contains("style.css") && u.contains(&store.display().to_string()))
        .unwrap_or_else(|| panic!("no store stylesheet url among {urls:?}"));
    let sheet = server
        .text(&format!("{}?direct", kit_css.split('?').next().unwrap()))
        .await;
    let mark = Regex::new(r#"url\((["']?)([^"')]+)"#)
        .unwrap()
        .captures(&sheet)
        .map(|c| c[2].to_string())
        .unwrap_or_else(|| panic!("no url() in the served sheet:\n{sheet}"));
    assert!(
        mark.starts_with("/@fs/") && mark.contains(&store.display().to_string()),
        "the sheet's asset url: {mark}"
    );
    let asset = server.get(&mark).await;
    assert_eq!(
        asset.status, 200,
        "the store asset over /@fs:\n{}",
        asset.body
    );

    // The manifest: the store deps in, the workspace package out.
    let manifest_path = oj_cache::cache_root(&mono.ws.join("web")).join("deps/manifest.json");
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    let meta = manifest["metadata"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for dep in ["react", "react-dom/client", "@store/kit", "clsx"] {
        assert!(
            meta.contains_key(dep),
            "{dep} missing from the manifest: {meta:?}"
        );
    }
    assert!(
        !meta.keys().any(|k| k.starts_with("@ws/ui")),
        "the workspace package was pre-bundled: {meta:?}"
    );

    if browser::skip() {
        return;
    }
    let listening = server.listen().await;
    let page = Page::open(&format!("http://127.0.0.1:{}/", listening.addr.port())).await;
    page.wait_for(
        "document.title === 'ui-v1 star-icon kit:dep' && document.querySelector('#root p.ui.on') !== null",
        Duration::from_secs(30),
    )
    .await;
    assert!(page.errors().is_empty(), "page errors: {:?}", page.errors());
    page.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_to_a_workspace_package_reaches_the_page_through_the_links() {
    require_fixture!("react", "react-dom", "scheduler", "clsx");
    let mono = build();
    let server = serve(&mono).await;
    let urls = imports_of(&server, "/src/main.tsx", &["react"]).await;
    let ui = url_for(&urls, "packages/ui/src/index.ts").to_string();
    assert!(server.text(&ui).await.contains("ui-v1"));
    let mut rx = server.built.reload_tx.subscribe();

    // A watch added when the /@fs request was served starts delivering a
    // moment later; rewrite until it does.
    let file = mono.ws.join("packages/ui/src/index.ts");
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut frame = None;
    for n in 0.. {
        std::fs::write(&file, ui_source(&format!("ui-v2-{n}"))).unwrap();
        if let Ok(Ok(f)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            frame = Some(f);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no hot update for an edit under the workspace package"
        );
    }
    let frame = frame.unwrap();
    assert!(
        frame.contains("packages/ui/src/index.ts"),
        "the update names the workspace module: {frame}"
    );
    let served = server.text(&ui).await;
    assert!(
        served.contains("ui-v2-"),
        "stale module after the edit:\n{served}"
    );
}

/// The app's `package.json` `imports` (`#shared/*` into its own source,
/// `#ui` onto the workspace package, `#ui/*` onto its wildcard export) and
/// a tsconfig path through Vite 8's own `resolve.tsconfigPaths`,
/// extensionless, from an app whose packages are links: each lands on the
/// file, not on a link.
#[tokio::test(flavor = "multi_thread")]
async fn package_imports_and_tsconfig_paths_resolve_through_the_links() {
    require_fixture!("react", "react-dom", "scheduler", "clsx");
    let mono = build();
    let web = mono.ws.join("web");
    write(
        &web,
        &[
            (
                "package.json",
                r##"{"name":"web","private":true,"type":"module","imports":{"#shared/*":"./src/shared/*.ts","#ui":"@ws/ui","#ui/*":"@ws/ui/*"},"dependencies":{"@store/kit":"1.0.0","@ws/ui":"workspace:*","react":"^19.2.8","react-dom":"^19.2.8"}}"##,
            ),
            (
                "vite.config.mjs",
                "export default { resolve: { tsconfigPaths: true } };\n",
            ),
            (
                "tsconfig.json",
                r#"{"compilerOptions":{"baseUrl":".","paths":{"@app/*":["./src/*"]},"moduleResolution":"bundler","module":"esnext"}}"#,
            ),
            ("src/shared/greet.ts", "export const greet = \"hi\";\n"),
            (
                "src/entry.ts",
                "import { greet } from \"#shared/greet\";\nimport { version } from \"#ui\";\nimport { greet as again } from \"@app/shared/greet\";\nimport { star } from \"#ui/icons/star\";\nexport const all = [greet, version, again, star];\n",
            ),
        ],
    );
    let server = serve(&mono).await;
    let ws = std::fs::canonicalize(&mono.ws).unwrap();

    let urls = imports_of(&server, "/src/entry.ts", &[]).await;
    assert_eq!(
        urls,
        [
            "/src/shared/greet.ts".to_string(),
            format!("/@fs{}/packages/ui/src/index.ts", ws.display()),
            "/src/shared/greet.ts".to_string(),
            format!("/@fs{}/packages/ui/src/icons/star.ts", ws.display()),
        ],
        "the imports of entry.ts"
    );
    for url in &urls {
        server.text(url).await;
    }
}
