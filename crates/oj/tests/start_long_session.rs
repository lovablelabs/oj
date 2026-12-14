// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A long editing session's memory, as a table: the dev server over a
//! hundred-route app of the config package fixture, with no page open, a
//! route file rewritten in place `OJ_LONG_SESSION_EDITS` times (200 by
//! default; the files in turn, or one file under `OJ_LONG_SESSION_ONE_FILE`),
//! each edit confirmed by a render of its page, and the server's resident
//! set (`/proc/<pid>/status`: VmRSS, RssAnon, RssFile, in kB) sampled every
//! twenty edits. Ignored by default: the numbers depend on the allocator
//! (glibc keeps an arena per thread, so a many-core machine holds more
//! freed memory; `MALLOC_ARENA_MAX=2` shows how much), the build profile
//! and the machine, so none is asserted. The run is for a comparison at
//! hand: `cargo test -p oj --test start_long_session -- --ignored --nocapture`.

#[allow(dead_code)]
mod start_app;

use std::path::Path;
use std::time::{Duration, Instant};

use start_app::{config_package_app, Server, WAIT};

const ROUTES: usize = 100;

/// Route `i` of the app, under `/g<i/10>/p<i>`, showing its version.
fn route(i: usize, version: usize) -> String {
    let group = (i - 1) / 10;
    format!(
        concat!(
            "import {{ createFileRoute }} from \"@tanstack/react-router\";\n",
            "import {{ shared }} from \"../../lib/shared\";\n\n",
            "export const Route = createFileRoute(\"/g{group}/p{i}\")({{\n",
            "  loader: async () => ({{ n: {i} }}),\n",
            "  component: Page,\n",
            "}});\n\n",
            "function Page() {{\n",
            "  const d = Route.useLoaderData();\n",
            "  return <main id=\"marker\">p{i}-v{version} {{d.n}} {{shared()}}</main>;\n",
            "}}\n"
        ),
        group = group,
        i = i,
        version = version
    )
}

fn route_file(root: &Path, i: usize) -> std::path::PathBuf {
    root.join(format!("src/routes/g{}/p{i}.tsx", (i - 1) / 10))
}

/// VmRSS, RssAnon and RssFile of `pid` in kB, or zeros where `/proc` has
/// no such status.
fn resident(pid: u32) -> (u64, u64, u64) {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|kb| kb.parse().ok())
            .unwrap_or(0)
    };
    (field("VmRSS:"), field("RssAnon:"), field("RssFile:"))
}

#[test]
#[ignore = "prints a memory table for a long session; nothing to assert across machines"]
fn a_long_session_of_route_edits_without_a_page() {
    let Some(root) = config_package_app("long-session") else {
        return;
    };
    std::fs::create_dir_all(root.join("src/lib")).unwrap();
    std::fs::write(
        root.join("src/lib/shared.ts"),
        "export const shared = () => \"shared-v0\";\n",
    )
    .unwrap();
    for i in 1..=ROUTES {
        let file = route_file(&root, i);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, route(i, 0)).unwrap();
    }
    let edits: usize = std::env::var("OJ_LONG_SESSION_EDITS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(200);
    let one_file = std::env::var_os("OJ_LONG_SESSION_ONE_FILE").is_some();
    let server = Server::oj_dev(&root);
    let (status, html) = server.request("GET", "/g3/p35", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    std::thread::sleep(Duration::from_secs(2));
    let mut versions = vec![0usize; ROUTES + 1];
    let sample = |edit: &str, latency: &str| {
        let (rss, anon, file) = resident(server.pid());
        println!("{edit:>5} {rss:>9} {anon:>9} {file:>9} {latency:>8}");
    };
    println!(
        "{:>5} {:>9} {:>9} {:>9} {:>8}",
        "edit", "VmRSS", "RssAnon", "RssFile", "ms"
    );
    sample("0", "boot");
    for k in 1..=edits {
        let i = if one_file { 35 } else { k % ROUTES + 1 };
        versions[i] += 1;
        let marker = format!("p{i}-v{} ", versions[i]);
        let started = Instant::now();
        std::fs::write(route_file(&root, i), route(i, versions[i])).unwrap();
        let path = format!("/g{}/p{i}", (i - 1) / 10);
        let deadline = started + WAIT;
        loop {
            let (status, html) = server.request("GET", &path, &[]);
            if status == 200 && html.contains(&marker) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "edit {k} of {path} never rendered {marker:?}: {status}\n{}",
                server.output()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        if k % 20 == 0 {
            sample(&k.to_string(), &started.elapsed().as_millis().to_string());
        }
    }
    std::thread::sleep(Duration::from_secs(3));
    sample("end", "idle");
    let respawns = server
        .output()
        .matches("engine respawned to reclaim stale module instances")
        .count();
    println!("{edits} edits, {respawns} engine respawn(s)");
}
