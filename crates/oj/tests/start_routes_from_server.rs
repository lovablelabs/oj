// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The plugin host's router generator takes the routes by file the dev
//! server's own route tree generation wrote (`routes-by-file.json` under the
//! Start cache) in place of a crawl of its own, and Start's code splitters
//! still split every route: the ones of a cold boot (whose generation the
//! host's generator waits for), a route created while the server runs (the
//! generator's own run, as before; the server regenerates the file with the
//! tree too), and the ones a cache warmed at another path restores (the
//! file's keys are relative to the root).
//!
//! The app is e2e/fixtures/start-config-package's (a file-routed Start app
//! whose config oj reads in Rust, so its host runs the generator's hooks
//! itself), with a second route added. Runs against that fixture's install
//! (`npm ci` there); skips without it unless `OJ_REQUIRE_FIXTURES` is set.

#[allow(dead_code)]
mod start_app;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use start_app::{Server, WAIT};

const ABOUT: &str = r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/about")({
  component: AboutPage,
});

function AboutPage() {
  return <p id="about">about-marker</p>;
}
"#;

const FRESH: &str = r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/fresh")({
  component: FreshPage,
});

function FreshPage() {
  return <p id="fresh">fresh-marker</p>;
}
"#;

fn fixture() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/start-config-package")
        .canonicalize()
        .unwrap();
    if dir.join("node_modules/vite").is_dir() {
        return Some(dir);
    }
    assert!(
        std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
        "OJ_REQUIRE_FIXTURES is set but the start-config-package fixture is not installed"
    );
    eprintln!("skipping: npm ci --prefix e2e/fixtures/start-config-package");
    None
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn write(root: &Path, rel: &str, source: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, source).unwrap();
}

/// A private copy of the fixture (its node_modules linked in) with the about
/// route added: three routes with the root one.
fn app(name: &str) -> Option<start_app::App> {
    let fixture = fixture()?;
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("oj-start-routes-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    for file in [
        "package.json",
        "tsconfig.json",
        "vite.config.ts",
        ".env",
        ".env.development",
    ] {
        std::fs::copy(fixture.join(file), root.join(file)).unwrap();
    }
    copy_dir(&fixture.join("src"), &root.join("src"));
    copy_dir(&fixture.join("public"), &root.join("public"));
    std::os::unix::fs::symlink(fixture.join("node_modules"), root.join("node_modules")).unwrap();
    write(&root, "src/routes/about.tsx", ABOUT);
    Some(start_app::App(root))
}

/// The names of the client bundle's chunks, as the dev server lists them.
fn chunk_names(root: &Path) -> Vec<String> {
    let index = std::fs::read_to_string(root.join(".oj-cache/v1/start/client-chunks.json"))
        .expect("client-chunks.json");
    let index: serde_json::Value = serde_json::from_str(&index).unwrap();
    index["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap().to_string())
        .collect()
}

/// A route's split chunk (its component, lazily imported) is in the client
/// bundle: the code splitter knew the route.
fn split_chunk(root: &Path, route: &str) -> bool {
    chunk_names(root)
        .iter()
        .any(|n| n.starts_with(&format!("{route}-")))
}

/// `split_chunk`, within `WAIT` (the bundle lands after the page).
fn eventually_split(dev: &Server, root: &Path, route: &str) {
    let deadline = Instant::now() + WAIT;
    while !split_chunk(root, route) {
        assert!(
            Instant::now() < deadline,
            "the {route} route has no split chunk: {:?}\n{}",
            chunk_names(root),
            dev.output()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The routes-by-file entries the server wrote for `root`.
fn routes_by_file(root: &Path) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(root.join(".oj-cache/v1/start/routes-by-file.json"))
        .expect("routes-by-file.json");
    serde_json::from_str(&text).unwrap()
}

/// A dev server on `root`, with the phase lines on, after its first page:
/// one whose host ran the generator's hooks itself (the test's premise) and
/// took the server's three routes.
fn served(root: &Path) -> Server {
    let dev = Server::oj_dev_with(root, &[("DEBUG", "oj:boot")]);
    let (status, html) = dev.request("GET", "/", &[]);
    assert_eq!(status, 200, "the page\n{}", dev.output());
    assert!(html.contains("start config package fixture"), "{html}");
    assert!(
        dev.output().contains("vite-extract static"),
        "the premise: the config read in Rust, the hooks run by the host\n{}",
        dev.output()
    );
    assert!(
        dev.logs("router generator: 3 route(s) from the dev server"),
        "the host's generator did not take the server's routes\n{}",
        dev.output()
    );
    assert!(
        dev.logs("route files loading ahead (3)"),
        "the route files were not loaded ahead of the render\n{}",
        dev.output()
    );
    dev
}

/// The dev server's answer for `path`, once it holds `marker`, within `WAIT`.
fn eventually(dev: &Server, path: &str, marker: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        let (status, body) = dev.request("GET", path, &[]);
        if status == 200 && body.contains(marker) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{path} never served {marker} (last: {status})\n{}",
            dev.output()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn the_host_takes_the_servers_routes_and_a_route_created_later_is_split_too() {
    let Some(app) = app("cold") else {
        return;
    };
    let root = &app.0;
    // A cold boot: the generation runs beside the host's init, which waits
    // for it.
    let dev = served(root);
    let entries = routes_by_file(root);
    assert!(
        entries.contains(&("src/routes/about.tsx".to_string(), "/about".to_string()))
            && entries.iter().all(|(file, _)| !file.starts_with('/')),
        "the routes by file, relative to the root: {entries:?}"
    );
    eventually_split(&dev, root, "about");

    // A route created while the server runs: the generator's own run knows
    // it by the time its module is transformed, the server regenerates the
    // tree and the file, and the page renders.
    write(root, "src/routes/fresh.tsx", FRESH);
    eventually(&dev, "/fresh", "fresh-marker");
    eventually_split(&dev, root, "fresh");
    assert!(
        routes_by_file(root).contains(&("src/routes/fresh.tsx".to_string(), "/fresh".to_string())),
        "the routes by file were not regenerated: {:?}",
        routes_by_file(root)
    );
}

#[test]
fn a_cache_warmed_at_one_path_gives_the_host_the_routes_at_another() {
    let Some(app) = app("warm") else {
        return;
    };
    drop(served(&app.0));
    let moved = app.moved_copy("routes-from-server-moved");
    let root = &moved.0;
    let dev = served(root);
    assert!(
        dev.output().contains("route tree restored from cache"),
        "the moved copy generated its tree again\n{}",
        dev.output()
    );
    let (status, html) = dev.request("GET", "/about", &[]);
    assert_eq!(status, 200, "{}", dev.output());
    assert!(html.contains("about-marker"), "{html}");
    eventually_split(&dev, root, "about");
}
