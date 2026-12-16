// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The server environment @cloudflare/vite-plugin creates renders through
//! Vite's module runner in workerd. The plugin host rewrites that
//! environment's modules for the runner itself (oj_compiler::ssr, through the
//! ctx RPC) in place of Vite's `ssrTransform`, so a render of `/` from
//! workerd runs on the native rewrite's output: a module it left unrewritten
//! would fail the runner on its `import` statements.

#[allow(dead_code)]
mod start_app;

use std::path::Path;

use start_app::{cloudflare_app, Server};

/// The fixture as a Cloudflare app: the plugin rendering `/` from workerd.
fn prepare(root: &Path) {
    std::fs::write(
        root.join("wrangler.jsonc"),
        r#"{"name":"oj-start-fixture","main":"@tanstack/react-start/server-entry","compatibility_date":"2025-09-01","compatibility_flags":["nodejs_compat"]}"#,
    )
    .unwrap();
    let config = std::fs::read_to_string(root.join("vite.config.ts")).unwrap();
    let config = config
        .replacen(
            "import { defineConfig } from \"vite\";",
            "import { defineConfig } from \"vite\";\nimport { cloudflare } from \"@cloudflare/vite-plugin\";",
            1,
        )
        .replacen(
            "    tanstackStart(",
            "    cloudflare({ viteEnvironment: { name: \"ssr\" } }),\n    tanstackStart(",
            1,
        );
    assert!(
        config.contains("cloudflare("),
        "the fixture's vite.config.ts changed shape; update this test"
    );
    std::fs::write(root.join("vite.config.ts"), config).unwrap();
}

fn boot(root: &Path) -> Server {
    Server::oj_dev_with(
        root,
        &[
            ("WRANGLER_SEND_METRICS", "false"),
            ("CI", "1"),
            ("NO_COLOR", "1"),
            ("DEBUG", "oj:boot"),
        ],
    )
}

#[test]
fn a_worker_render_runs_on_the_native_runner_transform() {
    let Some(cf) = cloudflare_app("native-runner") else {
        return;
    };
    let root = cf.app.0.clone();
    prepare(&root);
    let server = boot(&root);

    let (status, body) = server.request("GET", "/", &[]);
    let log = server.output();
    assert_eq!(status, 200, "the worker render failed:\n{log}");
    assert!(
        body.contains("fixture-heading"),
        "the worker rendered something else:\n{body}"
    );
    assert!(
        log.contains("runner transform: native rewrite (ssr)"),
        "the ssr environment kept Vite's ssrTransform:\n{log}"
    );
    assert!(
        !log.contains("the module runner transform of"),
        "a module failed the native rewrite:\n{log}"
    );
    assert!(
        !log.contains("Parse failure:"),
        "Vite's own ssrTransform ran on a module:\n{log}"
    );

    // A second route: modules the first render did not reach go through the
    // same rewrite, and the runner keeps evaluating.
    let (status, body) = server.request("GET", "/about", &[]);
    assert_eq!(
        status,
        200,
        "the second worker render failed:\n{}",
        server.output()
    );
    assert!(!body.is_empty());
}
