use super::*;

static ENGINE_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    ENGINE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            copy_dir(&entry.path(), &target);
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(entry.path()).unwrap(), &target).unwrap();
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn app(config: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("package.json"),
        r#"{"name":"fx","version":"1.0.0","type":"module"}"#,
    )
    .unwrap();
    std::fs::write(dir.path().join("vite.config.mjs"), config).unwrap();
    dir
}

#[test]
fn extraction_returns_values_and_caches_them() {
    let _g = lock();
    let dir = app(r#"export default { base: "/app/", server: { port: 5199 } };"#);
    let root = dir.path();
    let v = extract_vite_values_with(root, None, "serve", "development", true)
        .expect("a valid config extracts");
    assert_eq!(v.base.as_deref(), Some("/app/"));
    assert_eq!(v.port, Some(5199));

    // The run was cached under the engine-marked version tag, stderr field
    // and all, and the cached output parses back to the same values.
    let hit = extraction_store(root)
        .lookup(&root.join("vite.config.mjs"), "serve", "development")
        .expect("the extraction is cached");
    let json: serde_json::Value = serde_json::from_str(&hit.output).unwrap();
    assert_eq!(json["base"], "/app/");
    assert!(
        json.get("__stderr").is_none(),
        "the transcript is stored in its own field, not inside the output"
    );
    // The env files Vite would load for this mode are stamped, absent or
    // not, so creating one later is a cache miss.
    assert!(
        hit.deps.iter().any(|d| d.ends_with(".env.development")),
        "mode env files are stamped: {:?}",
        hit.deps
    );
}

#[test]
fn extraction_carries_input_environments_json_and_jsx_inject() {
    let _g = lock();
    let dir = app(r#"export default {
  input: { a: "a.js", page: "index.html" },
  json: { stringify: true },
  oxc: { jsxInject: "import React from 'react'" },
  envPrefix: [],
  envDir: false,
  environments: { ssr: { build: { sourcemap: "inline", minify: true } } },
};"#);
    let root = dir.path();
    let v = extract_vite_values_with(root, None, "build", "production", true)
        .expect("a valid config extracts");
    assert_eq!(
        v.input,
        Some(serde_json::json!({ "a": "a.js", "page": "index.html" }))
    );
    let environments = v
        .environments
        .clone()
        .expect("every environment's build values");
    // Without the app's Vite the config is read as written (a resolved one
    // carries every environment with Vite's defaults filled in too).
    assert_eq!(environments["ssr"]["build"]["sourcemap"], "inline");
    assert_eq!(environments["ssr"]["build"]["minify"], true);
    assert_eq!(
        v.json.as_ref().and_then(|j| j.get("stringify")),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        v.oxc
            .as_ref()
            .and_then(|o| o.get("jsxInject"))
            .and_then(|j| j.as_str()),
        Some("import React from 'react'")
    );
    assert_eq!(v.env_prefix, Some(Vec::new()), "an empty list is a choice");
    assert_eq!(v.env_dir, Some(oj_config::BoolOrString::Bool(false)));

    let mut config = oj_config::OjConfig::default();
    merge_vite_values(&mut config, v);
    assert_eq!(
        oj_config::build_inputs(&config),
        vec!["a.js".to_string(), "index.html".to_string()]
    );
    assert_eq!(
        oj_config::rolldown_options(&config).and_then(|ro| ro.get("input")),
        Some(&serde_json::json!({ "a": "a.js", "page": "index.html" }))
    );
    assert_eq!(
        config.jsx_inject().as_deref(),
        Some("import React from 'react'")
    );
    assert_eq!(
        oj_config::resolve_env_prefix(&config).unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(oj_config::env_dir(&config, root), None);
    assert_eq!(
        oj_config::environment_build_sourcemap(&config, "ssr"),
        Some(oj_config::Sourcemap::Inline)
    );
}

#[test]
fn a_broken_config_is_none_not_an_empty_config() {
    let _g = lock();
    let dir = app("throw new Error('config exploded');\nexport default {};");
    let root = dir.path();
    assert!(
        extract_vite_values_with(root, None, "serve", "development", true).is_none(),
        "a config that fails to evaluate must never parse as empty values"
    );
    assert!(
        extraction_store(root)
            .lookup(&root.join("vite.config.mjs"), "serve", "development")
            .is_none(),
        "a failed extraction is never cached"
    );
    // ...and the adopt seam surfaces it as the load error Vite gives.
    let mut config = oj_config::OjConfig::default();
    let err = adopt_vite_config_values(&mut config, root, None, "serve", "development")
        .expect_err("a present-but-broken vite.config is an error");
    assert!(err.contains("failed to load config"), "{err}");
}

#[test]
fn config_imports_are_recorded_as_deps() {
    let _g = lock();
    let dir = app(r#"import { base } from "./base.config.mjs";
export default { base };"#);
    let root = dir.path();
    std::fs::write(
        root.join("base.config.mjs"),
        "export const base = \"/dep/\";\n",
    )
    .unwrap();
    let v = extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    assert_eq!(v.base.as_deref(), Some("/dep/"));
    let hit = extraction_store(root)
        .lookup(&root.join("vite.config.mjs"), "serve", "development")
        .expect("cached");
    assert!(
        hit.deps.iter().any(|d| d.ends_with("base.config.mjs")),
        "the config's own imports invalidate the cache: {:?}",
        hit.deps
    );
}

#[test]
fn truncated_observed_reads_serve_but_never_cache() {
    let _g = lock();
    // The recorder caps at 512 paths; the config probes 513 missing .json
    // files, so the dep stamp is incomplete and the result must not be cached.
    let dir = app(r#"import fs from "node:fs";
for (let i = 0; i <= 512; i++) fs.existsSync(new URL(`./m${i}.json`, import.meta.url));
export default { base: "/t/" };"#);
    let root = dir.path();
    let v = extract_vite_values_with(root, None, "serve", "development", true)
        .expect("the result is still served");
    assert_eq!(v.base.as_deref(), Some("/t/"));
    assert!(
        extraction_store(root)
            .lookup(&root.join("vite.config.mjs"), "serve", "development")
            .is_none(),
        "an extraction with a truncated dep stamp must not be cached"
    );
}

// Production extraction is UNBOUNDED (Vite loads configs with no timeout);
// the explicit bound stays available and still terminates a wedged job.
#[test]
fn a_config_that_never_finishes_is_terminated_at_an_explicit_bound() {
    let _g = lock();
    let dir = app("await new Promise(() => {});\nexport default {};");
    let root = dir.path();
    let started = std::time::Instant::now();
    let result = extract_vite_values_timed(
        root,
        None,
        "serve",
        "development",
        true,
        Some(std::time::Duration::from_secs(2)),
    );
    assert!(result.is_none(), "a wedged config evaluation is a failure");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "the explicit bound must end the wait, not the config's leisure"
    );
}

#[test]
fn a_hook_started_interval_does_not_outlive_the_extraction() {
    let _g = lock();
    // A config that leaves timers behind (the TanStack route-generator shape)
    // must not stall the caller; the engine dies with them at drop.
    let dir = app("setInterval(() => {}, 1000);\nexport default { base: \"/live/\" };");
    let root = dir.path();
    let started = std::time::Instant::now();
    let v = extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    assert_eq!(v.base.as_deref(), Some("/live/"));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "a live timer must not hold the extraction open"
    );
}

#[test]
fn stderr_prints_from_config_code_travel_in_the_transcript() {
    let _g = lock();
    let dir = app(r#"console.error("plugin says hi");
process.stderr.write("direct stderr write\n");
console.log("stdout is swallowed");
export default { base: "/loud/" };"#);
    let root = dir.path();
    let v = extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    assert_eq!(v.base.as_deref(), Some("/loud/"));
    let hit = extraction_store(root)
        .lookup(&root.join("vite.config.mjs"), "serve", "development")
        .expect("cached");
    assert!(hit.stderr.contains("plugin says hi"), "{}", hit.stderr);
    assert!(hit.stderr.contains("direct stderr write"), "{}", hit.stderr);
    assert!(
        !hit.stderr.contains("stdout is swallowed"),
        "stdout prints are dropped, as the old subprocess capture dropped them: {}",
        hit.stderr
    );
}

#[test]
fn worker_config_warns_only_in_an_spa_build() {
    let _g = lock();
    // `worker.format`, `worker.plugins` and `worker.rolldownOptions` reach
    // an SPA build's worker bundles; a key beyond those does not, and says
    // so there.
    let config =
        r#"export default { worker: { format: "es", plugins: () => [], unknownOption: 1 } };"#;
    let warning =
        "worker config other than worker.format and worker.rolldownOptions is not applied";
    let spa = app(config);
    let root = spa.path();
    let vite = root.join("vite.config.mjs");
    extract_vite_values_with(root, None, "build", "production", true).unwrap();
    let hit = extraction_store(root)
        .lookup(&vite, "build", "production@spa-build")
        .expect("an SPA build's extraction is cached under its own key");
    assert!(hit.stderr.contains(warning), "{}", hit.stderr);
    // Dev bundles no worker, so `worker` is nothing oj leaves out there.
    extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    let hit = extraction_store(root)
        .lookup(&vite, "serve", "development")
        .expect("cached");
    assert!(!hit.stderr.contains(warning), "{}", hit.stderr);

    // The Start build bundles workers with `worker` applied.
    let start = app(config);
    let root = start.path();
    std::fs::create_dir_all(root.join("src/routes")).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"fx","version":"1.0.0","type":"module","dependencies":{"@tanstack/react-start":"*"}}"#,
    )
    .unwrap();
    extract_vite_values_with(root, None, "build", "production", true).unwrap();
    let hit = extraction_store(root)
        .lookup(&root.join("vite.config.mjs"), "build", "production")
        .expect("cached");
    assert!(!hit.stderr.contains(warning), "{}", hit.stderr);
}

#[test]
fn config_env_writes_do_not_leak_into_the_oj_process() {
    let _g = lock();
    // The engine must shadow process.env (Vite's own NODE_ENV dance runs on
    // every extraction).
    let dir = app(r#"process.env.OJ_EXTRACT_LEAK_PROBE = "leaked";
export default { base: "/env/" };"#);
    let root = dir.path();
    let v = extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    assert_eq!(v.base.as_deref(), Some("/env/"));
    assert!(
        std::env::var("OJ_EXTRACT_LEAK_PROBE").is_err(),
        "a config's env write must die with its extraction"
    );
}

// TS-config fallback (no vite installed): the extractor bundles the config
// with the app's esbuild. Skips quietly when the fixture has no node_modules.
#[test]
fn a_ts_config_without_vite_loads_through_the_esbuild_fallback() {
    let _g = lock();
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let esbuild = repo.join("e2e/fixtures/start-app/node_modules/esbuild");
    if !esbuild.exists() {
        eprintln!("skipping: fixture esbuild not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"fx","version":"1.0.0","type":"module","dependencies":{"esbuild":"*"}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("node_modules")).unwrap();
    // Copied, not linked: resolvePkg looks for vite from a dependency's real
    // directory, and the fixture's has one.
    copy_dir(&esbuild, &root.join("node_modules/esbuild"));
    let scoped = repo.join("e2e/fixtures/start-app/node_modules/@esbuild");
    if scoped.exists() {
        std::os::unix::fs::symlink(&scoped, root.join("node_modules/@esbuild")).unwrap();
    }
    std::fs::write(
        root.join("shared.ts"),
        "export const port: number = 5321;\n",
    )
    .unwrap();
    std::fs::write(
        root.join("vite.config.ts"),
        "import { port } from \"./shared\";\n\
         const api: string = process.env.OJ_EXTRACT_TEST_FALLBACK ?? \"none\";\n\
         export default { base: \"/ts/\" as const, server: { port }, define: { __API__: JSON.stringify(api) } };\n",
    )
    .unwrap();
    let v = extract_vite_values_with(root, None, "serve", "development", true)
        .expect("the TS config loads through the esbuild fallback");
    assert_eq!(v.base.as_deref(), Some("/ts/"));
    assert_eq!(v.port, Some(5321));
    // The bundle runs from oj's own directory, whose frames the recorder
    // skips, and esbuild is required through the engine's shim: the config's
    // read is recorded, esbuild's own are not.
    assert_eq!(
        cached_output(root, "vite.config.ts")["__envReads"],
        serde_json::json!(["OJ_EXTRACT_TEST_FALLBACK"]),
        "the fallback bundle's reads are recorded"
    );
    // The bundle's metafile names the config's imports as deps.
    let hit = extraction_store(root)
        .lookup(&root.join("vite.config.ts"), "serve", "development")
        .expect("cached");
    assert!(
        hit.deps.iter().any(|d| d.ends_with("shared.ts")),
        "esbuild metafile inputs are stamped: {:?}",
        hit.deps
    );
}

// Checked at the exact production seam: a module on the engine spawns a real
// child process (as esbuild's JS API does) and reads it back.
#[test]
fn engine_jobs_can_spawn_child_processes() {
    let _g = lock();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("package.json"),
        r#"{"name":"fx","version":"1.0.0","type":"module"}"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("spawn-job.mjs"),
        r#"import { execFileSync, spawn } from "node:child_process";
export async function run() {
  // An explicit cwd: tests share one process, whose cwd a parallel test's
  // plugin host may have moved into a temp dir it then deleted.
  const sync = execFileSync("/bin/echo", ["sync-child"], { encoding: "utf8", cwd: "/" }).trim();
  const child = spawn("/bin/echo", ["piped-child"], { cwd: "/" });
  let piped = "";
  child.stdout.on("data", (d) => { piped += d.toString(); });
  const code = await new Promise((resolve) => child.on("close", resolve));
  return { sync, piped: piped.trim(), code };
}
"#,
    )
    .unwrap();
    if !std::path::Path::new("/bin/echo").exists() {
        return; // not a unix-y machine: the seam under test cannot run
    }
    let out = run_engine_job(
        dir.path(),
        &dir.path().join("spawn-job.mjs"),
        "run",
        serde_json::json!({}),
        Some(std::time::Duration::from_secs(30)),
    )
    .expect("child_process must work under the embedded engine");
    assert_eq!(out["sync"], "sync-child");
    assert_eq!(out["piped"], "piped-child");
    assert_eq!(out["code"], 0);
}

// The child talks through this envelope; a variant not surviving the round
// trip would turn a child's deadline or JS error into a generic boot failure.
#[test]
fn engine_job_envelope_round_trips_every_outcome() {
    let outcomes: Vec<Result<serde_json::Value, oj_js::EngineError>> = vec![
        Ok(serde_json::json!({ "a": [1, "two"] })),
        Err(oj_js::EngineError::Boot("no engine".into())),
        Err(oj_js::EngineError::Js("TypeError: boom".into())),
        Err(oj_js::EngineError::MemoryLimit),
        Err(oj_js::EngineError::Deadline),
        Err(oj_js::EngineError::Closed),
    ];
    for outcome in outcomes {
        let back = engine_job_outcome(engine_job_envelope(&outcome));
        match (&outcome, &back) {
            (Ok(a), Ok(b)) => assert_eq!(a, b),
            (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
            _ => panic!("outcome {outcome:?} came back as {back:?}"),
        }
    }
}

/// Extraction counts the config's plugins the host would run (every one
/// outside oj's native set, `apply` ignored, async and nested factories
/// flattened), and a later boot reads the count from the cache.
#[test]
fn extraction_counts_the_plugins_a_host_would_run() {
    let _g = lock();
    let native = r#"[{ name: "vite:react-babel" }, { name: "vite:react:config-post" }, [Promise.resolve({ name: "vite:react-refresh-fbm" })], { name: "vite:react-virtual-preamble" }]"#;
    let dir = app(&format!("export default {{ plugins: {native} }};"));
    let v = extract_vite_values_with(dir.path(), None, "serve", "development", true).unwrap();
    assert_eq!(v.active_plugins, Some(0), "only native plugins");
    assert_eq!(
        cached_active_plugins(dir.path(), None, "development"),
        Some(0)
    );

    let dir = app(&format!(
        "export default {{ plugins: [...{native}, {{ name: \"mine\", apply: \"build\" }}] }};"
    ));
    let v = extract_vite_values_with(dir.path(), None, "serve", "development", true).unwrap();
    assert_eq!(
        v.active_plugins,
        Some(1),
        "an app plugin, even build-only, counts"
    );
}

/// The `reactRefresh` fact names plugin-react's refresh plugin or
/// plugin-react-swc's one transform plugin (its names are oj's native set
/// too): either way a Start dev bundle on no host wires Fast Refresh itself.
#[test]
fn extraction_reads_fast_refresh_off_plugin_react_or_plugin_react_swc() {
    let _g = lock();
    for (plugins, expected) in [
        (
            r#"[{ name: "vite:react-babel" }, { name: "vite:react-refresh" }]"#,
            true,
        ),
        (
            r#"[{ name: "vite:react-swc:resolve-runtime" }, { name: "vite:react-swc" }]"#,
            true,
        ),
        (r#"[{ name: "mine" }]"#, false),
    ] {
        let dir = app(&format!("export default {{ plugins: {plugins} }};"));
        let v = extract_vite_values_with(dir.path(), None, "serve", "development", true).unwrap();
        assert_eq!(v.react_refresh, expected, "{plugins}");
    }
}

/// Whether a plugin's `config` hook, run by the extractor, finds `condition`
/// (JS over `this.meta`) true: it then declares a runner-backed environment.
/// `vite` is the app's `node_modules/vite` (its version, `rollupVersion` and
/// `rolldownVersion` export) or none, with no config loader either way.
fn config_hook_sees(vite: Option<(&str, &str, Option<&str>)>, condition: &str) -> bool {
    let dir = app(&format!(
        r#"export default {{ plugins: [{{
  name: "meta-probe",
  config() {{
    if ({condition}) return {{ environments: {{ worker: {{ dev: {{ createEnvironment() {{}} }} }} }} }};
  }},
}}] }};"#
    ));
    if let Some((version, rollup, rolldown)) = vite {
        let vite = dir.path().join("node_modules/vite");
        std::fs::create_dir_all(&vite).unwrap();
        std::fs::write(
            vite.join("package.json"),
            format!(r#"{{"name":"vite","version":"{version}","type":"module","exports":{{".":"./index.js"}}}}"#),
        )
        .unwrap();
        let rolldown = rolldown
            .map(|r| format!("export const rolldownVersion = \"{r}\";\n"))
            .unwrap_or_default();
        std::fs::write(
            vite.join("index.js"),
            format!("export const version = \"{version}\";\nexport const rollupVersion = \"{rollup}\";\n{rolldown}"),
        )
        .unwrap();
    }
    let v = extract_vite_values_with(dir.path(), None, "serve", "development", true)
        .expect("the config extracts");
    v.ssr.as_ref().and_then(|s| s.get("runnerBacked")) == Some(&serde_json::Value::Bool(true))
}

// The extractor's run of a `config` hook sees the app's Vite's meta, as the
// plugin host's does: `rolldownVersion` under Vite 8 only.
#[test]
fn the_extractor_config_hook_sees_rolldown_version_only_under_vite_8() {
    let _g = lock();
    let sees = |vite| config_hook_sees(Some(vite), "this.meta.rolldownVersion");
    assert!(sees(("8.0.3", "4.0.0", Some("1.2.19"))), "under vite 8");
    assert!(!sees(("7.3.1", "4.0.0", None)), "under vite 7");
}

// Vite 7 and 8 hand `config` their basePluginContextMeta, without
// `watchMode`; with no app `vite`, the meta is Vite 8's, as in the plugin host.
#[test]
fn the_extractor_config_hook_meta_is_the_app_vites_base_meta() {
    let _g = lock();
    for (vite, expected) in [
        (
            Some(("8.0.3", "4.50.2", Some("1.2.19"))),
            r#"{"viteVersion":"8.0.3","rollupVersion":"4.50.2","rolldownVersion":"1.2.19"}"#,
        ),
        (
            Some(("7.3.1", "4.50.2", None)),
            r#"{"viteVersion":"7.3.1","rollupVersion":"4.50.2"}"#,
        ),
        (
            None,
            r#"{"viteVersion":"8.0.0","rollupVersion":"4.0.0","rolldownVersion":"1.0.0"}"#,
        ),
    ] {
        assert!(
            config_hook_sees(vite, &format!("JSON.stringify(this.meta) === '{expected}'")),
            "under {vite:?}, the meta is not {expected}"
        );
    }
}

/// The process env with `vars` set over it, as a later launch would see it.
fn env_with(vars: &[(&str, &str)]) -> oj_env::Env {
    let mut all: Vec<(String, String)> = oj_env::get()
        .vars()
        .filter(|(k, _)| !vars.iter().any(|(n, _)| n == k))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    all.extend(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    oj_env::Env::from_vars(all)
}

/// Whether the cached extraction of `root` serves a launch with `env`.
fn serves(root: &Path, config: &str, env: &oj_env::Env) -> bool {
    extraction_store(root)
        .lookup_in(env, &root.join(config), "serve", "development")
        .is_some()
}

fn cached_output(root: &Path, config: &str) -> serde_json::Value {
    let hit = extraction_store(root)
        .lookup(&root.join(config), "serve", "development")
        .expect("cached");
    serde_json::from_str(&hit.output).unwrap()
}

// Vite evaluates the config on every start, so a var the config reads is an
// input of the extraction like a file it imports: another value, or the var
// appearing, is a cache miss. Vars it never read, and the ones oj's own
// extractor reads (NODE_ENV), are not.
#[test]
fn a_var_the_config_reads_keys_the_cached_extraction() {
    let _g = lock();
    let dir = app(
        r#"const api = process.env.OJ_EXTRACT_TEST_API_URL ?? "none";
const flag = "OJ_EXTRACT_TEST_FLAG" in process.env;
export default { define: { __API__: JSON.stringify(api), __FLAG__: String(flag) } };"#,
    );
    let root = dir.path();
    let v = extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    assert_eq!(
        v.define.as_ref().and_then(|d| d.get("__API__")),
        Some(&serde_json::json!("\"none\""))
    );
    let json = cached_output(root, "vite.config.mjs");
    assert_eq!(
        json["__envReads"],
        serde_json::json!(["OJ_EXTRACT_TEST_API_URL"]),
        "only the config's own reads"
    );
    assert_eq!(
        json["__envProbed"],
        serde_json::json!(["OJ_EXTRACT_TEST_FLAG"]),
        "a presence check is a probe, not a read"
    );
    assert_eq!(json["__envListed"], false);
    assert_eq!(json["__envEnumerated"], false);
    let config = "vite.config.mjs";
    assert!(serves(root, config, &env_with(&[])));
    assert!(
        !serves(
            root,
            config,
            &env_with(&[("OJ_EXTRACT_TEST_API_URL", "https://b")])
        ),
        "a var the config read changed"
    );
    assert!(
        !serves(root, config, &env_with(&[("OJ_EXTRACT_TEST_FLAG", "")])),
        "a var the config probed appeared"
    );
    assert!(serves(
        root,
        config,
        &env_with(&[("OJ_EXTRACT_TEST_UNREAD", "1")])
    ));
}

// A child the config spawns inherits the whole real environment, so its
// output may depend on any var; a child given its env reads only what that
// env was built from.
#[test]
fn a_config_that_spawns_a_child_without_an_env_lists_the_env() {
    let _g = lock();
    let inherits = app(r#"import { execFileSync } from "node:child_process";
const out = execFileSync("/bin/sh", ["-c", "echo child"], { encoding: "utf8", cwd: "/" }).trim();
export default { define: { __OUT__: JSON.stringify(out) } };"#);
    extract_vite_values_with(inherits.path(), None, "serve", "development", true).unwrap();
    let json = cached_output(inherits.path(), "vite.config.mjs");
    assert_eq!(
        json["__envEnumerated"], true,
        "an inherited env is every var"
    );

    let given = app(r#"import { execFileSync } from "node:child_process";
const env = { HOME: process.env.OJ_EXTRACT_TEST_HOME ?? "/" };
const out = execFileSync("/bin/sh", ["-c", "echo child"], { encoding: "utf8", cwd: "/", env }).trim();
export default { define: { __OUT__: JSON.stringify(out) } };"#);
    extract_vite_values_with(given.path(), None, "serve", "development", true).unwrap();
    let json = cached_output(given.path(), "vite.config.mjs");
    assert_eq!(
        json["__envEnumerated"], false,
        "a given env is the reads that built it"
    );
    assert_eq!(
        json["__envReads"],
        serde_json::json!(["OJ_EXTRACT_TEST_HOME"])
    );
}

// The engine's require shim is left out of a read's stack; the CommonJS
// module it loaded is not, so an app's own helper's reads are the config's.
#[test]
fn a_cjs_helper_of_the_apps_own_keeps_its_reads() {
    let _g = lock();
    let dir = app(r#"import id from "./build-id.cjs";
export default { define: { __ID__: JSON.stringify(id) } };"#);
    std::fs::write(
        dir.path().join("build-id.cjs"),
        "module.exports = process.env.OJ_EXTRACT_TEST_CJS ?? \"none\";\n",
    )
    .unwrap();
    extract_vite_values_with(dir.path(), None, "serve", "development", true).unwrap();
    assert_eq!(
        cached_output(dir.path(), "vite.config.mjs")["__envReads"],
        serde_json::json!(["OJ_EXTRACT_TEST_CJS"]),
        "the shim's frame is left out, the helper's own is not"
    );
}

// A config that copies the env may put any var into its result.
#[test]
fn a_config_that_copies_the_env_keys_on_all_of_it() {
    let _g = lock();
    let dir = app(r#"const all = { ...process.env };
export default { define: { __API__: JSON.stringify(all.OJ_EXTRACT_TEST_API_URL ?? "") } };"#);
    let root = dir.path();
    extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    let json = cached_output(root, "vite.config.mjs");
    // A spread lists the names, then sweeps every value: a copy, keyed as a
    // child's inherited env is, so the shell's `PWD` and `_` (which a read
    // by name keeps) leave the key with the rest of the session bookkeeping.
    // The sweep's reads are the copy's, not reads by name.
    assert_eq!(json["__envListed"], true);
    assert_eq!(json["__envEnumerated"], true, "{json}");
    assert_eq!(json["__envReads"], serde_json::json!([]), "{json}");
    let config = "vite.config.mjs";
    assert!(serves(root, config, &env_with(&[])));
    assert!(!serves(
        root,
        config,
        &env_with(&[("OJ_EXTRACT_TEST_ANY", "1")])
    ));
    assert!(!serves(
        root,
        config,
        &env_with(&[("PATH", "/elsewhere/bin")])
    ));
    assert!(serves(root, config, &env_with(&[("OLDPWD", "/elsewhere")])));
    assert!(
        serves(
            root,
            config,
            &env_with(&[("PWD", "/elsewhere"), ("_", "/usr/bin/bun")])
        ),
        "another directory, another launcher"
    );

    // A read by name beside the copy keys the entry, as it does alone.
    let dir = app(r#"const all = { ...process.env };
export default { define: { __PWD__: JSON.stringify(process.env.PWD ?? ""), __N__: String(Object.keys(all).length) } };"#);
    let root = dir.path();
    extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    let json = cached_output(root, "vite.config.mjs");
    assert_eq!(json["__envEnumerated"], true, "{json}");
    assert_eq!(json["__envReads"], serde_json::json!(["PWD"]), "{json}");
    assert!(serves(root, config, &env_with(&[])));
    assert!(
        !serves(root, config, &env_with(&[("PWD", "/elsewhere")])),
        "the directory the config read"
    );
    assert!(serves(root, config, &env_with(&[("_", "/usr/bin/bun")])));
}

// A walk that reads some keys and skips the rest is no copy: what it read
// is read by name, keyed by value (V8 asks the key's descriptor right before
// the read, as in a spread, which must not file it as a copy's own read).
#[test]
fn a_walk_that_reads_some_keys_keys_on_what_it_read() {
    let _g = lock();
    let dir = app(r#"const picked = {};
for (const k in process.env) if (k === "PATH") picked[k] = process.env[k];
export default { define: { __PATH__: JSON.stringify(picked.PATH ?? "") } };"#);
    let root = dir.path();
    extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    let json = cached_output(root, "vite.config.mjs");
    assert_eq!(json["__envListed"], true);
    assert_eq!(json["__envEnumerated"], false, "{json}");
    assert_eq!(json["__envReads"], serde_json::json!(["PATH"]), "{json}");
    let config = "vite.config.mjs";
    assert!(serves(root, config, &env_with(&[])));
    assert!(
        !serves(root, config, &env_with(&[("PATH", "/elsewhere/bin")])),
        "the value the walk read"
    );
    assert!(serves(root, config, &env_with(&[("OLDPWD", "/elsewhere")])));
}

// A walk's read of a var a config may mean stays a read by name beside a
// copy: before the copy (the listing closes without becoming one and hands
// its reads over), after it (past the first skipped key a walk is no
// sweep), and right after a listing with no reads at all (`Object.keys`,
// then `process.env._`: the last key's descriptor was the listing's).
#[test]
fn a_walk_s_read_of_a_var_the_config_may_mean_keys_the_entry_beside_a_copy() {
    let _g = lock();
    let config = "vite.config.mjs";
    let before = app(r#"let root = "";
for (const k in process.env) if (k === "PWD") root = process.env[k];
const all = { ...process.env };
export default { define: { __R__: JSON.stringify(root), __N__: String(Object.keys(all).length) } };"#);
    let after = app(r#"const all = { ...process.env };
let root = "";
for (const k in process.env) if (k === "PWD") root = process.env[k];
export default { define: { __R__: JSON.stringify(root), __N__: String(Object.keys(all).length) } };"#);
    for (dir, what) in [(&before, "before the copy"), (&after, "after the copy")] {
        let root = dir.path();
        extract_vite_values_with(root, None, "serve", "development", true).unwrap();
        let json = cached_output(root, config);
        assert_eq!(json["__envEnumerated"], true, "{what}: {json}");
        assert_eq!(
            json["__envReads"],
            serde_json::json!(["PWD"]),
            "{what}: {json}"
        );
        assert!(serves(root, config, &env_with(&[])), "{what}");
        assert!(
            !serves(root, config, &env_with(&[("PWD", "/elsewhere")])),
            "{what}: the directory the walk read"
        );
        assert!(
            serves(root, config, &env_with(&[("_", "/usr/bin/bun")])),
            "{what}"
        );
    }

    let listed = app(r#"const n = Object.keys(process.env).length;
const launcher = process.env._ ?? "";
export default { define: { __L__: JSON.stringify(launcher), __N__: String(n) } };"#);
    let root = listed.path();
    extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    let json = cached_output(root, config);
    assert_eq!(json["__envEnumerated"], false, "{json}");
    assert_eq!(json["__envReads"], serde_json::json!(["_"]), "{json}");
    assert!(
        !serves(root, config, &env_with(&[("_", "/usr/bin/bun")])),
        "the launcher the config read"
    );
}

// Vite's `loadEnv` spreads `process.env` whatever the prefix, then walks it
// again for the prefixed keys, so a config that calls it reads every value:
// a copy, like a spread of its own; what it reads by name beside the call
// still keys the entry. The fixture's `vite` is a stand-in with Vite 8.4's
// loop (the real package is not installed here).
// The env the config writes while it loads (a value computed then, as a
// git sha read into a VITE_ var) is reported by the `envPrefix` names, for
// import.meta.env; an unprefixed write (a .env loaded into process.env)
// stays out of the output, which the cache keeps on disk.
#[test]
fn a_configs_env_writes_are_reported() {
    let _g = lock();
    let dir = app(r#"process.env.VITE_FROM_CONFIG = "computed";
process.env.FIXTURE_FROM_CONFIG = "by-prefix";
process.env.OJ_EXTRACT_TEST_PLAIN = "also";
export default {
  envPrefix: ["VITE_", "FIXTURE_"],
  plugins: [{ name: "p", config() { process.env.VITE_FROM_HOOK = "hooked"; } }],
};"#);
    let root = dir.path();
    extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    let json = cached_output(root, "vite.config.mjs");
    assert_eq!(json["__envDelta"]["VITE_FROM_CONFIG"], "computed", "{json}");
    assert_eq!(json["__envDelta"]["VITE_FROM_HOOK"], "hooked", "{json}");
    assert!(
        json["__envDelta"].get("OJ_EXTRACT_TEST_PLAIN").is_none(),
        "{json}"
    );
    let mut config = oj_config::OjConfig::default();
    merge_vite_values(&mut config, parse_vite_values(&json));
    // The config's own envPrefix, adopted in the same merge, decides.
    let mut delta = config.vite_env_delta.clone();
    delta.sort();
    assert_eq!(
        delta,
        vec![
            ("FIXTURE_FROM_CONFIG".to_string(), "by-prefix".to_string()),
            ("VITE_FROM_CONFIG".to_string(), "computed".to_string()),
            ("VITE_FROM_HOOK".to_string(), "hooked".to_string()),
        ]
    );
}

#[test]
fn a_config_that_calls_load_env_copies_the_env() {
    let _g = lock();
    let dir = app(r#"import { loadEnv } from "vite";
export default ({ mode }) => {
  const env = loadEnv(mode, process.cwd(), "");
  const remote = !!process.env.SSH_CONNECTION;
  return { server: { open: !remote }, define: { __API__: JSON.stringify(env.OJ_EXTRACT_TEST_API_URL ?? "") } };
};"#);
    let vite = dir.path().join("node_modules/vite");
    std::fs::create_dir_all(&vite).unwrap();
    std::fs::write(
        vite.join("package.json"),
        r#"{"name":"vite","version":"8.4.0","type":"module","exports":{".":"./index.js"}}"#,
    )
    .unwrap();
    std::fs::write(
        vite.join("index.js"),
        r#"export const version = "8.4.0";
export function loadEnv(mode, envDir, prefixes = "VITE_") {
  prefixes = Array.isArray(prefixes) ? prefixes : [prefixes];
  const env = {};
  const processEnv = { ...process.env };
  for (const key in process.env) if (prefixes.some((p) => key.startsWith(p))) env[key] = process.env[key];
  return env;
}
"#,
    )
    .unwrap();
    let root = dir.path();
    extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    let json = cached_output(root, "vite.config.mjs");
    assert_eq!(json["__envEnumerated"], true, "{json}");
    assert_eq!(
        json["__envReads"],
        serde_json::json!(["SSH_CONNECTION"]),
        "{json}"
    );
    let config = "vite.config.mjs";
    assert!(serves(root, config, &env_with(&[])));
    assert!(!serves(
        root,
        config,
        &env_with(&[("OJ_EXTRACT_TEST_API_URL", "https://b")])
    ));
    // Keyed on presence: a login appearing misses, another login's value hits.
    assert_eq!(
        serves(
            root,
            config,
            &env_with(&[("SSH_CONNECTION", "10.0.0.2 4 10.0.0.1 22")])
        ),
        std::env::var_os("SSH_CONNECTION").is_some(),
        "the login the config tested"
    );
    assert!(serves(
        root,
        config,
        &env_with(&[("PWD", "/elsewhere"), ("_", "/usr/bin/bun")])
    ));
}

// TanStack Devtools' source-tags plugin as native-plugins.mjs knows it, with
// a stand-in transform: `tag` is the tagging; `extra` adds or replaces keys.
const SOURCE_TAGS_PLUGIN: &str = r#"import { readFileSync } from "node:fs";
const tagging = (tag, extra = {}) => ({
  name: "@tanstack/devtools:inject-source",
  enforce: "pre",
  apply(config) { return config.mode === "development"; },
  transform: { order: "pre", handler(code, id) { return tag(code, id); } },
  ...extra,
});
const tagAll = (code) => code.includes("<") ? { code: code.replace(/<([a-z]+)/g, '<$1 data-tsd-source="x:1:1"') } : null;
// As an editor's matcher: it reads the file at the id, not the code it is handed.
const tagButReactThree = (code, id) => {
  let text = "";
  try { text = readFileSync(id.split("?")[0], "utf8"); } catch {}
  return text.includes("@react-three/") ? null : tagAll(code);
};
"#;

#[test]
fn a_source_tags_plugin_is_asked_what_it_ignores_and_counts_as_native_in_a_development_serve() {
    let _g = lock();
    let dir = app(&format!(
        "{SOURCE_TAGS_PLUGIN}export default {{ plugins: [tagging(tagButReactThree)] }};"
    ));
    let root = dir.path();
    let v = extract_vite_values_with(root, None, "serve", "development", true).expect("extracts");
    assert_eq!(
        v.source_tags,
        Some(oj_config::SourceTagsFact {
            ignore_react_three: true
        })
    );
    assert_eq!(v.active_plugins, Some(0), "nothing is left for a host");

    // One that tags react-three files too.
    let dir = app(&format!(
        "{SOURCE_TAGS_PLUGIN}export default {{ plugins: [tagging(tagAll)] }};"
    ));
    let v =
        extract_vite_values_with(dir.path(), None, "serve", "development", true).expect("extracts");
    assert_eq!(
        v.source_tags,
        Some(oj_config::SourceTagsFact {
            ignore_react_three: false
        })
    );

    // A build hosts it as before (its `apply` then decides), and a serve in
    // another mode has nothing to tag for.
    let v = extract_vite_values_with(root, None, "build", "production", true).expect("extracts");
    assert!(v.source_tags.is_none());
    assert_eq!(v.active_plugins, Some(1));
    let v = extract_vite_values_with(root, None, "serve", "production", true).expect("extracts");
    assert!(v.source_tags.is_none());
}

// lovable-tagger tags at run time, through a ref, and writes no attribute:
// the one oj writes in its stead leaves react-three-fiber files alone, as
// the tagger never tripped them, and the plugin is not asked.
#[test]
fn lovable_tagger_listed_leaves_react_three_files_alone_in_a_development_serve() {
    let _g = lock();
    let dir = app(
        "export default { plugins: [{ name: \"lovable-plugin\", enforce: \"pre\", \
         transform() {} }] };",
    );
    let v =
        extract_vite_values_with(dir.path(), None, "serve", "development", true).expect("extracts");
    assert_eq!(
        v.source_tags,
        Some(oj_config::SourceTagsFact {
            ignore_react_three: true
        })
    );
    assert_eq!(v.active_plugins, Some(0), "oj does its work");
    // A build has nothing to tag for; a serve's mode is the server's to judge.
    let v =
        extract_vite_values_with(dir.path(), None, "build", "production", true).expect("extracts");
    assert!(v.source_tags.is_none());
}

#[test]
fn a_source_tags_plugin_of_another_shape_stays_hosted() {
    let _g = lock();
    // An async transform: the probe cannot read its answer.
    let dir = app(&format!(
        "{SOURCE_TAGS_PLUGIN}export default {{ plugins: [tagging(async (code) => tagAll(code))] }};"
    ));
    let v =
        extract_vite_values_with(dir.path(), None, "serve", "development", true).expect("extracts");
    assert!(v.source_tags.is_none());
    assert_eq!(v.active_plugins, Some(1));
}

// `Object.keys(process.env)` (what the `debug` package does as it loads)
// shows the names: V8 asks each key's descriptor for its enumerable bit,
// which is the listing's own step, not a read of the value.
#[test]
fn a_config_that_lists_the_env_keys_on_its_names() {
    let _g = lock();
    let dir = app(
        r#"const mine = Object.keys(process.env).filter((k) => k.startsWith("OJ_EXTRACT_TEST_"));
export default { define: { __N__: String(mine.length) } };"#,
    );
    let root = dir.path();
    extract_vite_values_with(root, None, "serve", "development", true).unwrap();
    let json = cached_output(root, "vite.config.mjs");
    assert_eq!(json["__envListed"], true);
    assert_eq!(json["__envEnumerated"], false);
    assert_eq!(json["__envReads"], serde_json::json!([]), "{json}");
    let config = "vite.config.mjs";
    assert!(serves(root, config, &env_with(&[])));
    assert!(
        !serves(root, config, &env_with(&[("OJ_EXTRACT_TEST_ANY", "1")])),
        "a name appeared"
    );
    assert!(
        serves(root, config, &env_with(&[("PATH", "/elsewhere/bin")])),
        "a value nothing read changed"
    );
}
