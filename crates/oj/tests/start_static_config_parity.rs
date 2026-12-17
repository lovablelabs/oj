// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! oj reads a TanStack Start app's vite.config in Rust when it is the config
//! package's `defineConfig()` (oj_server's static_start_config) instead of
//! evaluating it with Vite on a JS engine. Its output must equal the
//! engine's, field for field, or a boot without an engine serves a different
//! config; but for what the reader knows of the pinned packages and the
//! engine cannot ([`reader_facts`]). Runs against
//! e2e/fixtures/start-config-package's install (`npm ci` there); skips
//! without it unless `OJ_REQUIRE_FIXTURES` is set.
//!
//! The env the config reads (the sandbox flags, the Supabase vars, a shell
//! `VITE_` var) is a process-wide snapshot to oj, so each shape runs in a
//! child of this test binary with the env set (`OJ_PARITY_SHAPE`).
//!
//! The canary fixture (`OJ_TANSTACK_CANARY_FIXTURE`, see tanstack_canary) has
//! the plain shape read on its install too: equal to the engine, or declined
//! with a line naming the package and version the reader does not know.

mod tanstack_canary;

use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/start-config-package")
        .canonicalize()
        .unwrap();
    if dir.join("node_modules/vite").is_dir() {
        return Some(dir);
    }
    assert!(
        std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
        "OJ_REQUIRE_FIXTURES is set but the start-config-package fixture is not installed"
    );
    eprintln!("skipping: npm ci --prefix e2e/fixtures/start-config-package");
    None
}

fn engine_via_subprocess() {
    oj_server::plugins::engine_jobs_via_subprocess(PathBuf::from(env!("CARGO_BIN_EXE_oj")));
}

/// An app at `dir/app` using the fixture's node_modules and sources, with
/// this config.
fn app(fixture: &Path, dir: &Path, config: &str) -> (PathBuf, PathBuf) {
    let root = dir.join("app");
    std::fs::create_dir_all(&root).unwrap();
    for file in ["package.json", "tsconfig.json", ".env", ".env.development"] {
        std::fs::copy(fixture.join(file), root.join(file)).unwrap();
    }
    std::os::unix::fs::symlink(fixture.join("node_modules"), root.join("node_modules")).unwrap();
    copy_dir(&fixture.join("src"), &root.join("src"));
    std::fs::write(root.join("vite.config.ts"), config).unwrap();
    let root = root.canonicalize().unwrap();
    let vite = root.join("vite.config.ts");
    (root, vite)
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The app's `node_modules` made ready to shadow `name`: the symlink to the
/// fixture's gives way to a directory of symlinks to each of its entries but
/// that package (a scoped package's scope gets the same treatment one level
/// down), so what the caller puts at the returned path is found from the
/// root before the fixture's copy.
fn shadow_path(root: &Path, fixture: &Path, name: &str) -> PathBuf {
    let modules = root.join("node_modules");
    std::fs::remove_file(&modules).unwrap();
    std::fs::create_dir(&modules).unwrap();
    let link_all_but = |from: &Path, to: &Path, skip: &str| {
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name() == skip {
                continue;
            }
            std::os::unix::fs::symlink(entry.path(), to.join(entry.file_name())).unwrap();
        }
    };
    let fixture_modules = fixture.join("node_modules");
    let shadow = match name.split_once('/') {
        Some((scope, package)) => {
            link_all_but(&fixture_modules, &modules, scope);
            let scope_dir = modules.join(scope);
            std::fs::create_dir(&scope_dir).unwrap();
            link_all_but(&fixture_modules.join(scope), &scope_dir, package);
            scope_dir.join(package)
        }
        None => {
            link_all_but(&fixture_modules, &modules, name);
            modules.join(name)
        }
    };
    shadow
}

/// `name` shadowed by a directory holding this package.json alone.
fn shadow_package(root: &Path, fixture: &Path, name: &str, package_json: &str) {
    let shadow = shadow_path(root, fixture, name);
    std::fs::create_dir_all(&shadow).unwrap();
    std::fs::write(shadow.join("package.json"), package_json).unwrap();
}

const CONFIG_PACKAGE: &str = "@lovable.dev/vite-tanstack-config";

/// The installed config package under this version, in its package.json
/// alone: the reader goes by that file's version, and by its dependencies
/// for the framework crawl, and reads nothing else of the package. For a
/// version the reader declines, where no engine runs.
fn relabel_config_package(root: &Path, fixture: &Path, version: &str) {
    let manifest = fixture
        .join("node_modules")
        .join(CONFIG_PACKAGE)
        .join("package.json");
    let mut json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(manifest).unwrap()).unwrap();
    json["version"] = serde_json::Value::String(version.to_string());
    shadow_package(
        root,
        fixture,
        CONFIG_PACKAGE,
        &serde_json::to_string_pretty(&json).unwrap(),
    );
}

/// The config package at this version, the real one: the fixture's
/// `versions` workspace installs each older version the reader takes under
/// an npm alias (`vite-tanstack-config-<version>`), and the app's
/// `node_modules/@lovable.dev/vite-tanstack-config` becomes a symlink to
/// it, so the engine evaluates that version's code and the reader reads its
/// package.json. The fixture's own install (2.31.0) needs no link.
fn install_config_package(root: &Path, fixture: &Path, version: &str) {
    let alias = fixture
        .join("node_modules")
        .join(format!("vite-tanstack-config-{version}"));
    let installed = std::fs::read_to_string(alias.join("package.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|json| json["version"].as_str().map(str::to_string));
    assert_eq!(
        installed.as_deref(),
        Some(version),
        "the fixture's versions workspace installs {CONFIG_PACKAGE} {version} at {}",
        alias.display()
    );
    let shadow = shadow_path(root, fixture, CONFIG_PACKAGE);
    std::os::unix::fs::symlink(alias, shadow).unwrap();
}

fn both(root: &Path, vite: &Path) -> (Option<serde_json::Value>, serde_json::Value) {
    let (read, evaluated) = oj_server::plugins::static_and_engine_extraction(root, vite);
    (
        read,
        strip(evaluated.expect("the engine evaluates the config")),
    )
}

/// What the reader says that the engine's evaluation cannot: that a dev
/// server does every listed plugin's work itself (`activePlugins` 0, where
/// the engine counts the plugins a host would run), and a sandbox's Supabase
/// values as the ssr environment's define (the engine lists the plugin that
/// rewrites the reads). Taken off the reader's output, so the rest compares
/// field for field, and returned to be checked on their own: the reader's
/// count and define.
fn reader_facts(
    read: &mut serde_json::Value,
    evaluated: &serde_json::Value,
) -> (u64, serde_json::Value) {
    let active = read["activePlugins"]
        .as_u64()
        .expect("the reader counts the plugins");
    read["activePlugins"] = evaluated["activePlugins"].clone();
    // The reader alone says whether the dev server stands in for
    // vite-tsconfig-paths (no host to run it): the plugin listed and no
    // plugin active. An engine evaluation always has a host.
    if let Some(resolve) = read["resolve"].as_object_mut() {
        if let Some(stand_in) = resolve.remove("tsconfigPathsStandIn") {
            let listed = evaluated["resolve"]["tsconfigPathsPlugin"] == true;
            assert_eq!(stand_in, listed && active == 0, "tsconfigPathsStandIn");
        }
        // The plugin's `projects` option, for the stand-in: a list only
        // when the plugin is listed with one.
        if let Some(projects) = resolve.remove("tsconfigPathsProjects") {
            let listed = evaluated["resolve"]["tsconfigPathsPlugin"] == true;
            assert!(
                projects.is_null() || (listed && projects.is_array()),
                "tsconfigPathsProjects: {projects}"
            );
        }
    }
    let define = read["environments"]["ssr"]
        .as_object_mut()
        .and_then(|ssr| ssr.remove("define"))
        .unwrap_or(serde_json::Value::Null);
    (active, define)
}

/// The ssr define the reader writes for the Supabase values this process's
/// env sets (a sandbox's), as JSON text each.
fn supabase_define(sandbox: bool) -> serde_json::Value {
    let mut define = serde_json::Map::new();
    if sandbox {
        for (browser, server) in [
            ("VITE_SUPABASE_URL", "SUPABASE_URL"),
            ("VITE_SUPABASE_PUBLISHABLE_KEY", "SUPABASE_PUBLISHABLE_KEY"),
            ("VITE_SUPABASE_ANON_KEY", "SUPABASE_ANON_KEY"),
        ] {
            if let Some(value) = std::env::var(server).ok().filter(|v| !v.is_empty()) {
                define.insert(
                    format!("import.meta.env.{browser}"),
                    serde_json::Value::String(serde_json::to_string(&value).unwrap()),
                );
            }
        }
    }
    if define.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::Object(define)
    }
}

/// The engine's output without what it records for the cache.
fn strip(mut evaluated: serde_json::Value) -> serde_json::Value {
    let fields = evaluated.as_object_mut().unwrap();
    fields.remove("__deps");
    fields.remove("__depsTruncated");
    fields.remove("__envReads");
    fields.remove("__envProbed");
    fields.remove("__envListed");
    fields.remove("__envEnumerated");
    fields.remove("__envPrefixes");
    // The deps configHash inputs, for the pre-seed stamp.
    fields.remove("__pluginNames");
    fields.remove("__stderr");
    evaluated
}

/// The fixture's own config, in place, read both ways.
#[test]
fn the_fixture_app_read_in_rust_equals_the_engine_evaluation() {
    let Some(fixture) = fixture() else {
        return;
    };
    engine_via_subprocess();
    let (read, evaluated) = both(&fixture, &fixture.join("vite.config.ts"));
    let mut read = read.unwrap_or_else(|| {
        panic!(
            "Rust declines the fixture's config: {}",
            oj_server::plugins::static_extraction_declined(
                &fixture,
                &fixture.join("vite.config.ts")
            )
            .unwrap_or_default()
        )
    });
    let (active, define) = reader_facts(&mut read, &evaluated);
    assert_eq!(read, evaluated);
    assert_eq!(evaluated["activePlugins"], 42);
    assert_eq!(active, 0, "the dev server does every plugin's work itself");
    assert_eq!(define, serde_json::Value::Null);
    assert_eq!(
        evaluated["reactRefresh"], true,
        "the package's plugin-react"
    );
    assert_eq!(
        evaluated["sourceTags"]["ignoreReactThree"], true,
        "the package's source-tags plugin is oj's, with its react-three ignore"
    );
    assert_eq!(evaluated["editorHmrGate"], false);
    assert_eq!(
        evaluated["define"]["import.meta.env.VITE_EXPANDED"], "\"overridden-by-mode/app\"",
        "the .env files, merged then expanded"
    );
    assert!(
        evaluated["define"]
            .get("import.meta.env.SECRET_TOKEN")
            .is_none(),
        "an unprefixed var stays out of define"
    );
}

/// Each env the config package selects a shape by, in a child with that env.
#[test]
fn each_env_shape_read_in_rust_equals_the_engine_evaluation() {
    if fixture().is_none() {
        return;
    }
    // A shape named `<version>:<env>` installs that config package version
    // first (`install_config_package`); the rest run the fixture's 2.31.0.
    let shapes: &[(&str, &[(&str, &str)])] = &[
        ("plain", &[("VITE_FROM_SHELL", "shell")]),
        ("sandbox", &[("LOVABLE_SANDBOX", "1")]),
        (
            "sandbox-supabase",
            &[
                ("DEV_SERVER__PROJECT_PATH", "/p"),
                ("SUPABASE_URL", "http://127.0.0.1:54321"),
            ],
        ),
        // The dev server carries the bridge, the assets proxy, both: the
        // package leaves each out (the bridge from 2.29.0, both from 2.30.0;
        // the fixture's 2.31.0 as 2.30.0).
        (
            "sandbox-native-bridge",
            &[
                ("LOVABLE_SANDBOX", "1"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
            ],
        ),
        (
            "sandbox-native-both",
            &[
                ("LOVABLE_SANDBOX", "1"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        // Outside a sandbox there is no bridge to leave out; the assets
        // proxy is a plugin of every serve.
        (
            "native-assets",
            &[
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        (
            "plain-native-bridge",
            &[("LOVABLE_DEV_SERVER_BRIDGE", "native")],
        ),
        ("plain-native-assets", &[("LOVABLE_ASSETS_PROXY", "native")]),
        (
            "sandbox-native-assets",
            &[("LOVABLE_SANDBOX", "1"), ("LOVABLE_ASSETS_PROXY", "native")],
        ),
        // The sandbox by its other variable, with the Supabase plugin on top.
        (
            "sandbox-supabase-native-both",
            &[
                ("DEV_SERVER__PROJECT_PATH", "/p"),
                ("SUPABASE_ANON_KEY", "anon"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        // That variable empty is no sandbox: the assets proxy alone goes.
        (
            "project-path-empty-native-both",
            &[
                ("DEV_SERVER__PROJECT_PATH", ""),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        // Only the value `native`, as written, says the dev server carries
        // the work.
        (
            "sandbox-markers-not-native",
            &[
                ("LOVABLE_SANDBOX", "1"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "1"),
                ("LOVABLE_ASSETS_PROXY", "true"),
            ],
        ),
        (
            "sandbox-markers-empty",
            &[
                ("LOVABLE_SANDBOX", "1"),
                ("LOVABLE_DEV_SERVER_BRIDGE", ""),
                ("LOVABLE_ASSETS_PROXY", ""),
            ],
        ),
        (
            "sandbox-markers-cased",
            &[
                ("LOVABLE_SANDBOX", "1"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "NATIVE"),
                ("LOVABLE_ASSETS_PROXY", " native"),
            ],
        ),
        // The older versions the reader takes, each the real package
        // (`install_config_package`), read both ways: before 2.29.0 the
        // markers mean nothing to the package, 2.29.0 leaves the bridge out
        // and keeps the assets proxy, 2.30.0 and 2.30.1 leave both out as
        // 2.31.0 does (2.30.1 adds a plugin to the nitro environment of a
        // build only, 2.31.0 minifies a build's server only).
        ("2.28.0:plain", &[("VITE_FROM_SHELL", "shell")]),
        (
            "2.28.0:sandbox-native-both",
            &[
                ("LOVABLE_SANDBOX", "1"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        (
            "2.28.0:native-assets",
            &[
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        ("2.28.1:plain", &[("VITE_FROM_SHELL", "shell")]),
        (
            "2.28.1:sandbox-native-both",
            &[
                ("LOVABLE_SANDBOX", "1"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        ("2.29.0:plain", &[("VITE_FROM_SHELL", "shell")]),
        (
            "2.29.0:sandbox-native-both",
            &[
                ("LOVABLE_SANDBOX", "1"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        (
            "2.29.0:native-assets",
            &[
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        (
            "2.29.0:sandbox-native-assets",
            &[("LOVABLE_SANDBOX", "1"), ("LOVABLE_ASSETS_PROXY", "native")],
        ),
        (
            "2.29.0:sandbox-supabase-native-both",
            &[
                ("DEV_SERVER__PROJECT_PATH", "/p"),
                ("SUPABASE_URL", "http://127.0.0.1:54321"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        ("2.30.0:plain", &[("VITE_FROM_SHELL", "shell")]),
        (
            "2.30.0:sandbox-native-bridge",
            &[
                ("LOVABLE_SANDBOX", "1"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
            ],
        ),
        (
            "2.30.0:sandbox-native-both",
            &[
                ("LOVABLE_SANDBOX", "1"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        (
            "2.30.0:native-assets",
            &[
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        (
            "2.30.0:sandbox-native-assets",
            &[("LOVABLE_SANDBOX", "1"), ("LOVABLE_ASSETS_PROXY", "native")],
        ),
        (
            "2.30.0:sandbox-supabase-native-both",
            &[
                ("DEV_SERVER__PROJECT_PATH", "/p"),
                ("SUPABASE_URL", "http://127.0.0.1:54321"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        ("2.30.1:plain", &[("VITE_FROM_SHELL", "shell")]),
        (
            "2.30.1:sandbox-native-bridge",
            &[
                ("LOVABLE_SANDBOX", "1"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
            ],
        ),
        (
            "2.30.1:sandbox-native-both",
            &[
                ("LOVABLE_SANDBOX", "1"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        (
            "2.30.1:native-assets",
            &[
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
        (
            "2.30.1:sandbox-native-assets",
            &[("LOVABLE_SANDBOX", "1"), ("LOVABLE_ASSETS_PROXY", "native")],
        ),
        (
            "2.30.1:sandbox-supabase-native-both",
            &[
                ("DEV_SERVER__PROJECT_PATH", "/p"),
                ("SUPABASE_URL", "http://127.0.0.1:54321"),
                ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
                ("LOVABLE_ASSETS_PROXY", "native"),
            ],
        ),
    ];
    for &(shape, vars) in shapes {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "shape_case", "--nocapture", "--include-ignored"])
            .env("OJ_PARITY_SHAPE", shape)
            .env_remove("LOVABLE_SANDBOX")
            .env_remove("DEV_SERVER__PROJECT_PATH")
            .env_remove("SUPABASE_URL")
            .env_remove("SUPABASE_PUBLISHABLE_KEY")
            .env_remove("SUPABASE_ANON_KEY")
            .env_remove("LOVABLE_DEV_SERVER_BRIDGE")
            .env_remove("LOVABLE_ASSETS_PROXY");
        for (key, value) in vars {
            child.env(key, value);
        }
        let out = child.output().unwrap();
        assert!(
            out.status.success(),
            "shape {shape}:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// One shape, under the env the driver set. Runs only from the driver.
#[test]
#[ignore]
fn shape_case() {
    let shape = std::env::var("OJ_PARITY_SHAPE").expect("run from the driver test");
    let fixture = fixture().expect("the driver checked the fixture");
    engine_via_subprocess();
    let dir = tempfile::tempdir().unwrap();
    let (root, vite) = app(
        &fixture,
        dir.path(),
        "import { defineConfig } from \"@lovable.dev/vite-tanstack-config\";\n\nexport default defineConfig({\n  tanstackStart: { server: { entry: \"server\" } },\n});\n",
    );
    let (version, env) = match shape.split_once(':') {
        Some((version, env)) => {
            install_config_package(&root, &fixture, version);
            (version, env)
        }
        None => ("2.31.0", shape.as_str()),
    };
    let (read, evaluated) = both(&root, &vite);
    let mut read = read.unwrap_or_else(|| {
        panic!(
            "Rust declines the config: {}",
            oj_server::plugins::static_extraction_declined(&root, &vite).unwrap_or_default()
        )
    });
    let (active, define) = reader_facts(&mut read, &evaluated);
    assert_eq!(read, evaluated, "shape {shape}");
    let plugins = match (version, env) {
        // No marker: the same under every version.
        (_, "plain") => 42,
        (_, "sandbox") => 44,
        (_, "sandbox-supabase") => 45,
        // A marker no version reads: the bridge's outside a sandbox, a
        // value other than `native`.
        (_, "plain-native-bridge") => 42,
        (_, "sandbox-markers-not-native" | "sandbox-markers-empty") => 44,
        (_, "sandbox-markers-cased") => 44,
        // From 2.30.0 the package leaves the bridge out of a sandbox and
        // the assets proxy out of every serve; 2.30.1 and 2.31.0 list the
        // same plugins in a serve.
        ("2.30.0" | "2.30.1" | "2.31.0", "sandbox-native-bridge") => 43,
        ("2.30.0" | "2.30.1" | "2.31.0", "sandbox-native-both") => 42,
        ("2.30.0" | "2.30.1" | "2.31.0", "sandbox-native-assets") => 43,
        ("2.30.0" | "2.30.1" | "2.31.0", "sandbox-supabase-native-both") => 43,
        ("2.30.0" | "2.30.1" | "2.31.0", "native-assets" | "plain-native-assets") => 41,
        ("2.30.0" | "2.30.1" | "2.31.0", "project-path-empty-native-both") => 41,
        // Before 2.29.0 the markers mean nothing to the package.
        ("2.28.0" | "2.28.1", "sandbox-native-both") => 44,
        ("2.28.0", "native-assets") => 42,
        // 2.29.0 leaves the bridge out, the assets proxy stays.
        ("2.29.0", "sandbox-native-both") => 43,
        ("2.29.0", "native-assets") => 42,
        ("2.29.0", "sandbox-native-assets") => 44,
        ("2.29.0", "sandbox-supabase-native-both") => 44,
        other => panic!("unknown shape {other:?}"),
    };
    let sandbox = env.starts_with("sandbox");
    assert_eq!(evaluated["activePlugins"], plugins, "shape {shape}");
    // The reader: no host at all, unless a sandbox's dev-server bridge is
    // still the package's (the env does not say the dev server carries it).
    let bridge_native = std::env::var("LOVABLE_DEV_SERVER_BRIDGE").as_deref() == Ok("native");
    let host_kept = sandbox && !bridge_native;
    assert_eq!(
        active,
        if host_kept { plugins } else { 0 },
        "the reader's count, shape {shape}"
    );
    assert_eq!(define, supabase_define(sandbox), "shape {shape}");
    assert_eq!(evaluated["editorHmrGate"], sandbox, "shape {shape}");
    assert_eq!(
        evaluated["serverFlags"]["strictPort"], sandbox,
        "shape {shape}"
    );
    if env == "plain" {
        assert_eq!(
            evaluated["define"]["import.meta.env.VITE_FROM_SHELL"], "\"shell\"",
            "shape {shape}"
        );
    }
    // The symlinked node_modules: the entries and the crawl go by real paths.
    let client = evaluated["alias"]["virtual:tanstack-start-client-entry"]
        .as_str()
        .unwrap();
    assert!(
        client.starts_with(fixture.to_str().unwrap()),
        "react-start's default client entry by its real path: {client}"
    );
    assert_eq!(
        evaluated["alias"]["#tanstack-router-entry"],
        root.join("src/router.tsx").to_str().unwrap()
    );
}

/// An app whose entries differ from the fixture's: a client entry of its
/// own, no start entry, a server entry under another name, read both ways.
#[test]
fn the_entry_files_present_decide_the_aliases_like_start() {
    let Some(fixture) = fixture() else {
        return;
    };
    engine_via_subprocess();
    let dir = tempfile::tempdir().unwrap();
    let (root, vite) = app(
        &fixture,
        dir.path(),
        "import { defineConfig } from \"@lovable.dev/vite-tanstack-config\";\nexport default defineConfig({ tanstackStart: { server: { entry: \"entry.server\" } } });\n",
    );
    std::fs::write(root.join("src/client.tsx"), "export {};\n").unwrap();
    std::fs::rename(root.join("src/server.ts"), root.join("src/entry.server.ts")).unwrap();
    std::fs::remove_file(root.join("src/start.ts")).unwrap();
    // A directory of an entry's name is passed over, as Node's resolution refuses it.
    std::fs::create_dir(root.join("src/router")).unwrap();
    let (read, evaluated) = both(&root, &vite);
    let mut read = read.unwrap_or_else(|| {
        panic!(
            "Rust declines the config: {}",
            oj_server::plugins::static_extraction_declined(&root, &vite).unwrap_or_default()
        )
    });
    let (active, define) = reader_facts(&mut read, &evaluated);
    assert_eq!(read, evaluated);
    assert_eq!((active, define), (0, serde_json::Value::Null));
    let alias = &evaluated["alias"];
    assert_eq!(
        alias["virtual:tanstack-start-client-entry"],
        root.join("src/client.tsx").to_str().unwrap()
    );
    assert_eq!(
        alias["virtual:tanstack-start-server-entry"],
        root.join("src/entry.server.ts").to_str().unwrap()
    );
    assert!(
        alias["#tanstack-start-entry"]
            .as_str()
            .unwrap()
            .ends_with("/default-entry/start.ts"),
        "react-start's default start entry: {}",
        alias["#tanstack-start-entry"]
    );
    assert_eq!(
        alias["#tanstack-router-entry"],
        root.join("src/router.tsx").to_str().unwrap()
    );
    assert_eq!(
        evaluated["optimizeDeps"]["entries"][0],
        root.join("src/client.tsx").to_str().unwrap()
    );
}

/// What the reader leaves to the engine: a config outside the shape, a
/// router config file, no router entry, another package version.
#[test]
fn what_the_reader_declines_goes_to_the_engine() {
    let Some(fixture) = fixture() else {
        return;
    };
    engine_via_subprocess();
    let package = "import { defineConfig } from \"@lovable.dev/vite-tanstack-config\";\nexport default defineConfig();\n";

    let declined = |root: &Path, vite: &Path| {
        let read = oj_server::plugins::static_extraction(root, vite);
        assert!(read.is_none(), "Rust must decline {}", vite.display());
        oj_server::plugins::static_extraction_declined(root, vite).unwrap()
    };

    let dir = tempfile::tempdir().unwrap();
    let (root, vite) = app(
        &fixture,
        dir.path(),
        "import { defineConfig } from \"@lovable.dev/vite-tanstack-config\";\nexport default defineConfig({ nitro: false });\n",
    );
    assert!(declined(&root, &vite).contains("outside the config package shape"));
    let (_, evaluated) = both(&root, &vite);
    assert_eq!(
        evaluated["activePlugins"], 42,
        "the engine reads it as before"
    );

    let dir = tempfile::tempdir().unwrap();
    let (root, vite) = app(&fixture, dir.path(), package);
    // The router generator merges the file under what Start passes it; which
    // keys survive is its schema's business, so the engine decides.
    std::fs::write(
        root.join("tsr.config.json"),
        "{ \"quoteStyle\": \"double\" }\n",
    )
    .unwrap();
    assert!(declined(&root, &vite).contains("tsr.config.json"));
    let (_, evaluated) = both(&root, &vite);
    assert_eq!(
        evaluated["activePlugins"], 42,
        "the engine reads it as before"
    );

    let dir = tempfile::tempdir().unwrap();
    let (root, vite) = app(&fixture, dir.path(), package);
    std::fs::remove_file(root.join("src/router.tsx")).unwrap();
    assert!(declined(&root, &vite).contains("no router entry"));

    // Another version of a package the template was taken from: the app's
    // own copy of vite, found from the root before the fixture's.
    let dir = tempfile::tempdir().unwrap();
    let (root, vite) = app(&fixture, dir.path(), package);
    shadow_package(
        &root,
        &fixture,
        "vite",
        "{ \"name\": \"vite\", \"version\": \"8.0.0\" }\n",
    );
    let reason = declined(&root, &vite);
    assert!(
        reason.contains("vite 8.0.0 installed"),
        "the reason names the package and both versions: {reason}"
    );

    // A config package version the reader was not taken from: before the
    // first it accepts, between two, after the last (a patch and a minor).
    // The output may be another one's, so the engine decides.
    for version in ["2.27.3", "2.28.2", "2.30.2", "2.31.1", "2.32.0"] {
        let dir = tempfile::tempdir().unwrap();
        let (root, vite) = app(&fixture, dir.path(), package);
        relabel_config_package(&root, &fixture, version);
        let reason = declined(&root, &vite);
        assert_eq!(
            reason,
            format!(
                "@lovable.dev/vite-tanstack-config {version} installed, \
                 the template is for 2.28.0, 2.28.1, 2.29.0, 2.30.0, 2.30.1 or 2.31.0"
            )
        );
    }
}

/// The reader goes by the installed config package's version: the fixture's
/// package relabelled as each version the table names is read, under the
/// same layout a version it does not name is declined. (What each real
/// version yields is the parity shapes' business: `install_config_package`.)
#[test]
fn the_installed_config_package_version_decides_whether_the_reader_reads() {
    let Some(fixture) = fixture() else {
        return;
    };
    let package = "import { defineConfig } from \"@lovable.dev/vite-tanstack-config\";\nexport default defineConfig();\n";
    for (version, read) in [
        ("2.28.0", true),
        ("2.28.1", true),
        ("2.29.0", true),
        ("2.30.0", true),
        ("2.30.1", true),
        ("2.31.0", true),
        ("2.28.2", false),
        ("2.29.1", false),
        ("2.30.2", false),
        ("2.31.1", false),
        ("2.31.0-rc.1", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (root, vite) = app(&fixture, dir.path(), package);
        relabel_config_package(&root, &fixture, version);
        let declined = oj_server::plugins::static_extraction_declined(&root, &vite);
        assert_eq!(
            oj_server::plugins::static_extraction(&root, &vite).is_some(),
            read,
            "config package {version}: {declined:?}"
        );
        assert_eq!(declined.is_none(), read, "config package {version}");
    }
}

/// A plain `tanstackStart()` config beside the package's: the literal
/// reader reads it and the Start reader fills the template less what the
/// package adds, equal to the engine's evaluation field for field, for
/// each shape of the config.
#[test]
fn a_plain_tanstack_start_config_reads_equal_to_the_engine_evaluation() {
    let Some(fixture) = fixture() else {
        return;
    };
    engine_via_subprocess();
    let bare = "import { tanstackStart } from \"@tanstack/react-start/plugin/vite\";\n\
                import react from \"@vitejs/plugin-react\";\n\
                import { defineConfig } from \"vite\";\n\n\
                export default defineConfig({\n  plugins: [tanstackStart(), react()],\n});\n";
    let listed = "import { defineConfig } from \"vite\";\n\
                  import tsConfigPaths from \"vite-tsconfig-paths\";\n\
                  import tailwindcss from \"@tailwindcss/vite\";\n\
                  import { tanstackStart } from \"@tanstack/react-start/plugin/vite\";\n\
                  import viteReact from \"@vitejs/plugin-react\";\n\n\
                  export default defineConfig({\n  server: { port: 3000 },\n  plugins: [\n    \
                  tsConfigPaths({ projects: [\"./tsconfig.json\"] }),\n    tailwindcss(),\n    \
                  tanstackStart(),\n    viteReact(),\n  ],\n});\n";
    let valued = "import path from \"node:path\";\n\
                  import { tanstackStart } from \"@tanstack/react-start/plugin/vite\";\n\
                  import react from \"@vitejs/plugin-react\";\n\
                  import { defineConfig } from \"vite\";\n\n\
                  export default defineConfig(({ mode }) => ({\n  \
                  server: { host: \"::\", port: 8080, hmr: { overlay: false } },\n  \
                  plugins: [\n    tanstackStart({\n      server: { entry: \"server\" },\n      \
                  importProtection: {\n        behavior: \"error\",\n        \
                  client: { files: [\"**/server/**\"], specifiers: [\"server-only\"] },\n      },\n    }),\n    \
                  mode === \"development\" && react(),\n  ].filter(Boolean),\n  \
                  resolve: {\n    alias: { \"@\": path.resolve(__dirname, \"./src\") },\n    \
                  dedupe: [\"react\", \"react-dom\", \"@tanstack/react-query\"],\n  },\n  \
                  logLevel: \"warn\",\n}));\n";
    // The engine counts the plugins a host would run; the reader says what
    // the dev server leaves to one: nothing, under either import protection
    // behavior.
    for (name, config, active, reader) in [
        ("bare", bare, 26, 0),
        ("listed", listed, 30, 0),
        ("valued", valued, 26, 0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (root, vite) = app(&fixture, dir.path(), config);
        let (read, evaluated) = both(&root, &vite);
        let mut read = read.unwrap_or_else(|| {
            panic!(
                "Rust declines the {name} config: {}",
                oj_server::plugins::static_extraction_declined(&root, &vite).unwrap_or_default()
            )
        });
        let (count, define) = reader_facts(&mut read, &evaluated);
        assert_eq!(read, evaluated, "the {name} config");
        assert_eq!(evaluated["activePlugins"], active, "the {name} config");
        assert_eq!(
            (count, define),
            (reader, serde_json::Value::Null),
            "the {name} config: what the dev server leaves to a host"
        );
        assert_eq!(
            evaluated["sourceTags"],
            serde_json::Value::Null,
            "the {name} config"
        );
        assert_eq!(evaluated["reactRefresh"], true, "the {name} config");
    }
    // What the shapes set, as the engine reads it.
    let dir = tempfile::tempdir().unwrap();
    let (root, vite) = app(&fixture, dir.path(), valued);
    let (_, evaluated) = both(&root, &vite);
    assert_eq!(evaluated["port"], 8080);
    assert_eq!(evaluated["host"], "::");
    assert_eq!(
        evaluated["serverFlags"]["hmr"],
        serde_json::json!({ "overlay": false })
    );
    assert_eq!(evaluated["alias"]["@"], root.join("src").to_str().unwrap());
    assert_eq!(
        evaluated["clientDedupe"],
        serde_json::json!([
            "react",
            "react-dom",
            "@tanstack/react-query",
            "react",
            "react-dom",
            "@tanstack/react-start",
            "@tanstack/react-router"
        ])
    );
    assert_eq!(evaluated["startImportProtection"]["devBehavior"], "error");
    assert_eq!(
        evaluated["startImportProtection"]["client"]["files"],
        serde_json::json!([{ "text": "**/server/**" }])
    );
    assert_eq!(evaluated["resolve"]["tsconfigPathsPlugin"], false);
    assert_eq!(evaluated["css"]["transformer"], "postcss");
    let dir = tempfile::tempdir().unwrap();
    let (root, vite) = app(&fixture, dir.path(), listed);
    let (_, evaluated) = both(&root, &vite);
    assert_eq!(evaluated["port"], 3000);
    assert_eq!(evaluated["host"], serde_json::Value::Null);
    assert_eq!(evaluated["resolve"]["tsconfigPathsPlugin"], true);
    assert_eq!(evaluated["startImportProtection"]["devBehavior"], "mock");
    assert_eq!(evaluated["dedupe"], serde_json::json!([]));

    // Beside the shape: a plugin of the app's own, a Start option only
    // evaluation reads, stylex beside Start. The engine evaluates these.
    let declined = |config: &str| {
        let dir = tempfile::tempdir().unwrap();
        let (root, vite) = app(&fixture, dir.path(), config);
        assert!(
            oj_server::plugins::static_extraction(&root, &vite).is_none(),
            "Rust must decline:\n{config}"
        );
        oj_server::plugins::static_extraction_declined(&root, &vite).unwrap()
    };
    assert!(
        declined(&bare.replace("react()]", "react(), { name: \"mine\" }]"))
            .contains("outside the literal shape")
    );
    assert!(declined(&bare.replace(
        "tanstackStart()",
        "tanstackStart({ srcDirectory: \"app\" })"
    ))
    .contains("outside the literal shape"));
    assert!(declined(&format!(
        "import stylex from \"@stylexjs/unplugin\";\n{}",
        bare.replace("[tanstackStart()", "[stylex.vite(), tanstackStart()")
    ))
    .contains("beside tanstackStart()"));
}

/// The plain shape on the other Start toolchains this repository installs
/// (e2e/fixtures/start-app, e2e/fixtures/start-stylex-app): the `PLAIN_*`
/// pins name their versions, and the template holds on each. Skips a
/// fixture that is not installed.
#[test]
fn a_plain_config_reads_equal_on_the_other_installed_toolchains() {
    engine_via_subprocess();
    let bare = "import { tanstackStart } from \"@tanstack/react-start/plugin/vite\";\n\
                import react from \"@vitejs/plugin-react\";\n\
                import { defineConfig } from \"vite\";\n\n\
                export default defineConfig({\n  plugins: [tanstackStart(), react()],\n});\n";
    let mut ran = 0;
    for name in ["start-app", "start-stylex-app"] {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../e2e/fixtures")
            .join(name)
            .canonicalize()
            .unwrap();
        if !fixture.join("node_modules/vite").is_dir() {
            eprintln!("skipping {name}: not installed");
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app");
        std::fs::create_dir_all(&root).unwrap();
        for file in ["package.json", "tsconfig.json", ".env.development"] {
            if fixture.join(file).is_file() {
                std::fs::copy(fixture.join(file), root.join(file)).unwrap();
            }
        }
        std::os::unix::fs::symlink(fixture.join("node_modules"), root.join("node_modules"))
            .unwrap();
        copy_dir(&fixture.join("src"), &root.join("src"));
        if fixture.join("packages").is_dir() {
            copy_dir(&fixture.join("packages"), &root.join("packages"));
        }
        std::fs::write(root.join("vite.config.ts"), bare).unwrap();
        let root = root.canonicalize().unwrap();
        let vite = root.join("vite.config.ts");
        let (read, evaluated) = both(&root, &vite);
        let mut read = read.unwrap_or_else(|| {
            panic!(
                "Rust declines the config on {name}: {}",
                oj_server::plugins::static_extraction_declined(&root, &vite).unwrap_or_default()
            )
        });
        let (count, define) = reader_facts(&mut read, &evaluated);
        assert_eq!(read, evaluated, "on {name}");
        assert_eq!(
            (count, define),
            (0, serde_json::Value::Null),
            "on {name}: no host under Start's default \"mock\""
        );
        ran += 1;
    }
    assert!(
        ran > 0 || std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
        "OJ_REQUIRE_FIXTURES is set but no other Start fixture is installed"
    );
}

/// The plain shape on the canary fixture's install (the latest packages):
/// the reader reads it equal to the engine, or declines it naming the
/// package and version it was not taken from. Either is the job's finding,
/// printed on the `canary:` line; a decline that names no version, or a
/// read that differs, is a failure.
#[test]
fn the_canary_fixtures_plain_config_reads_equal_or_declines() {
    let Some(canary) = tanstack_canary::fixture() else {
        return;
    };
    engine_via_subprocess();
    let bare = "import { tanstackStart } from \"@tanstack/react-start/plugin/vite\";\n\
                import react from \"@vitejs/plugin-react\";\n\
                import { defineConfig } from \"vite\";\n\n\
                export default defineConfig({\n  plugins: [tanstackStart(), react()],\n});\n";
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("app");
    std::fs::create_dir_all(&root).unwrap();
    for file in ["package.json", "tsconfig.json", ".env.development"] {
        if canary.join(file).is_file() {
            std::fs::copy(canary.join(file), root.join(file)).unwrap();
        }
    }
    std::os::unix::fs::symlink(canary.join("node_modules"), root.join("node_modules")).unwrap();
    copy_dir(&canary.join("src"), &root.join("src"));
    if canary.join("packages").is_dir() {
        copy_dir(&canary.join("packages"), &root.join("packages"));
    }
    std::fs::write(root.join("vite.config.ts"), bare).unwrap();
    let root = root.canonicalize().unwrap();
    let vite = root.join("vite.config.ts");
    let versions = tanstack_canary::versions(&canary);
    let (read, evaluated) = both(&root, &vite);
    match read {
        Some(mut read) => {
            let (count, define) = reader_facts(&mut read, &evaluated);
            let equal = read == evaluated && count == 0 && define.is_null();
            eprintln!(
                "canary: {versions}: the reader reads the plain config {}",
                if equal {
                    "equal to the engine"
                } else {
                    "differently from the engine"
                }
            );
            assert_eq!(read, evaluated, "the plain config on the canary install");
            assert_eq!(
                (count, define),
                (0, serde_json::Value::Null),
                "on the canary install: no host under Start's default \"mock\""
            );
        }
        None => {
            let reason =
                oj_server::plugins::static_extraction_declined(&root, &vite).unwrap_or_default();
            eprintln!("canary: {versions}: the reader declines the plain config: {reason}");
            let names_a_version = regex::Regex::new(r"\S+ \d+\.\d+\.\d+\S* installed").unwrap();
            assert!(
                names_a_version.is_match(&reason),
                "the decline names no package and version: {reason}"
            );
        }
    }
}
