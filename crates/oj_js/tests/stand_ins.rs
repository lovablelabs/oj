// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The Start plugin stand-in: while an engine's switch is on, an import of
//! `@tanstack/<framework>-start/plugin/vite` gets oj's module (Start's
//! plugins by name, enforce and environment, no hooks) and the package's own
//! code never runs; off, the package's module runs as installed. The switch
//! reaches an engine after its spawn, as a plugin host's does.

use std::path::Path;

use oj_js::EngineConfig;
use oj_js::JsEngine;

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
          return tanstackStart({ srcDirectory: "app" }).map((p) => ({
            name: p.name,
            enforce: p.enforce ?? null,
            client: p.applyToEnvironment ? p.applyToEnvironment({ name: "client" }) : null,
            ssr: p.applyToEnvironment ? p.applyToEnvironment({ name: "ssr" }) : null,
            hooks: Object.keys(p).filter((k) => !["name", "enforce", "applyToEnvironment"].includes(k)),
          }));
        }
        "#,
    )
    .unwrap();
    root
}

async fn plugins(engine: &JsEngine) -> Result<serde_json::Value, oj_js::EngineError> {
    engine.call("main.mjs", "plugins", vec![], None).await
}

#[tokio::test]
async fn the_switch_on_at_spawn_serves_the_stand_in() {
    let root = root_with_a_failing_start_plugin();
    let config = EngineConfig::new(root.path());
    config.stand_ins.set_start_plugin(true);
    let engine = JsEngine::spawn(config, None, None).unwrap();
    let list = plugins(&engine).await.unwrap();
    let list = list.as_array().unwrap();
    let names: Vec<&str> = list.iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(names[0], "tanstack-react-start:config");
    assert!(names.contains(&"tanstack-start-core:config"));
    assert!(names.contains(&"tanstack:router-generator"));
    assert!(names.contains(&"tanstack-start-core:dev-server"));
    let compiler = list
        .iter()
        .find(|p| p["name"] == "tanstack-start-core::server-fn:client")
        .unwrap();
    assert_eq!(compiler["enforce"], "pre");
    assert_eq!(compiler["client"], true);
    assert_eq!(compiler["ssr"], false);
    let ssr_compiler = list
        .iter()
        .find(|p| p["name"] == "tanstack-start-core::server-fn:ssr")
        .unwrap();
    assert_eq!(ssr_compiler["ssr"], true);
    for p in list {
        assert_eq!(
            p["hooks"],
            serde_json::json!([]),
            "no hook on {}",
            p["name"]
        );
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
