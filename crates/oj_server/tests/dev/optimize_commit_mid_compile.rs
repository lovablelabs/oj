// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A dep rerun that moves every optimized URL (a late dep splitting a served
//! dep's chunk) commits while modules are still compiling against the old
//! map. Each such module must not be cached: once the commit has cleared the
//! module caches, every later serve of it names the deps under the version
//! the map carries now, as Vite's `invalidateAll` on the reload guarantees.
//! A module cached from the old map names a version the dep route answers
//! with a 504 on every page load until the file itself changes.
//!
//! The modules first served here import a stamped module, so their compile
//! is stored under the key of the stamps it baked in (the re-key after the
//! compile), and each is big enough that its compile spans the rerun.

use std::time::Duration;

use regex::Regex;

use crate::App;

const WAIT: Duration = Duration::from_secs(60);
const COPIES: usize = 6;

const INDEX: &str = r#"<!doctype html><html><head><title>t</title></head><body><script type="module" src="/src/main.js"></script></body></html>"#;

const MAIN: &str = "import { a } from \"served-a\";\nimport { u } from \"./util.js\";\nexport const m = a() + u;\n";

/// A module whose compile takes a while: many functions over the served dep.
fn big(n: usize) -> String {
    let mut code =
        String::from("import { a } from \"served-a\";\nimport { u } from \"./util.js\";\n");
    for i in 0..8000 {
        code.push_str(&format!(
            "export function f{n}_{i}(x) {{ const o = {{ k: x, v: [{i}, a(), u] }}; return o.v.map((y) => y + x).join(\"-\"); }}\n"
        ));
    }
    code
}

fn app() -> App {
    let bigs: Vec<(String, String)> = (0..COPIES)
        .map(|n| (format!("src/big{n}.js"), big(n)))
        .collect();
    let mut files: Vec<(&str, &str)> = vec![
        ("package.json", r#"{"name":"commit-mid-compile","version":"1.0.0"}"#),
        ("index.html", INDEX),
        ("src/main.js", MAIN),
        ("src/util.js", "export const u = 1;\n"),
        ("src/late.js", "export { late } from \"late-shared\";\n"),
        (
            "node_modules/served-a/package.json",
            r#"{"name":"served-a","version":"1.0.0","type":"module","main":"index.js"}"#,
        ),
        (
            "node_modules/served-a/index.js",
            "import { store } from \"./shared.js\";\nexport { store };\nexport const a = () => \"a-\" + store.id;\n",
        ),
        (
            "node_modules/served-a/shared.js",
            "export const store = { id: \"s\" };\n",
        ),
        (
            "node_modules/late-shared/package.json",
            r#"{"name":"late-shared","version":"1.0.0","type":"module","main":"index.js"}"#,
        ),
        (
            "node_modules/late-shared/index.js",
            "import { store } from \"served-a/shared.js\";\nimport { store as viaA } from \"served-a\";\nexport const late = (store === viaA ? \"one-\" : \"two-\") + store.id;\n",
        ),
    ];
    files.extend(bigs.iter().map(|(p, c)| (p.as_str(), c.as_str())));
    App::new(&files)
}

/// The `?v=` a module's import of the served dep carries.
fn served_version(code: &str) -> String {
    let re = Regex::new(r#"/@oj-deps/served-a[^"?]*\?v=([0-9a-f]+)"#).unwrap();
    re.captures(code)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| {
            panic!(
                "no optimized import of served-a in:\n{}",
                &code[..code.len().min(400)]
            )
        })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_module_compiled_across_a_reload_commit_is_not_cached_with_old_urls() {
    let app = app();
    let server = std::sync::Arc::new(app.serve().await);
    let before = served_version(&server.text("/src/main.js").await);
    server.text("/src/util.js").await;

    // Stamp util.js: the big modules' first compile bakes that stamp in and
    // is stored under a re-computed key.
    app.write(&[("src/util.js", "export const u = 2;\n")]);
    let deadline = tokio::time::Instant::now() + WAIT;
    while !server
        .text("/src/main.js")
        .await
        .contains("/src/util.js?t=")
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "util.js never stamped"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // The big modules start compiling against the old map; the late dep's
    // discovery queues the rerun whose commit moves every URL meanwhile.
    let mut compiles = Vec::new();
    for n in 0..COPIES {
        let compiling = std::sync::Arc::clone(&server);
        compiles.push(tokio::spawn(async move {
            compiling.text(&format!("/src/big{n}.js")).await
        }));
        tokio::time::sleep(Duration::from_millis(15)).await;
        if n == 1 {
            let discovering = std::sync::Arc::clone(&server);
            tokio::spawn(async move { discovering.text("/src/late.js").await });
        }
    }
    for c in compiles {
        c.await.unwrap();
    }

    // The commit has landed once main.js, recompiled, names a new version.
    let deadline = tokio::time::Instant::now() + WAIT;
    let after = loop {
        let v = served_version(&server.text("/src/main.js").await);
        if v != before {
            break v;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the rerun never moved the URLs"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    let mut stale = Vec::new();
    for n in 0..COPIES {
        let v = served_version(&server.text(&format!("/src/big{n}.js")).await);
        if v != after {
            stale.push((n, v));
        }
    }
    assert!(
        stale.is_empty(),
        "modules served under the pre-commit version {before} after the commit moved it to {after}: {stale:?}"
    );
}
