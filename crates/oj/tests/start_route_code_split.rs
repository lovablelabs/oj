// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Route code splitting, as TanStack Start does it under Vite: its router
//! plugin runs the code splitter in each environment (client and server), so
//! a route file keeps its options and imports its component lazily from
//! `route.tsx?tsr-split=component`, compiled out of the same file. A route
//! with `ssr: false` whose component imports a browser-only library (one
//! touching `window` as it loads) never loads that library on the server:
//! every page renders in dev and from the build, the route's page renders in
//! the browser, and the build gives the route its own chunk on both sides.
//! Before, the route tree imported the component with its route, so the
//! server evaluated the library and every page answered 500.
//!
//! The app is the Start fixture (see `start_app`) moved to file-based
//! routing. The browser half skips without Chrome, unless
//! `OJ_REQUIRE_BROWSER` is set.

#[path = "../../oj_server/tests/dev/browser.rs"]
#[allow(dead_code)]
mod browser;
#[allow(dead_code)]
mod start_app;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use browser::Page;
use start_app::{app, build, Server};

const ROOT: &str = r#"import { createRootRoute, HeadContent, Outlet, Scripts } from "@tanstack/react-router";
import { useEffect } from "react";

export const Route = createRootRoute({
  head: () => ({ meta: [{ title: "split routes" }] }),
  component: RootComponent,
});

function RootComponent() {
  useEffect(() => {
    (self as { __ojHydrated?: boolean }).__ojHydrated = true;
  }, []);
  return (
    <html lang="en">
      <head>
        <HeadContent />
      </head>
      <body>
        <Outlet />
        <Scripts />
      </body>
    </html>
  );
}
"#;

const INDEX: &str = r#"import { createFileRoute } from "@tanstack/react-router";
import { HomeCard } from "../lib/home-card";

export const Route = createFileRoute("/")({
  component: () => (
    <main>
      <p id="home">home page</p>
      <HomeCard />
    </main>
  ),
});
"#;

/// A component module only the home route's component imports.
const HOME_CARD: &str = r#"export function HomeCard() {
  return <p id="card">card text</p>;
}
"#;

const MAP: &str = r#"import { createFileRoute } from "@tanstack/react-router";
import { mapLabel } from "../lib/browser-map";

export const Route = createFileRoute("/map")({
  ssr: false,
  component: MapPage,
});

function MapPage() {
  return <p id="map">{mapLabel()}</p>;
}
"#;

/// A browser-only library: it reads `window` as it loads.
const BROWSER_MAP: &str = r#"const agent = window.navigator.userAgent;

export const mapLabel = () => (agent ? "browser-map-loaded" : "no agent");
"#;

/// A route whose component and loader share a binding: the splitter moves it
/// to a module both import (`route.tsx?tsr-shared=1`).
const SHARED: &str = r#"import { createFileRoute } from "@tanstack/react-router";

const greeting = "shared-greeting";

export const Route = createFileRoute("/shared")({
  loader: () => greeting.length,
  component: SharedPage,
});

function SharedPage() {
  return <p id="shared">{greeting}</p>;
}
"#;

/// A route whose server handler and component share a helper: the splitter
/// counts the handler's use before it deletes the handler on the client.
const BOTH: &str = r#"import { createFileRoute } from "@tanstack/react-router";

const helper = () => "helper-for-both";

export const Route = createFileRoute("/both")({
  server: {
    handlers: {
      POST: async () => new Response(helper()),
    },
  },
  component: () => <p id="both">{helper()}</p>,
});
"#;

const ROUTER: &str = r#"import { createRouter } from "@tanstack/react-router";
import { routeTree } from "./routeTree.gen";

export function getRouter() {
  return createRouter({ routeTree });
}
"#;

fn split_app(name: &str) -> Option<start_app::App> {
    let app = app(name)?;
    let root = &app.0;
    let routes = root.join("src/routes");
    std::fs::remove_dir_all(&routes).unwrap();
    std::fs::create_dir_all(&routes).unwrap();
    std::fs::create_dir_all(root.join("src/lib")).unwrap();
    std::fs::write(routes.join("__root.tsx"), ROOT).unwrap();
    std::fs::write(routes.join("index.tsx"), INDEX).unwrap();
    std::fs::write(routes.join("map.tsx"), MAP).unwrap();
    std::fs::write(routes.join("shared.tsx"), SHARED).unwrap();
    std::fs::write(routes.join("both.tsx"), BOTH).unwrap();
    std::fs::write(root.join("src/lib/browser-map.ts"), BROWSER_MAP).unwrap();
    std::fs::write(root.join("src/lib/home-card.tsx"), HOME_CARD).unwrap();
    std::fs::write(root.join("src/routeTree.ts"), "export {};\n").unwrap();
    std::fs::write(root.join("src/router.tsx"), ROUTER).unwrap();
    Some(app)
}

/// Under `addExtensions: ".js"` the generated tree imports a route file as
/// `./routes/map.js`; the splitter still knows the file for a route, so the
/// map page's browser-only component stays out of the server's render and
/// the home page renders.
#[test]
fn routes_split_under_a_string_add_extensions() {
    let Some(app) = split_app("route-split-add-extensions") else {
        return;
    };
    let root = &app.0;
    let config_file = root.join("vite.config.ts");
    let config = std::fs::read_to_string(&config_file).unwrap();
    let call = "tanstackStart({ server: { entry: \"ssr-entry\" } }),";
    assert!(
        config.contains(call),
        "the fixture's config changed shape:\n{config}"
    );
    std::fs::write(
        &config_file,
        config.replace(
            call,
            "tanstackStart({ server: { entry: \"ssr-entry\" }, router: { addExtensions: \".js\" } }),",
        ),
    )
    .unwrap();
    let dev = Server::oj_dev(root);
    assert_pages_render(&dev);
    let tree = std::fs::read_to_string(root.join("src/routeTree.gen.ts")).unwrap();
    assert!(
        tree.contains("from './routes/map.js'"),
        "the tree does not import the route with the configured extension:\n{tree}"
    );
}

/// The pages render on the server, the map page without its component.
fn assert_pages_render(server: &Server) {
    let (status, body) = server.request("GET", "/", &[]);
    assert!(
        status == 200 && body.contains("home page"),
        "the home page answered {status} {body:?}\n{}",
        server.output()
    );
    let (status, body) = server.request("GET", "/map", &[]);
    assert_eq!(status, 200, "the map page {body:?}\n{}", server.output());
    assert!(
        !server.output().contains("window is not defined"),
        "the server loaded the browser-only library\n{}",
        server.output()
    );
}

/// The map page renders its component in the browser.
async fn assert_map_renders_in_the_browser(server: &Server) {
    let page = Page::open(&server.url("/map")).await;
    let rendered = page
        .poll(
            r##"document.querySelector("#map")?.textContent === "browser-map-loaded""##,
            Duration::from_secs(30),
        )
        .await;
    let errors = page.errors();
    page.close().await;
    assert!(
        rendered,
        "the map page did not render: {errors:?}\n{}",
        server.output()
    );
}

/// The files under `dir` (recursively) whose text holds `needle`.
fn files_holding(dir: &Path, needle: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            out.extend(files_holding(&path, needle));
        } else if std::fs::read_to_string(&path).is_ok_and(|s| s.contains(needle)) {
            out.push(path.file_name().unwrap().to_string_lossy().into_owned());
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_only_route_component_stays_off_the_server_in_dev() {
    let Some(app) = split_app("route-split-dev") else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    assert_pages_render(&dev);
    if browser::skip() {
        return;
    }
    assert_map_renders_in_the_browser(&dev).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_route_component_gets_its_own_chunk_in_the_build() {
    let Some(app) = split_app("route-split-build") else {
        return;
    };
    let root = &app.0;
    build(root);
    // Vite's build names the chunk after the route file (`map-<hash>.js`).
    let client = files_holding(&root.join("dist/client"), "browser-map-loaded");
    assert!(
        client.len() == 1 && client[0].starts_with("map-"),
        "the client's map component: {client:?}"
    );
    let server = files_holding(&root.join("dist/chunks"), "browser-map-loaded");
    assert!(
        server.len() == 1 && server[0].starts_with("map-"),
        "the server's map component: {server:?}"
    );
    let served = Server::node_server(root);
    assert_pages_render(&served);
    if browser::skip() {
        return;
    }
    assert_map_renders_in_the_browser(&served).await;
}

/// The chunks (by name, hash and extension off) under `dir` holding `needle`,
/// the client entry's as `entry`: oj names it `client`, Vite's build `index`
/// (that naming is not the splitter's).
fn chunk_names(dir: &Path, needle: &str, entry: &str) -> BTreeSet<String> {
    files_holding(dir, needle)
        .into_iter()
        .map(|file| {
            let stem = file.split('.').next().unwrap_or(&file).to_string();
            // A hash may hold `-` itself; these chunk names never do.
            let name = match stem.split_once('-') {
                Some((name, _hash)) => name.to_string(),
                None => stem,
            };
            if name == entry {
                "entry".to_string()
            } else {
                name
            }
        })
        .collect()
}

/// Each route's own code lands in the chunks Vite's build puts it in, on the
/// client and on the server: the split-off component in a chunk named after
/// its route, what it shares with the route's loader beside it, the route
/// tree's code in the entry's.
#[test]
fn routes_split_into_the_chunks_vites_build_makes() {
    let Some(oj_app) = split_app("route-split-oj") else {
        return;
    };
    let Some(vite_app) = split_app("route-split-vite") else {
        return;
    };
    build(&oj_app.0);
    let vite = Command::new("node")
        .arg(vite_app.0.join("node_modules/vite/bin/vite.js"))
        .arg("build")
        .current_dir(&vite_app.0)
        .output()
        .unwrap();
    assert!(
        vite.status.success(),
        "vite build failed:\n{}{}",
        String::from_utf8_lossy(&vite.stdout),
        String::from_utf8_lossy(&vite.stderr)
    );
    for needle in [
        "browser-map-loaded",
        "shared-greeting",
        "helper-for-both",
        "home page",
    ] {
        let oj_client = chunk_names(&oj_app.0.join("dist/client"), needle, "index");
        let vite_client = chunk_names(&vite_app.0.join("dist/client"), needle, "index");
        assert!(
            !vite_client.is_empty(),
            "{needle}: Vite's client holds it nowhere"
        );
        assert_eq!(
            oj_client, vite_client,
            "{needle}: client chunks, oj vs Vite"
        );
        let oj_server = chunk_names(&oj_app.0.join("dist/chunks"), needle, "");
        let vite_server = chunk_names(&vite_app.0.join("dist/server/assets"), needle, "");
        assert!(
            !vite_server.is_empty(),
            "{needle}: Vite's server holds it nowhere"
        );
        assert_eq!(
            oj_server, vite_server,
            "{needle}: server chunks, oj vs Vite"
        );
    }
}

/// Polls `server`'s page `path` until its server render holds `needle`.
fn server_renders(server: &Server, path: &str, needle: &str) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (status, body) = server.request("GET", path, &[]);
        if status == 200 && body.contains(needle) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// An edit to a route reaches the open page, and the server's render, split
/// as under Vite, has it too. Vite's module graph files a route's split
/// component and shared bindings under the route file (`fileToModulesMap`),
/// so an edit to the file updates `route.tsx?tsr-split=component` and
/// `?tsr-shared=1` with the route. Before, the split modules kept their first
/// code, the page hydrated the old text over the new render, and the stale
/// bundle came back from the cache on the next start.
///
/// A component the split component imports hot-updates in place, as under
/// Vite; a route file's own edit reloads the page in oj (it was so before
/// routes were split).
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_to_a_split_route_reaches_the_open_page_in_dev() {
    let Some(app) = split_app("route-split-edit") else {
        return;
    };
    if browser::skip() {
        return;
    }
    let root = &app.0;
    let dev = Server::oj_dev(root);
    // (page, file, selector, text before, text after, hot-updates)
    for (path, file, selector, before, after, hot) in [
        (
            "/",
            "src/routes/index.tsx",
            "#home",
            "home page",
            "home page edited",
            false,
        ),
        (
            "/",
            "src/lib/home-card.tsx",
            "#card",
            "card text",
            "card text edited",
            true,
        ),
        (
            "/shared",
            "src/routes/shared.tsx",
            "#shared",
            "shared-greeting",
            "shared-greeting-edited",
            false,
        ),
    ] {
        let page = Page::open(&dev.url(path)).await;
        // Hydrated, so the page's hot client is there for the edit.
        let shown = format!(
            r##"self.__ojHydrated === true && document.querySelector("{selector}")?.textContent === "{before}""##
        );
        assert!(
            page.poll(&shown, Duration::from_secs(30)).await,
            "{path} did not render: {:?}\n{}",
            page.errors(),
            dev.output()
        );
        let _: bool = page.eval("(self.__ojSameDocument = true)").await;
        let edited_file = root.join(file);
        let source = std::fs::read_to_string(&edited_file).unwrap();
        std::fs::write(&edited_file, source.replace(before, after)).unwrap();
        let edited =
            format!(r##"document.querySelector("{selector}")?.textContent === "{after}""##);
        let updated = page.poll(&edited, Duration::from_secs(30)).await;
        let same_document: bool = page.eval("self.__ojSameDocument === true").await;
        let errors = page.errors();
        page.close().await;
        assert!(
            updated,
            "{file}: the page kept the old text: {errors:?}\n{}",
            dev.output()
        );
        if hot {
            assert!(
                same_document,
                "{file}: the edit reloaded the page instead of updating it\n{}",
                dev.output()
            );
        }
        assert_eq!(errors, Vec::<String>::new(), "{file}: page errors");
        assert!(
            server_renders(&dev, path, after),
            "{file}: the server render kept the old text\n{}",
            dev.output()
        );
    }
    drop(dev);

    // A restart serves the edited bundle from the cache, not the first one.
    let dev = Server::oj_dev(root);
    let page = Page::open(&dev.url("/")).await;
    let edited = page
        .poll(
            r##"document.querySelector("#home")?.textContent === "home page edited""##,
            Duration::from_secs(30),
        )
        .await;
    let errors = page.errors();
    page.close().await;
    assert!(edited, "the restarted page: {errors:?}\n{}", dev.output());
    assert_eq!(errors, Vec::<String>::new(), "the restarted page's errors");
}

/// A route created while the dev server runs is split as soon as the route
/// tree imports it, as under Vite, where the generator lists the route
/// before the tree it writes can import it: a client-only route importing a
/// browser-only library leaves every page rendering.
#[tokio::test(flavor = "multi_thread")]
async fn a_route_added_in_dev_is_split_before_the_server_loads_it() {
    let Some(app) = split_app("route-split-added") else {
        return;
    };
    let root = &app.0;
    let dev = Server::oj_dev(root);
    assert_pages_render(&dev);
    std::fs::write(
        root.join("src/routes/atlas.tsx"),
        MAP.replace("\"/map\"", "\"/atlas\"")
            .replace("id=\"map\"", "id=\"atlas\""),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let tree = root.join("src/routeTree.gen.ts");
    while !std::fs::read_to_string(&tree).is_ok_and(|t| t.contains("/atlas")) {
        assert!(
            std::time::Instant::now() < deadline,
            "the route tree never took /atlas"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // The dev server takes the new tree in a moment after it is written.
    assert!(
        server_renders(&dev, "/atlas", "<html"),
        "the added route never answered\n{}",
        dev.output()
    );
    assert_pages_render(&dev);
    if browser::skip() {
        return;
    }
    let page = Page::open(&dev.url("/atlas")).await;
    let rendered = page
        .poll(
            r##"document.querySelector("#atlas")?.textContent === "browser-map-loaded""##,
            Duration::from_secs(30),
        )
        .await;
    let errors = page.errors();
    page.close().await;
    assert!(
        rendered,
        "the added route did not render: {errors:?}\n{}",
        dev.output()
    );
}
