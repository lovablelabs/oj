// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A Start dev server's plugin host loads Start's plugins by name, not the
//! package: with the config package fixture (e2e/fixtures/start-config-package,
//! read in Rust, its import protection checked by oj) and a host to run (the
//! app depends on a devtools client package, whose modules the config's
//! devtools plugins transform; without one the server boots with no host at
//! all, see start_without_host), the host stands in for
//! `@tanstack/react-start/plugin/vite`, still lists Start's plugins by name
//! (its compile phases and its environment containers go by them), and the
//! app serves, renders and splits its routes as before. Skips without the
//! fixture's install unless `OJ_REQUIRE_FIXTURES` is set.

#[allow(dead_code)]
mod start_app;

use start_app::{config_package_app, Server};

#[test]
fn the_host_stands_in_for_the_start_plugin_package_and_the_app_serves() {
    let Some(root) = config_package_app("stand-in") else {
        return;
    };
    // The devtools client package among the dependencies keeps the host
    // (the package need not be installed: nothing imports it).
    let package = root.join("package.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&package).unwrap()).unwrap();
    manifest["dependencies"]["@tanstack/react-devtools"] = "0.9.0".into();
    std::fs::write(&package, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    assert!(html.contains("fixture-home"), "the page rendered:\n{html}");
    let output = server.output();
    assert!(
        output.contains("plugin host stands in for the Start plugin package"),
        "the boot said so:\n{output}"
    );
    // The host's plugin list is the package's by name: the compiler of the
    // client environment, the router generator, the dev server plugin.
    for name in [
        "tanstack-start-core::server-fn:client[pre]",
        "tanstack:router-generator[pre]",
        "tanstack-start-core:dev-server[-]",
        "@tanstack/devtools:config[pre]",
    ] {
        assert!(output.contains(name), "{name} listed:\n{output}");
    }
    // The client's script and a route are served from oj's own pipeline.
    let script = html
        .split("<script type=\"module\" src=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("a module script on the page:\n{html}"));
    let (status, _) = server.request("GET", script, &[]);
    assert_eq!(status, 200, "{script}\n{}", server.output());
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}
