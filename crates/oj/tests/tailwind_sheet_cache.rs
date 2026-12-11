// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A Tailwind 3 app's sheet across two `oj dev` boots: the first compiles it
//! through PostCSS on the CSS engine and keeps it in `.oj-cache`; the second
//! serves the same bytes from there, with no engine spawned in the server at
//! all (the app has no vite.config to evaluate), which on Linux its
//! threads show; a source edit between boots compiles again.
//!
//! The app is the plain Tailwind 3 layout (`tailwind.config.ts` with
//! content globs, `postcss.config.js` with tailwindcss and autoprefixer), on
//! the e2e/fixtures/tailwind-v3 install.

#[allow(dead_code)]
mod start_app;

use std::path::{Path, PathBuf};

use start_app::Server;

fn fixture() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../e2e/fixtures/tailwind-v3");
    if !dir.join("node_modules/tailwindcss/package.json").exists() {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "OJ_REQUIRE_FIXTURES is set but e2e/fixtures/tailwind-v3 is not installed"
        );
        eprintln!("skipping: e2e/fixtures/tailwind-v3 is not installed");
        return None;
    }
    Some(dir.canonicalize().unwrap())
}

fn component(class: &str) -> String {
    format!("export const App = () => <h1 className=\"{class}\">hi</h1>;\n")
}

/// A Tailwind 3 app in the temp dir, its node_modules the fixture's.
fn app(name: &str) -> Option<PathBuf> {
    let fixture = fixture()?;
    let root = std::env::temp_dir().join(format!("oj-tw3-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    let root = root.canonicalize().unwrap();
    let files: &[(&str, String)] = &[
        (
            "package.json",
            r#"{"name":"tw3-app","version":"1.0.0","type":"module"}"#.into(),
        ),
        (
            "postcss.config.js",
            "export default { plugins: { tailwindcss: {}, autoprefixer: {} } };\n".into(),
        ),
        (
            "tailwind.config.ts",
            "export default { content: [\"./src/**/*.{ts,tsx}\"], theme: { extend: {} }, plugins: [] };\n"
                .into(),
        ),
        (
            "index.html",
            "<!doctype html><html><head><title>t</title><link rel=\"stylesheet\" href=\"/src/index.css\"></head><body><div id=\"root\"></div><script type=\"module\" src=\"/src/main.tsx\"></script></body></html>".into(),
        ),
        (
            "src/index.css",
            "@tailwind base;\n@tailwind components;\n@tailwind utilities;\n".into(),
        ),
        ("src/main.tsx", "import \"./index.css\";\nexport {};\n".into()),
        ("src/App.tsx", component("underline")),
    ];
    for (rel, body) in files {
        std::fs::write(root.join(rel), body).unwrap();
    }
    std::os::unix::fs::symlink(fixture.join("node_modules"), root.join("node_modules")).unwrap();
    Some(root)
}

/// The threads of a process, by name (Linux).
fn thread_names(pid: u32) -> Vec<String> {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    tasks
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("comm")).ok())
        .map(|name| name.trim().to_string())
        .collect()
}

fn engine_threads(pid: u32) -> Vec<String> {
    thread_names(pid)
        .into_iter()
        .filter(|name| name.starts_with("V8 ") || name.starts_with("oj-js"))
        .collect()
}

fn sheet(server: &Server) -> String {
    let (status, css) = server.request("GET", "/src/index.css?direct", &[]);
    assert_eq!(status, 200, "{css}");
    css
}

#[test]
fn the_second_boot_serves_the_sheet_from_the_cache_with_no_engine() {
    let Some(root) = app("cache") else {
        return;
    };
    let env = [("DEBUG", "oj:boot")];

    let first = Server::oj_dev_with(&root, &env);
    let css = sheet(&first);
    assert!(css.contains(".underline"), "{css}");
    assert!(css.contains("-webkit-"), "autoprefixer ran:\n{css}");
    // The entry is written off the request, after the compile.
    let dir = root.join(".oj-cache/v1/css-sheets");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0) == 0 {
        assert!(std::time::Instant::now() < deadline, "no entry written");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let out = first.output();
    assert!(
        out.contains("tailwind sheet /src/index.css compiled (engine)"),
        "{out}"
    );
    if cfg!(target_os = "linux") {
        assert!(
            !engine_threads(first.pid()).is_empty(),
            "the first boot compiled on no engine?"
        );
    }
    drop(first);

    let second = Server::oj_dev_with(&root, &env);
    assert_eq!(sheet(&second), css, "the cached sheet, verbatim");
    let (status, module) = second.request("GET", "/src/index.css", &[]);
    assert_eq!(status, 200, "{module}");
    assert!(module.contains("__oj_updateStyle"), "{module}");
    let out = second.output();
    assert!(
        out.contains("tailwind sheet /src/index.css from cache (no engine)"),
        "{out}"
    );
    assert!(!out.contains("compiled (engine)"), "{out}");
    if cfg!(target_os = "linux") {
        let names = thread_names(second.pid());
        assert!(!names.is_empty(), "no threads read for the server");
        assert!(
            engine_threads(second.pid()).is_empty(),
            "an engine thread in the server: {names:?}\n{out}"
        );
    }
    drop(second);

    // A class added to a scanned source between boots: compiled again.
    std::thread::sleep(std::time::Duration::from_millis(50));
    std::fs::write(root.join("src/App.tsx"), component("underline italic")).unwrap();
    let third = Server::oj_dev_with(&root, &env);
    let css = sheet(&third);
    assert!(
        css.contains(".italic") && css.contains(".underline"),
        "{css}"
    );
    let out = third.output();
    assert!(
        out.contains(&format!(
            "cache miss: the files under {}/**/*.tsx changed",
            root.join("src").display()
        )) || out.contains(&format!(
            "cache miss: {} changed",
            root.join("src/App.tsx").display()
        )),
        "{out}"
    );
    assert!(out.contains("compiled (engine)"), "{out}");
}
