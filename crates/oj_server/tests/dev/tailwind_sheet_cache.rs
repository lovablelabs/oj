// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A compiled Tailwind sheet outlives the server that compiled it: a later
//! server on the same root serves it from `.oj-cache` with no compile,
//! while the sheet's text and every file the compile read (the scanned
//! sources, a config, the toolchain) read as they did; a change to any of
//! them between the two servers compiles again.
//!
//! "No compile" is proved by taking the toolchain away between the
//! servers: the fixture is linked into the app's node_modules, and with
//! the links gone a compile fails, as the control at the end of each such
//! test shows. The stamps name the packages by their real path, which is
//! the fixture's and still there.

use std::time::Duration;

use crate::{require_fixture, App};

const SHEET: &str = "/src/index.css?direct";

fn component(class: &str) -> String {
    format!("export const A = () => <h1 className=\"{class}\">hi</h1>;\n")
}

fn app(postcss: bool) -> App {
    let app = App::new(&[
        (
            "package.json",
            r#"{"name":"tw-sheet-cache","version":"1.0.0","type":"module"}"#,
        ),
        ("vite.config.mjs", "export default {};\n"),
        ("src/index.css", "@import \"tailwindcss\";\n"),
        ("src/App.tsx", &component("underline")),
        ("index.html", crate::INDEX_HTML),
    ]);
    if postcss {
        let config = format!(
            "export default {{ plugins: {{ \"@tailwindcss/postcss\": {{ base: {:?} }} }} }};\n",
            app.root.display().to_string()
        );
        app.write(&[("postcss.config.mjs", &config)]);
        app.link_fixture("postcss");
    }
    app.link_fixture("tailwindcss");
    app.link_fixture("@tailwindcss");
    app
}

/// The toolchain links taken out of the app: a compile now fails. Under a
/// PostCSS config the sheet's `@import "tailwindcss"` is inlined from the
/// package before the compile (its text is the cache's input), so that
/// one stays; the compile's own packages go.
fn unlink_toolchain(app: &App, postcss: bool) {
    let gone: &[&str] = if postcss {
        &["@tailwindcss", "postcss"]
    } else {
        &["tailwindcss", "@tailwindcss"]
    };
    for pkg in gone {
        std::fs::remove_file(app.root.join("node_modules").join(pkg)).unwrap();
    }
}

/// A served sheet primed on a first server, which is then dropped.
async fn primed(app: &App) -> String {
    let server = app.serve().await;
    let _listening = server.listen().await;
    let css = server.text(SHEET).await;
    assert!(css.contains(".underline"), "seeded sheet: {css}");
    // The entry is written off the request, after the compile.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while std::fs::read_dir(oj_cache::cache_root(&app.root).join("css-sheets"))
        .map(|d| d.count() == 0)
        .unwrap_or(true)
    {
        assert!(tokio::time::Instant::now() < deadline, "no entry written");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    css
}

/// The control: with the toolchain gone, a compile is an error, so a sheet
/// that served came from the cache.
async fn a_compile_fails_now(server: &crate::Server, app: &App) {
    app.write(&[("src/App.tsx", &component("underline italic"))]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let res = server.get(SHEET).await;
        if res.status == 500 {
            assert!(
                res.body.contains("is tailwindcss installed?")
                    || res.body.contains("is postcss installed?"),
                "the control's failure: {}",
                res.body
            );
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the control compiled with no toolchain: {}",
            res.body
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn a_second_server_serves_the_cached_sheet(postcss: bool) {
    require_fixture!("tailwindcss", "@tailwindcss", "postcss");
    let app = app(postcss);
    let first = primed(&app).await;
    unlink_toolchain(&app, postcss);

    let server = app.serve().await;
    let _listening = server.listen().await;
    assert_eq!(
        server.text(SHEET).await,
        first,
        "the cached sheet, verbatim"
    );
    assert!(
        server.text("/src/index.css").await.contains(".underline"),
        "the import form shares the compile"
    );
    a_compile_fails_now(&server, &app).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_server_serves_the_v4_sheet_with_no_compile() {
    a_second_server_serves_the_cached_sheet(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_server_serves_the_postcss_sheet_with_no_compile() {
    a_second_server_serves_the_cached_sheet(true).await;
}

/// An edit made during the first server's life is what the second serves:
/// each compile stores its sheet.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_in_the_session_reaches_the_next_server() {
    require_fixture!("tailwindcss", "@tailwindcss", "postcss");
    let app = app(false);
    let server = app.serve().await;
    let _listening = server.listen().await;
    assert!(server.text(SHEET).await.contains(".underline"));
    app.write(&[("src/App.tsx", &component("italic"))]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut css = server.text(SHEET).await;
    while !css.contains(".italic") {
        assert!(tokio::time::Instant::now() < deadline, "edit not served");
        tokio::time::sleep(Duration::from_millis(200)).await;
        css = server.text(SHEET).await;
    }
    // The store of that compile runs off the request.
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(server);
    unlink_toolchain(&app, false);

    let server = app.serve().await;
    let _listening = server.listen().await;
    assert_eq!(server.text(SHEET).await, css);
}

/// Changes between the two servers that the stamps catch: each compiles
/// again (here: fails, the toolchain being gone, where a hit would serve).
async fn a_change_while_down_compiles_again(change: impl FnOnce(&App)) {
    require_fixture!("tailwindcss", "@tailwindcss", "postcss");
    let app = app(true);
    primed(&app).await;
    // Stamps hold size and mtime: a write within the same tick as the
    // primed one would read as untouched on a coarse clock.
    tokio::time::sleep(Duration::from_millis(50)).await;
    change(&app);
    unlink_toolchain(&app, true);
    let server = app.serve().await;
    let _listening = server.listen().await;
    let res = server.get(SHEET).await;
    assert_eq!(res.status, 500, "a miss compiles, and cannot: {}", res.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scanned_file_edited_while_down_compiles_again() {
    a_change_while_down_compiles_again(|app| {
        app.write(&[("src/App.tsx", &component("italic"))]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scanned_file_added_while_down_compiles_again() {
    a_change_while_down_compiles_again(|app| {
        app.write(&[("src/B.tsx", &component("italic"))]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_postcss_config_edited_while_down_compiles_again() {
    a_change_while_down_compiles_again(|app| {
        let config = std::fs::read_to_string(app.root.join("postcss.config.mjs")).unwrap();
        app.write(&[("postcss.config.mjs", &format!("{config}// edited\n"))]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sheet_edited_while_down_compiles_again() {
    a_change_while_down_compiles_again(|app| {
        app.write(&[(
            "src/index.css",
            "@import \"tailwindcss\";\n.x { color: red }\n",
        )]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lockfile_written_while_down_compiles_again() {
    a_change_while_down_compiles_again(|app| {
        app.write(&[("package-lock.json", "{}")]);
    })
    .await;
}

/// A file no glob names is no input: an edit there keeps the cached sheet.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_outside_the_scan_keeps_the_cached_sheet() {
    require_fixture!("tailwindcss", "@tailwindcss", "postcss");
    let app = app(true);
    let first = primed(&app).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    app.write(&[("README.md", "italic")]);
    unlink_toolchain(&app, true);
    let server = app.serve().await;
    let _listening = server.listen().await;
    assert_eq!(server.text(SHEET).await, first);
}
