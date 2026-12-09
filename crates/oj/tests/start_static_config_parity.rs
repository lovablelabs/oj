// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! oj reads a TanStack Start app's vite.config in Rust when it is the config
//! package's `defineConfig()` (oj_server's static_start_config) instead of
//! evaluating it with Vite on a JS engine. Its output must equal the
//! engine's, field for field, or a boot without an engine serves a different
//! config. Runs against e2e/fixtures/start-config-package's install (`npm
//! ci` there); skips without it unless `OJ_REQUIRE_FIXTURES` is set.
//!
//! The env the config reads (the sandbox flags, the Supabase vars, a shell
//! `VITE_` var) is a process-wide snapshot to oj, so each shape runs in a
//! child of this test binary with the env set (`OJ_PARITY_SHAPE`).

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

fn both(root: &Path, vite: &Path) -> (Option<serde_json::Value>, serde_json::Value) {
    let (read, evaluated) = oj_server::plugins::static_and_engine_extraction(root, vite);
    (
        read,
        strip(evaluated.expect("the engine evaluates the config")),
    )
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
    let read = read.unwrap_or_else(|| {
        panic!(
            "Rust declines the fixture's config: {}",
            oj_server::plugins::static_extraction_declined(
                &fixture,
                &fixture.join("vite.config.ts")
            )
            .unwrap_or_default()
        )
    });
    assert_eq!(read, evaluated);
    assert_eq!(evaluated["activePlugins"], 42);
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
    let shapes: [(&str, &[(&str, &str)]); 6] = [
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
        // package (2.29.0, 2.30.0) leaves each out.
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
    ];
    for (shape, vars) in shapes {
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
    let (read, evaluated) = both(&root, &vite);
    let read = read.unwrap_or_else(|| {
        panic!(
            "Rust declines the config: {}",
            oj_server::plugins::static_extraction_declined(&root, &vite).unwrap_or_default()
        )
    });
    assert_eq!(read, evaluated, "shape {shape}");
    let (plugins, gate, strict) = match shape.as_str() {
        "plain" => (42, false, false),
        "sandbox" => (44, true, true),
        "sandbox-supabase" => (45, true, true),
        "sandbox-native-bridge" => (43, true, true),
        "sandbox-native-both" => (42, true, true),
        "native-assets" => (41, false, false),
        other => panic!("unknown shape {other}"),
    };
    assert_eq!(evaluated["activePlugins"], plugins, "shape {shape}");
    assert_eq!(evaluated["editorHmrGate"], gate, "shape {shape}");
    assert_eq!(
        evaluated["serverFlags"]["strictPort"], strict,
        "shape {shape}"
    );
    if shape == "plain" {
        assert_eq!(
            evaluated["define"]["import.meta.env.VITE_FROM_SHELL"],
            "\"shell\""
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
    let read = read.unwrap_or_else(|| {
        panic!(
            "Rust declines the config: {}",
            oj_server::plugins::static_extraction_declined(&root, &vite).unwrap_or_default()
        )
    });
    assert_eq!(read, evaluated);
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
    std::fs::remove_file(root.join("node_modules")).unwrap();
    std::fs::create_dir_all(root.join("node_modules/vite")).unwrap();
    for entry in std::fs::read_dir(fixture.join("node_modules")).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() == "vite" {
            continue;
        }
        std::os::unix::fs::symlink(
            entry.path(),
            root.join("node_modules").join(entry.file_name()),
        )
        .unwrap();
    }
    std::fs::write(
        root.join("node_modules/vite/package.json"),
        "{ \"name\": \"vite\", \"version\": \"8.0.0\" }\n",
    )
    .unwrap();
    let reason = declined(&root, &vite);
    assert!(
        reason.contains("vite 8.0.0 installed"),
        "the reason names the package and both versions: {reason}"
    );

    // A config package version the reader was not taken from: before the
    // first it accepts, the output is another one's.
    let dir = tempfile::tempdir().unwrap();
    let (root, vite) = app(&fixture, dir.path(), package);
    std::fs::remove_file(root.join("node_modules")).unwrap();
    std::fs::create_dir_all(root.join("node_modules/@lovable.dev/vite-tanstack-config")).unwrap();
    for entry in std::fs::read_dir(fixture.join("node_modules")).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() == "@lovable.dev" {
            continue;
        }
        std::os::unix::fs::symlink(
            entry.path(),
            root.join("node_modules").join(entry.file_name()),
        )
        .unwrap();
    }
    std::fs::write(
        root.join("node_modules/@lovable.dev/vite-tanstack-config/package.json"),
        "{ \"name\": \"@lovable.dev/vite-tanstack-config\", \"version\": \"2.27.3\" }\n",
    )
    .unwrap();
    let reason = declined(&root, &vite);
    assert!(
        reason.contains("@lovable.dev/vite-tanstack-config 2.27.3 installed")
            && reason.contains("2.28.0 to 2.30.0"),
        "the reason names the package, its version and the accepted range: {reason}"
    );
}
