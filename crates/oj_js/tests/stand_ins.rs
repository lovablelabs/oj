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
//! (e2e/fixtures/start-config-package) is installed, and against the canary
//! fixture (`OJ_TANSTACK_CANARY_FIXTURE`, an installed Start app on the latest
//! packages) when a job names one: a start-plugin-core the stand-in covers
//! must list the same, one it does not has its differences reported.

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

/// The stand-in's list against the package's at `node_modules`, plugin by
/// plugin: the same names in the same order, each with the package's
/// enforce, apply and applyToEnvironment (its verdict too, where the
/// package's hook answers without its config), and every hook of the
/// stand-in's a hook the package's plugin has. The differences, after the
/// stand-in's own list is checked against [`STAND_IN`].
async fn differences_from_the_installed_package(node_modules: &Path) -> Vec<String> {
    let root = root_over(node_modules);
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
    let mut differences = Vec::new();
    if names(stood_in) != names(real) {
        differences.push(format!(
            "the package lists {:?}, the stand-in {:?}",
            names(real),
            names(stood_in)
        ));
        return differences;
    }
    for (ours, theirs) in stood_in.iter().zip(real) {
        let name = theirs["name"].as_str().unwrap();
        for key in ["enforce", "apply", "appliesToEnvironment"] {
            if ours[key] != theirs[key] {
                differences.push(format!(
                    "{name} {key}: the package's {}, the stand-in's {}",
                    theirs[key], ours[key]
                ));
            }
        }
        for environment in ["client", "ssr"] {
            if !theirs[environment].is_null() && ours[environment] != theirs[environment] {
                differences.push(format!(
                    "{name} in {environment}: the package's {}, the stand-in's {}",
                    theirs[environment], ours[environment]
                ));
            }
        }
        let hooks = theirs["hooks"].as_array().unwrap();
        if hooks.is_empty() {
            differences.push(format!(
                "the package's {name} has no hooks: the stand-in leaves out nothing"
            ));
        }
        for hook in ours["hooks"].as_array().unwrap() {
            if !hooks.contains(hook) {
                differences.push(format!("the package's {name} has no hook {hook}"));
            }
        }
    }
    differences
}

/// The `version` of the package at `node_modules/<name>`, as Node resolves
/// it from `from`'s directory up; `?` when it is not there.
fn installed_version(from: &Path, name: &str) -> String {
    from.ancestors()
        .find_map(|dir| {
            let text =
                std::fs::read_to_string(dir.join("node_modules").join(name).join("package.json"))
                    .ok()?;
            let json: serde_json::Value = serde_json::from_str(&text).ok()?;
            Some(json.get("version")?.as_str()?.to_string())
        })
        .unwrap_or_else(|| "?".to_string())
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
    let differences = differences_from_the_installed_package(&node_modules).await;
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// The versions the stand-in covers (`START_PLUGIN_CORE_VERSIONS` in
/// crates/oj_js/src/stand_ins.rs), read off the source for the `canary:`
/// line: the constant is private, [`StandIns::covers_start_plugin_core`]
/// is the decision.
fn covered_versions() -> String {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/stand_ins.rs");
    let source = std::fs::read_to_string(source).unwrap();
    let declaration = source
        .split("const START_PLUGIN_CORE_VERSIONS")
        .nth(1)
        .and_then(|rest| rest.split_once('=').map(|(_, v)| v))
        .and_then(|v| v.split_once(';').map(|(v, _)| v))
        .expect("START_PLUGIN_CORE_VERSIONS is declared in src/stand_ins.rs");
    let (from, to) = declaration
        .split_once("..=")
        .expect("START_PLUGIN_CORE_VERSIONS is a `<from>..=<to>` range");
    let version = |triple: &str| -> String {
        let digits = triple.replace("u32::MAX", "");
        digits
            .split(|c: char| !c.is_ascii_digit())
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(".")
    };
    format!("{} through {}", version(from), version(to))
}

/// The stand-in against the canary fixture's package
/// (`OJ_TANSTACK_CANARY_FIXTURE`: an installed Start app on the latest
/// packages), for the job that watches the latest release: the installed
/// versions and the verdict on one `canary:` line, then the differences.
/// A start-plugin-core the stand-in does not cover has its differences
/// printed, not failed: an engine on it runs the package's own plugin.
#[tokio::test]
async fn the_stand_in_lists_what_the_canary_package_lists() {
    let Some(root) = std::env::var_os("OJ_TANSTACK_CANARY_FIXTURE").map(std::path::PathBuf::from)
    else {
        return;
    };
    let node_modules = root.join("node_modules");
    assert!(
        root.is_absolute()
            && node_modules
                .join("@tanstack/react-start/dist/esm/plugin/vite.js")
                .is_file(),
        "OJ_TANSTACK_CANARY_FIXTURE={} is not an installed Start app",
        root.display()
    );
    let node_modules = node_modules.canonicalize().unwrap();
    let react_start = node_modules
        .join("@tanstack/react-start")
        .canonicalize()
        .unwrap();
    let core = installed_version(&react_start, "@tanstack/start-plugin-core");
    let covered = oj_js::StandIns::covers_start_plugin_core(&core);
    let differences = differences_from_the_installed_package(&node_modules).await;
    let verdict = if !covered {
        format!(
            "outside the versions the stand-in covers ({}): not followed; {} difference(s) \
             against the stand-in's {} plugins",
            covered_versions(),
            differences.len(),
            STAND_IN.len()
        )
    } else if differences.is_empty() {
        format!(
            "the stand-in's {} plugins match the package's",
            STAND_IN.len()
        )
    } else {
        format!(
            "the stand-in's {} plugins differ from the package's",
            STAND_IN.len()
        )
    };
    eprintln!(
        "canary: @tanstack/react-start {}, start-plugin-core {core}: {verdict}",
        installed_version(&react_start, "@tanstack/react-start")
    );
    for d in &differences {
        eprintln!("--- canary: {d}");
    }
    assert!(
        !covered || differences.is_empty(),
        "{}",
        differences.join("\n")
    );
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
