// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The server environment @cloudflare/vite-plugin creates renders through
//! Vite's module runner in workerd. The plugin host rewrites that
//! environment's modules for the runner itself (oj_compiler::ssr, through the
//! ctx RPC) in place of Vite's `ssrTransform`, so a render of `/` from
//! workerd runs on the native rewrite's output: a module it left unrewritten
//! would fail the runner on its `import` statements. The runner workerd runs
//! is the plugin's copy with its cache revalidation off until a hot update
//! (plugin-host.mjs `patchModuleRunner`), and a hot update still reaches it.

#[allow(dead_code)]
mod start_app;

use std::path::Path;
use std::time::{Duration, Instant};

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
    assert!(body.contains("about-page-marker"), "{body}");
    assert!(
        log.contains("runner revalidation: off until a hot update"),
        "the runner workerd runs was not the patched one:\n{log}"
    );

    // With the runner no longer asking the server about modules it holds, an
    // edit still reaches the next render: the hot update's payload advances
    // the runner's generation and invalidates the module.
    let about = root.join("src/routes/about.tsx");
    let source = std::fs::read_to_string(&about).unwrap();
    std::fs::write(
        &about,
        source.replace("about-page-marker", "about-page-edited"),
    )
    .unwrap();
    assert!(
        settles(Duration::from_secs(30), || {
            let (status, body) = server.request("GET", "/about", &[]);
            status == 200 && body.contains("about-page-edited")
        }),
        "the edit never reached the worker render:\n{}",
        server.output()
    );
}

/// Whether `cond` holds within `wait`.
fn settles(wait: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + wait;
    while !cond() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    true
}

/// A plain `.js` module written without semicolons reaches the rewrite as it
/// is (Vite's oxc pass takes no `.js`), so the `;` the rewrite adds after a
/// directive and inside a function body is what keeps `'use strict'` and
/// `const x = 1` from calling the rewritten `(0, ns.shout)()` on the line
/// after them. Rendered through workerd, where the module's `.ts` neighbours
/// come re-printed with semicolons and cannot show it.
#[test]
fn a_semicolon_less_js_module_renders_from_the_worker() {
    let Some(cf) = cloudflare_app("native-runner-semis") else {
        return;
    };
    let root = cf.app.0.clone();
    prepare(&root);
    std::fs::write(
        root.join("src/lib/semis.js"),
        "'use strict'\nimport { shout } from './format'\nshout('top')\nexport function semiLess() {\n  const x = 1\n  shout('body')\n  return `semis:${x}:${shout('ok')}`\n}\n",
    )
    .unwrap();
    let about = root.join("src/routes/about.tsx");
    let source = std::fs::read_to_string(&about).unwrap();
    let edited = source
        .replacen(
            "import { rootRoute } from \"./__root\";",
            "import { rootRoute } from \"./__root\";\nimport { semiLess } from \"../lib/semis.js\";",
            1,
        )
        .replacen(
            "<h1 className=\"fixture-heading\">about-page-marker</h1>",
            "<h1 className=\"fixture-heading\">about-page-marker</h1>\n      <p data-testid=\"semis\">{semiLess()}</p>",
            1,
        );
    assert_ne!(
        edited, source,
        "the fixture's about.tsx changed shape; update this test"
    );
    std::fs::write(&about, edited).unwrap();
    let server = boot(&root);

    let (status, body) = server.request("GET", "/about", &[]);
    let log = server.output();
    assert_eq!(status, 200, "the worker render failed:\n{log}");
    assert!(
        log.contains("runner transform: native rewrite (ssr)"),
        "the ssr environment kept Vite's ssrTransform:\n{log}"
    );
    assert!(
        body.contains("semis:1:OK!"),
        "the semicolon-less module's function did not run as written:\n{body}\n{log}"
    );
    assert!(
        !log.contains("the module runner transform of"),
        "a module failed the native rewrite:\n{log}"
    );
}
