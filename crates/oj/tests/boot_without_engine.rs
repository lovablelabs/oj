// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A plain React app whose config is a function of
//! `mode` (`react()` and `componentTagger()` behind a guard, `.filter(Boolean)`,
//! an alias, `resolve.dedupe`, `server.hmr.overlay`) boots `oj dev` with no
//! JS engine at all: the config is read in Rust and every plugin is oj's own.
//!
//! Runs on e2e/fixtures/react-app's install (vite 8.3.8, plugin-react
//! 6.0.5, lovable-tagger); skips without it unless `OJ_REQUIRE_FIXTURES`.

#[allow(dead_code)]
mod start_app;

use std::path::{Path, PathBuf};

use start_app::Server;

fn fixture() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/react-app")
        .canonicalize()
        .unwrap();
    if dir.join("node_modules/lovable-tagger").is_dir() {
        return Some(dir);
    }
    assert!(
        std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
        "OJ_REQUIRE_FIXTURES is set but the react-app fixture is not installed"
    );
    eprintln!("skipping: npm ci --prefix e2e/fixtures/react-app");
    None
}

/// A private copy of the fixture's sources (its config included), with its
/// node_modules linked in, so what oj writes stays in the copy.
fn app(name: &str) -> Option<start_app::App> {
    let fixture = fixture()?;
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("oj-react-app-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    for file in [
        "package.json",
        "index.html",
        "tsconfig.json",
        "vite.config.ts",
    ] {
        std::fs::copy(fixture.join(file), root.join(file)).unwrap();
    }
    for file in ["src/main.tsx", "src/App.tsx"] {
        std::fs::copy(fixture.join(file), root.join(file)).unwrap();
    }
    std::os::unix::fs::symlink(fixture.join("node_modules"), root.join("node_modules")).unwrap();
    Some(start_app::App(root))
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

#[test]
fn a_plain_react_app_boots_with_no_engine_and_no_plugin_host() {
    let Some(app) = app("no-engine") else {
        return;
    };
    let root = app.0.clone();
    // A fresh app: no extraction cache to hit, so a boot without the reader
    // would run the engine.
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let out = server.output();
    assert!(
        out.contains("vite-extract static (no engine)"),
        "the config was not read in Rust:\n{out}"
    );
    for engine in [
        "vite-extract static declined",
        "cache miss (engine ran)",
        "cache hit",
    ] {
        assert!(!out.contains(engine), "{engine}:\n{out}");
    }
    assert!(
        out.contains("(plugins) none active in vite.config; served natively"),
        "a plugin was left to host:\n{out}"
    );

    let (status, page) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{page}");
    assert!(page.contains("/src/main.tsx"), "{page}");
    // The tagger listed in the config: oj's own source tags, on the served
    // module, with no plugin run for them.
    let (status, module) = server.request("GET", "/src/App.tsx", &[]);
    assert_eq!(status, 200, "{module}");
    assert!(
        module.contains("\"data-tsd-source\": \"/src/App.tsx:"),
        "the source tags are not on:\n{module}"
    );
    // The page's own module serves from the read config too.
    let (status, main) = server.request("GET", "/src/main.tsx", &[]);
    assert_eq!(status, 200, "{main}");
    assert!(main.contains("react-dom"), "{main}");

    // Extraction runs in a child process either way, so the log line above is
    // what says the config was read with no engine; the server's own threads
    // say no plugin host (and no CSS engine, the app having no stylesheet)
    // started in it.
    if cfg!(target_os = "linux") {
        let names = thread_names(server.pid());
        assert!(!names.is_empty(), "no threads read for the server");
        let engine: Vec<_> = names
            .iter()
            .filter(|name| {
                name.starts_with("oj-js") || name.starts_with("V8 ") || name.contains("deno")
            })
            .collect();
        assert!(
            engine.is_empty(),
            "a JS engine runs in the server: {engine:?}\n{}",
            server.output()
        );
    }
}

/// The same app, its config beyond the reader (an env read): the engine
/// evaluates it, and the plugin host is still not started, since the plugins
/// are oj's own. The guard against a reader that reads too much.
#[test]
fn a_config_beyond_the_reader_still_evaluates_on_the_engine() {
    let Some(app) = app("engine") else {
        return;
    };
    let root = app.0.clone();
    let config = std::fs::read_to_string(root.join("vite.config.ts")).unwrap();
    std::fs::write(
        root.join("vite.config.ts"),
        config.replace("port: 8080,", "port: Number(process.env.PORT ?? 8080),"),
    )
    .unwrap();
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let out = server.output();
    assert!(
        out.contains("vite-extract static declined: config is outside the literal shape"),
        "{out}"
    );
    assert!(out.contains("cache miss (engine ran)"), "{out}");
    assert!(
        out.contains("(plugins) none active in vite.config; served natively"),
        "{out}"
    );
    let (status, module) = server.request("GET", "/src/App.tsx", &[]);
    assert_eq!(status, 200, "{module}");
    assert!(
        module.contains("\"data-tsd-source\": \"/src/App.tsx:"),
        "{module}"
    );
}
