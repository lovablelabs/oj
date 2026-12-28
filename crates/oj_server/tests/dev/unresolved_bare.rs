// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A bare import nothing resolves fails the importer like Vite's
//! importAnalysis (`Failed to resolve import ... Does the file exist?`),
//! with or without a plugin host: the host runs for every app, so only a
//! plugin `resolveId` (the one thing that could still claim it) defers it to
//! `/@id/`.

use crate::{App, INDEX_HTML};

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_import_nothing_resolves_fails_like_vite() {
    let app = App::new(&[
        ("package.json", r#"{"name":"bare-miss","version":"1.0.0"}"#),
        (
            "src/main.js",
            "import missing from \"not-installed-pkg\";\nwindow.__m = missing;\n",
        ),
        ("index.html", INDEX_HTML),
    ]);
    let server = app.serve().await;
    let res = server.get("/src/main.js").await;
    assert_eq!(res.status, 500, "{}", res.body);
    assert!(
        res.body
            .contains("Failed to resolve import \"not-installed-pkg\" from \"src/main.js\""),
        "{}",
        res.body
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_resolve_id_can_still_claim_a_bare_import() {
    let app = App::new(&[
        ("package.json", r#"{"name":"bare-claim","version":"1.0.0"}"#),
        (
            "oj.plugins.mjs",
            "export default [{ name: \"claim\",\n  resolveId(id) { if (id === \"virtual-bare\") return \"\\0virtual-bare\"; },\n  load(id) { if (id === \"\\0virtual-bare\") return \"export default 42;\"; },\n}];\n",
        ),
        (
            "src/main.js",
            "import v from \"virtual-bare\";\nwindow.__v = v;\n",
        ),
        ("index.html", INDEX_HTML),
    ]);
    let server = app.serve().await;
    let res = server.get("/src/main.js").await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert!(
        res.body.contains("/@id/"),
        "the plugin's id is deferred to /@id/:\n{}",
        res.body
    );
}

const DIAGNOSTIC_SPEC: &str = "oj-missing-diagnostic-package";

fn encode_id(value: &str, hex: bool) -> String {
    value
        .bytes()
        .map(|b| {
            if hex {
                format!("{b:02x}")
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn diagnostic_app(strict: bool) -> App {
    let config = format!(
        r#"{{"server":{{"fs":{{"strict":{strict},"allow":["."],"deny":["**/private/**"]}}}}}}"#
    );
    App::new(&[
        (
            "outside.js",
            "// OUTSIDE_DIAGNOSTIC_SECRET\n// \"oj-missing-diagnostic-package\" OUTSIDE_DIAGNOSTIC_SECRET\n",
        ),
        (
            "web/package.json",
            r#"{"name":"diagnostic-fs","version":"1.0.0"}"#,
        ),
        ("web/oj.config.json", &config),
        (
            "web/oj.plugins.mjs",
            "export default [{ name: 'diagnostic-host', resolveId(id) { if (id === 'virtual-diagnostic-allowed') return '\\0diagnostic-allowed'; }, load(id) { if (id === '\\0diagnostic-allowed') return 'export default 42;'; } }];\n",
        ),
        ("web/src/main.js", "window.__OK = 1;\n"),
        (
            "web/src/allowed.js",
            "// allowed header\nimport value from \"oj-missing-diagnostic-package\"; // ALLOWED_DIAGNOSTIC_SOURCE\n",
        ),
        (
            "web/.env.local",
            "OJ_DIAGNOSTIC_SECRET=DENIED_DIAGNOSTIC_SECRET\nOJ_DIAGNOSTIC_IMPORT=\"oj-missing-diagnostic-package\"\n",
        ),
        (
            "web/private/credentials.js",
            "// CUSTOM_DENIED_DIAGNOSTIC_SECRET\n// \"oj-missing-diagnostic-package\" CUSTOM_DENIED_DIAGNOSTIC_SECRET\n",
        ),
        ("web/index.html", INDEX_HTML),
    ])
}

/// Capture the actual HMR error payload sent by the router, not a separately
/// reconstructed frame. Both wire encodings of /@id and ?importer are accepted.
async fn diagnostic(
    server: &crate::Server,
    spec: &str,
    importer: &str,
    hex: bool,
) -> (String, serde_json::Value) {
    let mut frames = server.built.reload_tx.subscribe();
    let res = server
        .get(&format!(
            "/@id/{}?importer={}",
            encode_id(spec, hex),
            encode_id(importer, hex)
        ))
        .await;
    assert_eq!(res.status, 500, "{}", res.body);
    let message = res.body.strip_prefix("oj: ").expect("oj diagnostic");
    assert!(message.contains(&format!("Failed to resolve import \"{spec}\"")));
    let frame = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let raw = frames.recv().await.expect("HMR frame");
            let frame: serde_json::Value = serde_json::from_str(&raw).unwrap();
            if frame["type"] == "error" && frame["err"]["message"].as_str() == Some(message) {
                break frame;
            }
        }
    })
    .await
    .expect("matching unresolved-import HMR error");
    (res.body, frame)
}

fn assert_no_diagnostic_source(body: &str, frame: &serde_json::Value) {
    for text in [body.to_string(), frame.to_string()] {
        assert!(!text.contains("DIAGNOSTIC_SECRET"), "{text}");
        assert!(!text.contains(" | "), "no source frame: {text}");
    }
}

async fn assert_fs_forbidden(server: &crate::Server, file: &std::path::Path) {
    let res = server.get(&format!("/@fs{}", file.display())).await;
    assert_eq!(res.status, 403, "{}", res.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn unclaimed_id_diagnostics_obey_the_filesystem_gate() {
    let app = diagnostic_app(true);
    let root = app.root.join("web");
    let mut forbidden = vec![
        app.root.join("outside.js"),
        root.join(".env.local"),
        root.join("private/credentials.js"),
        root.join("../outside.js"),
    ];
    #[cfg(unix)]
    {
        let outside_link = root.join("src/outside-link.js");
        let denied_link = root.join("src/denied-link.js");
        std::os::unix::fs::symlink(app.root.join("outside.js"), &outside_link).unwrap();
        std::os::unix::fs::symlink(root.join(".env.local"), &denied_link).unwrap();
        forbidden.extend([outside_link, denied_link]);
    }
    let mut dev = app.dev();
    dev.root = root.clone();
    let server = crate::serve(dev).await;
    assert!(
        server.built.plugin_host.is_some(),
        "requires the real plugin host"
    );

    for file in forbidden {
        assert_fs_forbidden(&server, &file).await;
        // A matching quoted specifier selects a line; an unknown one falls
        // back to line 1. Neither is authorized by naming the importer.
        for spec in [DIAGNOSTIC_SPEC, "oj-other-missing-diagnostic-package"] {
            for hex in [true, false] {
                let (body, frame) =
                    diagnostic(&server, spec, &file.to_string_lossy(), hex).await;
                assert_no_diagnostic_source(&body, &frame);
            }
        }
        assert_fs_forbidden(&server, &file).await;
    }

    for importer in [
        root.join("missing.js").to_string_lossy().into_owned(),
        "\0virtual-missing".into(),
    ] {
        let (body, frame) = diagnostic(&server, DIAGNOSTIC_SPEC, &importer, true).await;
        assert_no_diagnostic_source(&body, &frame);
    }
    for hex in [true, false] {
        let (body, frame) = diagnostic(
            &server,
            DIAGNOSTIC_SPEC,
            &root.join("src/allowed.js").to_string_lossy(),
            hex,
        )
        .await;
        assert!(body.contains("   2 | import value from"), "{body}");
        assert!(body.contains("ALLOWED_DIAGNOSTIC_SOURCE"), "{body}");
        assert!(frame["err"]["frame"]
            .as_str()
            .unwrap()
            .contains("ALLOWED_DIAGNOSTIC_SOURCE"));
        assert_eq!(frame["err"]["loc"]["line"], 2);
    }
    // The policy applies to the diagnostic read, not plugin resolution.
    let virtual_module = server
        .text(&format!(
            "/@id/virtual-diagnostic-allowed?importer={}",
            encode_id(&app.root.join("outside.js").to_string_lossy(), true)
        ))
        .await;
    assert!(virtual_module.contains("42"), "{virtual_module}");
    assert_fs_forbidden(&server, &app.root.join("outside.js")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unclaimed_id_diagnostics_honor_fs_strict_false_but_still_deny_secrets() {
    let app = diagnostic_app(false);
    let mut dev = app.dev();
    dev.root = app.root.join("web");
    let server = crate::serve(dev).await;
    let (body, frame) = diagnostic(
        &server,
        DIAGNOSTIC_SPEC,
        &app.root.join("outside.js").to_string_lossy(),
        true,
    )
    .await;
    assert!(body.contains("OUTSIDE_DIAGNOSTIC_SECRET"), "{body}");
    assert!(frame["err"]["frame"]
        .as_str()
        .unwrap()
        .contains("OUTSIDE_DIAGNOSTIC_SECRET"));
    for rel in ["web/.env.local", "web/private/credentials.js"] {
        let file = app.root.join(rel);
        assert_fs_forbidden(&server, &file).await;
        let (body, frame) =
            diagnostic(&server, DIAGNOSTIC_SPEC, &file.to_string_lossy(), true).await;
        assert_no_diagnostic_source(&body, &frame);
    }
}
