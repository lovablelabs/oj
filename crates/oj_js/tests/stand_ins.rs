// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The Start plugin stand-in: while an engine's switch is on, an import of
//! `@tanstack/<framework>-start/plugin/vite` gets oj's module (Start's
//! plugins by name, enforce, apply and environment, with the config hooks
//! that shape the resolved config and no other) and the package's own
//! code never runs; off, the package's module runs as
//! installed. The switch reaches an engine after its spawn, as a plugin
//! host's does. The stand-in's list is the package's: checked against the
//! installed one when the config package fixture
//! (e2e/fixtures/start-config-package) is installed.

use std::path::Path;

use oj_js::EngineConfig;
use oj_js::JsEngine;

/// Each plugin of a `tanstackStart()` list (flattened, its falsy entries
/// dropped as Vite drops them) as JSON: its name, enforce, apply, whether
/// it has an applyToEnvironment and that hook's verdict per environment
/// (null where the hook throws: the package's code splitter reads config
/// state its configResolved sets), and its other keys, the hooks.
const DESCRIBE: &str = r#"
        export function describe(list) {
          const own = ["name", "enforce", "apply", "applyToEnvironment"];
          const verdict = (p, name) => {
            if (typeof p.applyToEnvironment !== "function") return null;
            try {
              return p.applyToEnvironment({ name });
            } catch {
              return null;
            }
          };
          return list.flat(Infinity).filter(Boolean).map((p) => ({
            name: p.name,
            enforce: p.enforce ?? null,
            apply: typeof p.apply === "function" ? "function" : (p.apply ?? null),
            appliesToEnvironment: typeof p.applyToEnvironment === "function",
            client: verdict(p, "client"),
            ssr: verdict(p, "ssr"),
            hooks: Object.keys(p).filter((k) => !own.includes(k)),
          }));
        }
"#;

/// A root whose installed `@tanstack/react-start` has a `plugin/vite` module
/// that fails as soon as it runs, so a test knows which module an import got.
fn root_with_a_failing_start_plugin() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let package = root.path().join("node_modules/@tanstack/react-start");
    std::fs::create_dir_all(package.join("dist/esm/plugin")).unwrap();
    std::fs::write(
        root.path().join("package.json"),
        r#"{"name":"fixture-app","version":"1.0.0","type":"module","dependencies":{"@tanstack/react-start":"1.0.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        package.join("package.json"),
        r#"{"name":"@tanstack/react-start","version":"1.0.0","type":"module","exports":{"./plugin/vite":{"import":{"default":"./dist/esm/plugin/vite.js"}}}}"#,
    )
    .unwrap();
    std::fs::write(
        package.join("dist/esm/plugin/vite.js"),
        "throw new Error(\"the package's own module ran\");\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("main.mjs"),
        r#"
        export async function plugins() {
          const { tanstackStart } = await import("@tanstack/react-start/plugin/vite");
          return describe(tanstackStart({ srcDirectory: "app" }));
        }
        "#
        .to_string()
            + DESCRIBE,
    )
    .unwrap();
    root
}

/// The config package fixture's install, when it is there: the real
/// `@tanstack/react-start` and its plugin core, for the stand-in to be
/// checked against.
fn fixture_node_modules() -> Option<std::path::PathBuf> {
    let node_modules = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/start-config-package/node_modules")
        .canonicalize()
        .ok()?;
    if !node_modules
        .join("@tanstack/react-start/dist/esm/plugin/vite.js")
        .is_file()
    {
        eprintln!("skipping: npm ci --prefix e2e/fixtures/start-config-package");
        return None;
    }
    Some(node_modules)
}

/// A root over the fixture's install (its node_modules linked in, as the
/// e2e tests run the fixture) whose main module lists `tanstackStart()`.
fn root_over(node_modules: &Path) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(node_modules, root.path().join("node_modules")).unwrap();
    std::fs::write(
        root.path().join("package.json"),
        r#"{"name":"fixture-app","version":"1.0.0","type":"module"}"#,
    )
    .unwrap();
    std::fs::write(
        root.path().join("main.mjs"),
        r#"
        export async function plugins() {
          const { tanstackStart } = await import("@tanstack/react-start/plugin/vite");
          return describe(tanstackStart({}));
        }
        "#
        .to_string()
            + DESCRIBE,
    )
    .unwrap();
    root
}

async fn plugins(engine: &JsEngine) -> Result<serde_json::Value, oj_js::EngineError> {
    engine.call("main.mjs", "plugins", vec![], None).await
}

/// The stand-in's list, as `@tanstack/start-plugin-core` 1.171.50 returns
/// it: names in order, enforce, apply and the environments each applies to
/// (client, ssr). The code splitter's three plugins come once per
/// environment; the RSC plugin an `rsc` option off leaves out is not listed.
type Listed = (
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    Option<(bool, bool)>,
);
const STAND_IN: &[Listed] = &[
    ("tanstack-react-start:config", None, None, None),
    ("tanstack-start-core:config", Some("pre"), None, None),
    ("tanstack-start-core:post-build", Some("post"), None, None),
    (
        "tanstack-start-core::server-fn:client",
        Some("pre"),
        None,
        Some((true, false)),
    ),
    (
        "tanstack-start-core::server-fn:ssr",
        Some("pre"),
        None,
        Some((false, true)),
    ),
    (
        "tanstack-start-core:capture-server-fn-module-lookup",
        None,
        Some("serve"),
        Some((true, true)),
    ),
    (
        "tanstack-start-core:compiler-virtual-module",
        Some("pre"),
        None,
        None,
    ),
    (
        "tanstack-start-core:validate-server-fn-id",
        None,
        Some("serve"),
        None,
    ),
    (
        "tanstack-start-core:server-fn-resolver",
        Some("pre"),
        None,
        Some((false, true)),
    ),
    (
        "tanstack-start-core:import-protection",
        Some("pre"),
        None,
        Some((true, true)),
    ),
    (
        "tanstack-start-core:import-protection-transform-cache",
        None,
        None,
        Some((true, true)),
    ),
    (
        "tanstack-start:route-tree-client-plugin",
        Some("pre"),
        None,
        Some((true, false)),
    ),
    ("tanstack:router-generator", Some("pre"), None, None),
    (
        "tanstack-router:code-splitter:compile-reference-file",
        Some("pre"),
        None,
        Some((true, false)),
    ),
    (
        "tanstack-router:code-splitter:compile-virtual-file",
        Some("pre"),
        None,
        Some((true, false)),
    ),
    (
        "tanstack-router:code-splitter:compile-shared-file",
        Some("pre"),
        None,
        Some((true, false)),
    ),
    (
        "tanstack-router:code-splitter:compile-reference-file",
        Some("pre"),
        None,
        Some((false, true)),
    ),
    (
        "tanstack-router:code-splitter:compile-virtual-file",
        Some("pre"),
        None,
        Some((false, true)),
    ),
    (
        "tanstack-router:code-splitter:compile-shared-file",
        Some("pre"),
        None,
        Some((false, true)),
    ),
    ("tanstack-start-core:load-env", Some("pre"), None, None),
    (
        "tanstack-start-core:dev-client-entry",
        Some("pre"),
        None,
        None,
    ),
    (
        "tanstack-start:start-manifest-capture-client-build",
        Some("post"),
        None,
        Some((true, false)),
    ),
    (
        "tanstack-start:start-manifest-plugin",
        Some("pre"),
        None,
        None,
    ),
    ("tanstack-start-core:dev-base-rewrite", None, None, None),
    ("tanstack-start-core:dev-server", None, None, None),
    ("tanstack-start-core:preview-server", None, None, None),
];

/// The stand-in's list, plugin by plugin against [`STAND_IN`], with no hook
/// on any of them but the ones the app's plugins on the host count on: the
/// two config plugins' `config` and `configEnvironment`, which shape the
/// resolved config they read, and the load-env plugin's configResolved
/// (the package's one line that fills `process.env`).
fn assert_stand_in_list(list: &serde_json::Value) {
    let list = list.as_array().unwrap();
    let names: Vec<&str> = list.iter().map(|p| p["name"].as_str().unwrap()).collect();
    let expected: Vec<&str> = STAND_IN.iter().map(|(name, ..)| *name).collect();
    assert_eq!(names, expected);
    for (p, (name, enforce, apply, environments)) in list.iter().zip(STAND_IN) {
        assert_eq!(p["enforce"], serde_json::json!(enforce), "{name} enforce");
        assert_eq!(p["apply"], serde_json::json!(apply), "{name} apply");
        assert_eq!(
            p["appliesToEnvironment"],
            serde_json::json!(environments.is_some()),
            "{name} applyToEnvironment"
        );
        if let Some((client, ssr)) = environments {
            assert_eq!(p["client"], serde_json::json!(client), "{name} in client");
            assert_eq!(p["ssr"], serde_json::json!(ssr), "{name} in ssr");
        }
        let hooks: &[&str] = match *name {
            "tanstack-react-start:config" => &["configEnvironment"],
            "tanstack-start-core:config" => &["config"],
            "tanstack-start-core:load-env" => &["configResolved"],
            _ => &[],
        };
        assert_eq!(p["hooks"], serde_json::json!(hooks), "the hooks of {name}");
    }
}

#[tokio::test]
async fn the_switch_on_at_spawn_serves_the_stand_in() {
    let root = root_with_a_failing_start_plugin();
    let config = EngineConfig::new(root.path());
    config.stand_ins.set_start_plugin(true);
    let engine = JsEngine::spawn(config, None, None).unwrap();
    let list = plugins(&engine).await.unwrap();
    assert_stand_in_list(&list);
}

/// The stand-in against the installed package: the same plugins in the same
/// order, each with the package's enforce, apply and applyToEnvironment (its
/// verdict too, where the package's hook answers without its config). The
/// package's plugins have hooks; the stand-in's have none but the config
/// plugins' and load-env's, each a hook the package's plugin has.
#[tokio::test]
async fn the_stand_in_lists_what_the_installed_package_lists() {
    let Some(node_modules) = fixture_node_modules() else {
        return;
    };
    let root = root_over(&node_modules);
    let real = JsEngine::spawn(EngineConfig::new(root.path()), None, None).unwrap();
    let real = plugins(&real)
        .await
        .unwrap_or_else(|e| panic!("the package's own tanstackStart(): {e}"));
    let config = EngineConfig::new(root.path());
    config.stand_ins.set_start_plugin(true);
    let stood_in = JsEngine::spawn(config, None, None).unwrap();
    let stood_in = plugins(&stood_in).await.unwrap();
    assert_stand_in_list(&stood_in);
    let (real, stood_in) = (real.as_array().unwrap(), stood_in.as_array().unwrap());
    let names = |list: &[serde_json::Value]| -> Vec<String> {
        list.iter()
            .map(|p| p["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        names(stood_in),
        names(real),
        "the package's plugins, in its order"
    );
    for (ours, theirs) in stood_in.iter().zip(real) {
        let name = theirs["name"].as_str().unwrap();
        for key in ["enforce", "apply", "appliesToEnvironment"] {
            assert_eq!(ours[key], theirs[key], "{name} {key}");
        }
        for environment in ["client", "ssr"] {
            if !theirs[environment].is_null() {
                assert_eq!(
                    ours[environment], theirs[environment],
                    "{name} in {environment}"
                );
            }
        }
        let hooks = theirs["hooks"].as_array().unwrap();
        assert!(
            !hooks.is_empty(),
            "the package's {name} has hooks the stand-in leaves out"
        );
        for hook in ours["hooks"].as_array().unwrap() {
            assert!(
                hooks.contains(hook),
                "the package's {name} has the hook {hook}"
            );
        }
    }
}

#[tokio::test]
async fn the_switch_off_runs_the_package() {
    let root = root_with_a_failing_start_plugin();
    let engine = JsEngine::spawn(EngineConfig::new(root.path()), None, None).unwrap();
    let error = plugins(&engine).await.unwrap_err().to_string();
    assert!(error.contains("the package's own module ran"), "{error}");
}

#[tokio::test]
async fn the_switch_reaches_an_engine_after_its_spawn() {
    let root = root_with_a_failing_start_plugin();
    let config = EngineConfig::new(root.path());
    let switch = config.stand_ins.clone();
    let engine = JsEngine::spawn(config, None, None).unwrap();
    switch.set_start_plugin(true);
    let list = plugins(&engine).await.unwrap();
    assert_eq!(list[0]["name"], "tanstack-react-start:config");
    assert!(Path::new(&root.path().join("main.mjs")).is_file());
}
