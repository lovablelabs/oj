// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! oj's route code splitter follows one `@tanstack/router-plugin` line
//! (`oj_server::plugins::NATIVE_ROUTE_SPLIT_MINORS`, checked against its
//! snapshot fixtures); an app installing another keeps Start's own splitter
//! plugins and router generator on the plugin host, as under Vite, and the
//! dev server and the build say so. The app is the Start fixture with its
//! `@tanstack/react-start` copied in place of linked, so the router-plugin
//! nested under it can claim a version of its own: the plugin's code is the
//! fixture's, only its manifest says otherwise, which is what the gate
//! reads. Skips without the fixture's install unless `OJ_REQUIRE_FIXTURES`
//! is set.

#[allow(dead_code)]
mod start_app;

use std::path::Path;
use std::process::Command;

use start_app::{app, Server};

const NOTE: &str = "the routes are split by Start's own code splitter on the plugin host";
/// The boot phase (`DEBUG=oj:boot`) a host standing in for the package says.
const STAND_IN: &str = "plugin host stands in for the Start plugin package";
const BOOT_DEBUG: &[(&str, &str)] = &[("DEBUG", "oj:boot")];
/// Start's router generator and splitter plugins, as the host lists them.
const HOSTED_SPLITTER: [&str; 4] = [
    "tanstack:router-generator[pre]",
    "tanstack-router:code-splitter:compile-reference-file[pre]",
    "tanstack-router:code-splitter:compile-virtual-file[pre]",
    "tanstack-router:code-splitter:compile-shared-file[pre]",
];

/// The plugin lists of the host's leave-out containers (every one but the
/// config's, which lists the config's plugins whole): what the host runs
/// for an environment.
fn leave_out_lines(out: &str) -> Vec<&str> {
    let lines: Vec<&str> = out
        .lines()
        .filter(|l| {
            l.contains("plugin(s) active for serve:") && !l.contains("tanstack-start-core:config")
        })
        .collect();
    assert!(
        !lines.is_empty(),
        "no leave-out container listed its plugins:\n{out}"
    );
    lines
}

/// `from` copied to `to`, symlinks as symlinks.
fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type().unwrap();
        if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&src).unwrap(), &dst).unwrap();
        } else if kind.is_dir() {
            copy_dir(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
}

/// The fixture app with an install of its own: every package a link to the
/// fixture's but `@tanstack/react-start`, a copy (the start-plugin-core and
/// router-plugin npm nested under it with it), whose router-plugin's
/// manifest says `version`.
fn app_with_router_plugin(name: &str, version: &str) -> Option<start_app::App> {
    let app = app(name)?;
    let root = &app.0;
    let link = root.join("node_modules");
    let fixture = std::fs::read_link(&link).unwrap();
    std::fs::remove_file(&link).unwrap();
    let nm = root.join("node_modules");
    std::fs::create_dir_all(nm.join("@tanstack")).unwrap();
    for entry in std::fs::read_dir(&fixture).unwrap().flatten() {
        if entry.file_name() != "@tanstack" {
            std::os::unix::fs::symlink(entry.path(), nm.join(entry.file_name())).unwrap();
        }
    }
    for entry in std::fs::read_dir(fixture.join("@tanstack"))
        .unwrap()
        .flatten()
    {
        let to = nm.join("@tanstack").join(entry.file_name());
        if entry.file_name() == "react-start" {
            copy_dir(&entry.path(), &to);
        } else {
            std::os::unix::fs::symlink(entry.path(), to).unwrap();
        }
    }
    let plugin = oj_server::plugins::start_router_plugin(root)
        .expect("the copied react-start's chain reaches a router-plugin");
    assert!(
        plugin.starts_with(root.canonicalize().unwrap()),
        "the chain's router-plugin is not under the copy: {}",
        plugin.display()
    );
    let manifest = plugin.join("package.json");
    let mut pkg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest).unwrap()).unwrap();
    pkg["version"] = serde_json::Value::String(version.to_string());
    std::fs::write(&manifest, serde_json::to_string_pretty(&pkg).unwrap()).unwrap();
    assert_eq!(
        oj_server::plugins::installed_router_plugin_version(root).as_deref(),
        Some(version)
    );
    Some(app)
}

/// A version outside the gate, just below it: the last patch of the
/// lowest admitted minor before the one the port follows (an app on an
/// older Start, whose router lacks what the refresh code calls).
fn older() -> String {
    format!(
        "1.{}.{}",
        oj_server::plugins::NATIVE_ROUTE_SPLIT_MINORS.start(),
        oj_server::plugins::NATIVE_ROUTE_SPLIT_FIRST_PATCH - 1
    )
}

/// A version inside the gate, a patch the fixtures do not install.
fn inside() -> String {
    format!(
        "1.{}.977",
        oj_server::plugins::NATIVE_ROUTE_SPLIT_MINORS.end()
    )
}

fn assert_home_renders(server: &Server) {
    let (status, html) = server.request("GET", "/", &[]);
    assert!(
        status == 200 && html.contains("fixture-heading"),
        "the page answered {status}:\n{html}\n{}",
        server.output()
    );
}

#[test]
fn the_dev_server_keeps_starts_splitter_on_the_host_for_a_router_plugin_the_port_does_not_follow() {
    let version = older();
    let Some(app) = app_with_router_plugin("splitter-gate-dev-older", &version) else {
        return;
    };
    let dev = Server::oj_dev_with(&app.0, BOOT_DEBUG);
    assert_home_renders(&dev);
    let out = dev.output();
    let line = format!("oj: @tanstack/router-plugin {version} installed, oj's splitter follows ");
    assert!(
        out.lines()
            .any(|l| l.starts_with(&line) && l.ends_with(NOTE)),
        "the note is not in the boot's output:\n{out}"
    );
    assert!(
        !out.contains(STAND_IN),
        "the host stood in for the package:\n{out}"
    );
    for line in leave_out_lines(&out) {
        for plugin in HOSTED_SPLITTER {
            assert!(line.contains(plugin), "{plugin} is not hosted: {line}");
        }
    }
}

#[test]
fn the_dev_server_splits_with_oj_for_a_router_plugin_inside_the_gate() {
    let version = inside();
    let Some(app) = app_with_router_plugin("splitter-gate-dev-inside", &version) else {
        return;
    };
    let dev = Server::oj_dev_with(&app.0, BOOT_DEBUG);
    assert_home_renders(&dev);
    let out = dev.output();
    assert!(
        !out.contains(NOTE),
        "the splitting went to the host:\n{out}"
    );
    assert!(
        out.contains(STAND_IN),
        "the host loaded the package:\n{out}"
    );
    for line in leave_out_lines(&out) {
        for plugin in HOSTED_SPLITTER {
            assert!(!line.contains(plugin), "{plugin} is hosted: {line}");
        }
    }
}

#[test]
fn the_build_keeps_starts_splitter_on_the_host_for_a_router_plugin_the_port_does_not_follow() {
    let version = older();
    let Some(app) = app_with_router_plugin("splitter-gate-build-older", &version) else {
        return;
    };
    let root = &app.0;
    let _ = std::fs::remove_dir_all(root.join(".oj-cache"));
    let out = Command::new(env!("CARGO_BIN_EXE_oj"))
        .arg("build")
        .arg(root)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "oj build failed:\n{}\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    let line = format!("oj: @tanstack/router-plugin {version} installed, oj's splitter follows ");
    assert!(
        stderr
            .lines()
            .any(|l| l.starts_with(&line) && l.ends_with(NOTE)),
        "the note is not in the build's output:\n{stderr}"
    );
    let served = Server::node_server(root);
    assert_home_renders(&served);
}

/// The splitter parity test in oj_compiler
/// (`the_splitter_matches_the_installed_package`) reports a canary outside
/// the gate instead of failing on it, and cannot see oj_server: it carries
/// the gate's bounds as literals (`SPLIT_GATE_MINORS`,
/// `SPLIT_GATE_FIRST_PATCH` in crates/oj_compiler/src/route_split.rs). Held
/// here to the gate itself, so moving one moves the other.
#[test]
fn the_parity_tests_copy_of_the_gate_is_the_gate() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../oj_compiler/src/route_split.rs");
    let source = std::fs::read_to_string(&source).unwrap();
    let minors = regex::Regex::new(r"const SPLIT_GATE_MINORS[^=]*=\s*(\d+)\.\.=(\d+);").unwrap();
    let caps = minors
        .captures(&source)
        .expect("SPLIT_GATE_MINORS is declared as `<from>..=<to>` in route_split.rs");
    let (from, to): (u64, u64) = (caps[1].parse().unwrap(), caps[2].parse().unwrap());
    assert_eq!(
        from..=to,
        oj_server::plugins::NATIVE_ROUTE_SPLIT_MINORS,
        "SPLIT_GATE_MINORS in crates/oj_compiler/src/route_split.rs is not \
         NATIVE_ROUTE_SPLIT_MINORS"
    );
    let patch = regex::Regex::new(r"const SPLIT_GATE_FIRST_PATCH: u64 = (\d+);").unwrap();
    let caps = patch
        .captures(&source)
        .expect("SPLIT_GATE_FIRST_PATCH is declared as a literal in route_split.rs");
    assert_eq!(
        caps[1].parse::<u64>().unwrap(),
        oj_server::plugins::NATIVE_ROUTE_SPLIT_FIRST_PATCH,
        "SPLIT_GATE_FIRST_PATCH in crates/oj_compiler/src/route_split.rs is not \
         NATIVE_ROUTE_SPLIT_FIRST_PATCH"
    );
}
