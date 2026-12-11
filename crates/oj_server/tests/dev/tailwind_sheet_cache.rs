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

/// The entries under the app's cache (the store's own `.clock` aside).
fn entries(app: &App) -> Vec<std::path::PathBuf> {
    let dir = oj_cache::cache_root(&app.root).join("css-sheets");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with('.'))
        .collect()
}

/// The one entry under the app's cache, as bytes; none yet is empty.
fn entry(app: &App) -> Vec<u8> {
    let files = entries(app);
    assert!(files.len() <= 1, "one sheet, one entry: {files:?}");
    files
        .first()
        .map(|e| std::fs::read(e).unwrap())
        .unwrap_or_default()
}

/// Waits for the entry to be written (off the request, after the compile)
/// as something other than `before`.
async fn stored(app: &App, before: &[u8]) -> Vec<u8> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let now = entry(app);
        if !now.is_empty() && now != before {
            return now;
        }
        assert!(tokio::time::Instant::now() < deadline, "no entry written");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The app's cache is its own: with `OJ_CACHE_DIR` set, the tests running
/// beside this one share one css-sheets directory and the entry count
/// above does not hold.
fn own_cache(app: &App) -> bool {
    if oj_cache::cache_root(&app.root).starts_with(&app.root) {
        return true;
    }
    eprintln!("skipping: OJ_CACHE_DIR shares the sheet cache");
    false
}

/// A served sheet primed on a first server, which is then dropped.
async fn primed(app: &App) -> String {
    let server = app.serve().await;
    let _listening = server.listen().await;
    let css = server.text(SHEET).await;
    assert!(css.contains(".underline"), "seeded sheet: {css}");
    stored(app, &[]).await;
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
    if !own_cache(&app) {
        return;
    }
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
    assert!(
        server
            .text("/src/index.css?inline")
            .await
            .contains(".underline"),
        "the inline form shares the compile"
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
    if !own_cache(&app) {
        return;
    }
    let server = app.serve().await;
    let _listening = server.listen().await;
    assert!(server.text(SHEET).await.contains(".underline"));
    let first = stored(&app, &[]).await;
    app.write(&[("src/App.tsx", &component("italic"))]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut css = server.text(SHEET).await;
    while !css.contains(".italic") {
        assert!(tokio::time::Instant::now() < deadline, "edit not served");
        tokio::time::sleep(Duration::from_millis(200)).await;
        css = server.text(SHEET).await;
    }
    // The store of that compile runs off the request.
    stored(&app, &first).await;
    drop(server);
    unlink_toolchain(&app, false);

    let server = app.serve().await;
    let _listening = server.listen().await;
    assert_eq!(server.text(SHEET).await, css);
}

/// Changes between the two servers that the stamps catch: each compiles
/// again (here: fails, the toolchain being gone, where a hit would serve).
async fn a_change_while_down_compiles_again(postcss: bool, change: impl FnOnce(&App)) {
    require_fixture!("tailwindcss", "@tailwindcss", "postcss");
    let app = app(postcss);
    if !own_cache(&app) {
        return;
    }
    primed(&app).await;
    change(&app);
    unlink_toolchain(&app, postcss);
    let server = app.serve().await;
    let _listening = server.listen().await;
    let res = server.get(SHEET).await;
    assert_eq!(res.status, 500, "a miss compiles, and cannot: {}", res.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scanned_file_edited_while_down_compiles_again() {
    a_change_while_down_compiles_again(true, |app| {
        app.write(&[("src/App.tsx", &component("italic"))]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scanned_file_added_while_down_compiles_again() {
    a_change_while_down_compiles_again(true, |app| {
        app.write(&[("src/B.tsx", &component("italic"))]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_postcss_config_edited_while_down_compiles_again() {
    a_change_while_down_compiles_again(true, |app| {
        let config = std::fs::read_to_string(app.root.join("postcss.config.mjs")).unwrap();
        app.write(&[("postcss.config.mjs", &format!("{config}// edited\n"))]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sheet_edited_while_down_compiles_again() {
    a_change_while_down_compiles_again(true, |app| {
        app.write(&[(
            "src/index.css",
            "@import \"tailwindcss\";\n.x { color: red }\n",
        )]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lockfile_written_while_down_compiles_again() {
    a_change_while_down_compiles_again(true, |app| {
        app.write(&[("package-lock.json", "{}")]);
    })
    .await;
}

/// Tailwind v4 scans the root's own files too (its scanner's `*` glob,
/// which @tailwindcss/postcss leaves out of what it reports): a file created
/// there while down is a change.
#[tokio::test(flavor = "multi_thread")]
async fn a_root_file_added_while_down_compiles_again() {
    a_change_while_down_compiles_again(true, |app| {
        app.write(&[("README.md", "italic")]);
    })
    .await;
}

/// A dotfile too: the scanner reads them (fast-glob under Tailwind 3 does
/// not, where it is a spare compile).
#[tokio::test(flavor = "multi_thread")]
async fn a_root_dotfile_added_while_down_compiles_again() {
    a_change_while_down_compiles_again(true, |app| {
        app.write(&[(".hidden.tsx", &component("italic"))]);
    })
    .await;
}

/// A .gitignore shapes what the scanner reads: one written while down is
/// a change.
#[tokio::test(flavor = "multi_thread")]
async fn a_gitignore_written_while_down_compiles_again() {
    a_change_while_down_compiles_again(false, |app| {
        app.write(&[(".gitignore", "dist/\n")]);
    })
    .await;
}

/// The same through oj's own v4 compile, whose scanner reports the glob.
#[tokio::test(flavor = "multi_thread")]
async fn a_root_file_added_while_down_compiles_the_v4_sheet_again() {
    a_change_while_down_compiles_again(false, |app| {
        app.write(&[("README.md", "italic")]);
    })
    .await;
}

/// Files a compile reads without declaring them, absent when the entry was
/// written: a Tailwind config (Tailwind 3 declares it only once it exists),
/// browserslist's file, a PostCSS config where there was none (the key's
/// config path).
#[tokio::test(flavor = "multi_thread")]
async fn a_tailwind_config_created_while_down_compiles_again() {
    a_change_while_down_compiles_again(true, |app| {
        app.write(&[("tailwind.config.ts", "export default {};\n")]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browserslist_file_created_while_down_compiles_again() {
    a_change_while_down_compiles_again(true, |app| {
        app.write(&[(".browserslistrc", "last 1 chrome version\n")]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_postcss_config_created_while_down_compiles_again() {
    a_change_while_down_compiles_again(false, |app| {
        app.write(&[(".postcssrc", "{}")]);
    })
    .await;
}

/// The entry stamps the toolchain's package.json files, by their real path
/// (the fixture's): a package upgraded in place is a change.
async fn the_entry_stamps_the_toolchain(postcss: bool, expected: &[&str]) {
    require_fixture!("tailwindcss", "@tailwindcss", "postcss");
    let app = app(postcss);
    if !own_cache(&app) {
        return;
    }
    primed(&app).await;
    let bytes = entry(&app);
    let json: serde_json::Value = serde_json::from_slice(&bytes[65..]).unwrap();
    let stamped: Vec<String> = json["stamps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["path"].as_str().unwrap().to_string())
        .collect();
    for pkg in expected {
        let real = crate::fixture(pkg).unwrap().join("package.json");
        assert!(
            stamped.contains(&real.display().to_string()),
            "{pkg}: {stamped:#?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_v4_entry_stamps_the_toolchain() {
    the_entry_stamps_the_toolchain(
        false,
        &["tailwindcss", "@tailwindcss/node", "@tailwindcss/oxide"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_postcss_entry_stamps_the_toolchain() {
    the_entry_stamps_the_toolchain(true, &["postcss", "@tailwindcss/postcss", "tailwindcss"]).await;
}

/// Two sheets in one app are two entries, each read back.
#[tokio::test(flavor = "multi_thread")]
async fn two_sheets_are_two_entries() {
    require_fixture!("tailwindcss", "@tailwindcss", "postcss");
    let app = app(false);
    if !own_cache(&app) {
        return;
    }
    app.write(&[(
        "src/other.css",
        "@import \"tailwindcss\";\n.other { color: red }\n",
    )]);
    let server = app.serve().await;
    let _listening = server.listen().await;
    let a = server.text(SHEET).await;
    let b = server.text("/src/other.css?direct").await;
    assert_ne!(a, b);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while entries(&app).len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "two entries written"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(server);
    unlink_toolchain(&app, false);
    let server = app.serve().await;
    let _listening = server.listen().await;
    assert_eq!(server.text(SHEET).await, a);
    assert_eq!(server.text("/src/other.css?direct").await, b);
}
