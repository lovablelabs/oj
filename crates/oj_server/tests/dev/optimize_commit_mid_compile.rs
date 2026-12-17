// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A dep rerun that moves every optimized URL (a late dep splitting a served
//! dep's chunk) commits while a module is still compiling against the old
//! map. That compile must not be cached: once the commit has cleared the
//! module caches, every later serve of the module names the deps under the
//! version the map carries now, as Vite's `invalidateAll` on the reload
//! guarantees. A module cached from the old map names a version the dep
//! route answers with a 504 on every page load until the file itself changes.
//!
//! The module imports a stamped module, which sends its store through the
//! re-key after the compile: that key reads the new browser version, so the
//! stale output would land under the key every later request looks up. A
//! `pre` plugin holds the compile in its bare-import resolution, which runs
//! after the compile has read the dep map, until the test has seen the commit.

use std::time::Duration;

use regex::Regex;

use crate::{App, INDEX_HTML};

const WAIT: Duration = Duration::from_secs(60);

const PLUGINS: &str = r#"import { existsSync, mkdirSync, writeFileSync } from "node:fs";
const signal = (name) => new URL(`./node_modules/.hold/${name}`, import.meta.url);
export default [
  {
    name: "hold",
    enforce: "pre",
    resolveId: {
      filter: { id: /^hold-gate$/ },
      async handler() {
        mkdirSync(signal(""), { recursive: true });
        writeFileSync(signal("held"), "");
        while (!existsSync(signal("release"))) await new Promise((r) => setTimeout(r, 20));
        return "\0hold-gate";
      },
    },
    load: { filter: { id: /^\0hold-gate$/ }, handler: () => "export const h = 1;" },
  },
];
"#;

const MAIN: &str = "import { a } from \"served-a\";\nimport { u } from \"./util.js\";\nexport const m = a() + u;\n";

const HELD: &str = "import { a } from \"served-a\";\nimport { u } from \"./util.js\";\nimport { h } from \"hold-gate\";\nexport const held = a() + u + h;\n";

fn app() -> App {
    App::new(&[
        ("package.json", r#"{"name":"commit-mid-compile","private":true,"type":"module"}"#),
        ("index.html", INDEX_HTML),
        ("oj.plugins.mjs", PLUGINS),
        ("src/main.js", MAIN),
        ("src/util.js", "export const u = 1;\n"),
        ("src/held.js", HELD),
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
    ])
}

fn served_url(code: &str) -> (String, String) {
    let re = Regex::new(r#"/@oj-deps/served-a[^"?]*\?v=([0-9a-f]+)"#).unwrap();
    re.captures(code)
        .map(|c| (c[0].to_string(), c[1].to_string()))
        .unwrap_or_else(|| {
            panic!(
                "no optimized import of served-a in:\n{}",
                &code[..code.len().min(400)]
            )
        })
}

fn served_version(code: &str) -> String {
    served_url(code).1
}

async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !done().await {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_module_compiled_across_a_reload_commit_is_not_cached_with_old_urls() {
    tokio::time::timeout(3 * WAIT, race())
        .await
        .expect("the race never finished");
}

async fn race() {
    let app = app();
    let server = std::sync::Arc::new(app.serve().await);
    let (dep, before) = served_url(&server.text("/src/main.js").await);
    // The dep's request returns with the first commit, so late-shared is
    // found by a rerun, not by that commit.
    server.text(&dep).await;
    server.text("/src/util.js").await;

    app.write(&[("src/util.js", "export const u = 2;\n")]);
    until("util.js never stamped", async || {
        server
            .text("/src/main.js")
            .await
            .contains("/src/util.js?t=")
    })
    .await;

    let compiling = std::sync::Arc::clone(&server);
    let first = tokio::spawn(async move { compiling.text("/src/held.js").await });
    let held = app.root.join("node_modules/.hold/held");
    until("the compile never reached the hold", async || held.exists()).await;

    server.text("/src/late.js").await;
    let mut after = before.clone();
    until("the rerun never moved the URLs", async || {
        after = served_version(&server.text("/src/main.js").await);
        after != before
    })
    .await;
    app.write(&[("node_modules/.hold/release", "")]);

    assert_eq!(
        served_version(&first.await.unwrap()),
        before,
        "the held compile read the map from before the commit"
    );
    assert_eq!(
        served_version(&server.text("/src/held.js").await),
        after,
        "held.js served under the pre-commit version {before} after the commit moved it to {after}"
    );
}
