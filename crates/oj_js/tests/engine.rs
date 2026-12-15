// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use oj_js::EngineConfig;
use oj_js::EngineError;
use oj_js::EvalInput;
use oj_js::JsEngine;

/// Materializes an app root in a temp dir: a package.json plus the hand
/// written fixture package copied into node_modules (the fixture lives
/// outside a literal node_modules directory because the repo gitignores
/// those).
fn app_root() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("package.json"),
        r#"{"name":"fixture-app","version":"1.0.0","dependencies":{"oj-fixture":"1.0.0"}}"#,
    )
    .unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/oj-fixture");
    let dst = dir.path().join("node_modules/oj-fixture");
    std::fs::create_dir_all(&dst).unwrap();
    for entry in std::fs::read_dir(&src).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), dst.join(entry.file_name())).unwrap();
    }
    dir
}

fn engine(root: &Path) -> JsEngine {
    JsEngine::spawn(EngineConfig::new(root), None, None).unwrap()
}

/// Deadline-shape tests hang forever when the deadline path breaks; bound
/// them so a regression fails fast instead of wedging CI.
async fn within<T>(fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .expect("the call deadline never fired: the engine is wedged")
}

const fn assert_send_sync<T: Send + Sync>() {}
const _: () = assert_send_sync::<JsEngine>();

#[tokio::test]
async fn eval_source_completes_with_default_export() {
    let root = app_root();
    let engine = engine(root.path());
    let value = engine
        .eval(EvalInput::Source("export default 1 + 1;".into()), None)
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!(2));
}

#[tokio::test]
async fn eval_runs_event_loop_to_completion() {
    let root = app_root();
    let engine = engine(root.path());
    let value = engine
        .eval(EvalInput::Source(
            "export default await new Promise((resolve) => setTimeout(() => resolve('done'), 10));"
                .into(),
        ), None)
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!("done"));
}

#[tokio::test]
async fn node_builtins_work() {
    let root = app_root();
    let engine = engine(root.path());
    let value = engine
        .eval(
            EvalInput::Source(
                r#"
            import { join, basename } from "node:path";
            import { tmpdir } from "node:os";
            import { writeFileSync, readFileSync, rmSync } from "node:fs";
            const file = join(tmpdir(), `oj_js_builtin_test_${Date.now()}.txt`);
            writeFileSync(file, "roundtrip:" + basename(file));
            const text = readFileSync(file, "utf8");
            rmSync(file);
            export default text.startsWith("roundtrip:");
            "#
                .into(),
            ),
            None,
        )
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!(true));
}

#[tokio::test]
async fn bare_import_resolves_from_node_modules() {
    let root = app_root();
    let engine = engine(root.path());
    // ESM import of a CommonJS package: exercises byonm resolution plus the
    // CJS-to-ESM translation.
    let value = engine
        .eval(
            EvalInput::Source(
                r#"
            import fixture from "oj-fixture";
            export default fixture.greet("oj");
            "#
                .into(),
            ),
            None,
        )
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!("hello oj"));
}

const OVERLAPPING_IMPORTS: &str = r#"
    const modules = await Promise.all(Array.from({ length: 32 }, () => import("oj-fixture")));
    export default modules.every(m => m === modules[0] && m.default.greet("oj") === "hello oj");
"#;

// deno_core gives every import of a registered module the one module; what
// this holds is that the copies of one shared read (the waiters' carry no
// code-cache slot) register and evaluate as before.
#[tokio::test]
async fn overlapping_dynamic_imports_of_one_package_evaluate_as_one_module() {
    let root = app_root();
    let engine = engine(root.path());
    let value = within(engine.eval(EvalInput::Source(OVERLAPPING_IMPORTS.into()), None))
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!(true));
}

fn cache_entries(dir: &Path, suffix: &str) -> usize {
    let suffix = format!("-{suffix}.bin");
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(&suffix))
            .count()
    })
}

// Only the first read's copy of a shared source carries the code-cache slot,
// so the module's bytecode is written only when deno_core registers that copy
// ahead of the waiters'. Held against a run with one import of the package.
#[tokio::test]
async fn overlapping_dynamic_imports_still_fill_the_code_cache() {
    let root = app_root();
    let one = r#"
        const m = await import("oj-fixture");
        export default m.default.greet("oj") === "hello oj";
    "#;
    let mut counts = Vec::new();
    for (dir, source) in [("one", one), ("many", OVERLAPPING_IMPORTS)] {
        let cache_dir = root.path().join(dir);
        let mut config = EngineConfig::new(root.path());
        config.code_cache_dir = Some(cache_dir.clone());
        let engine = JsEngine::spawn(config, None, None).unwrap();
        let value = within(engine.eval(EvalInput::Source(source.into()), None))
            .await
            .unwrap();
        assert_eq!(value, serde_json::json!(true));
        drop(engine);
        oj_js::code_cache::flush_at_exit();
        counts.push((
            cache_entries(&cache_dir, "esm"),
            cache_entries(&cache_dir, "ana"),
        ));
    }
    assert!(
        counts[0].0 >= 1,
        "one import leaves the package's bytecode: {counts:?}"
    );
    assert_eq!(
        counts[0], counts[1],
        "(bytecode, analysis) entries, one import vs 32: {counts:?}"
    );
}

#[tokio::test]
async fn create_require_resolves_from_node_modules() {
    let root = app_root();
    let engine = engine(root.path());
    let value = engine
        .eval(
            EvalInput::Source(
                r#"
            import { createRequire } from "node:module";
            const require = createRequire(import.meta.url);
            const fixture = require("oj-fixture");
            export default fixture.answer;
            "#
                .into(),
            ),
            None,
        )
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!(42));
}

#[tokio::test]
async fn eval_path_and_call_work() {
    let root = app_root();
    std::fs::write(
        root.path().join("job.mjs"),
        r#"
        import fixture from "oj-fixture";
        export function greetTwice(name) {
            return fixture.greet(name) + "!" + fixture.greet(name);
        }
        export async function asyncAdd(a, b) {
            return a + b;
        }
        export default "loaded";
        "#,
    )
    .unwrap();
    let engine = engine(root.path());

    let value = engine
        .eval(EvalInput::Path(PathBuf::from("job.mjs")), None)
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!("loaded"));

    let value = engine
        .call("job.mjs", "greetTwice", vec![serde_json::json!("oj")], None)
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!("hello oj!hello oj"));

    let value = engine
        .call(
            "job.mjs",
            "asyncAdd",
            vec![serde_json::json!(20), serde_json::json!(22)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!(42));
}

#[tokio::test]
async fn strings_cross_the_boundary_unchanged() {
    let root = app_root();
    std::fs::write(
        root.path().join("job.mjs"),
        r#"
        export function echo(text) { return text; }
        export function units(text) { return [typeof text, text.length]; }
        export function loneSurrogate() { return "a\uD800b"; }
        "#,
    )
    .unwrap();
    let engine = engine(root.path());
    let text = "\"quoted\"\n\\ \u{2028} é 🙂 \u{0} </script>";

    let value = engine
        .call("job.mjs", "echo", vec![serde_json::json!(text)], None)
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!(text));

    let value = engine
        .call("job.mjs", "units", vec![serde_json::json!(text)], None)
        .await
        .unwrap();
    let utf16 = text.encode_utf16().count();
    assert_eq!(value, serde_json::json!(["string", utf16]));

    // Not representable in Rust: replaced, not dropped to null.
    let value = engine
        .call("job.mjs", "loneSurrogate", Vec::new(), None)
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!("a\u{FFFD}b"));
}

#[tokio::test]
async fn js_errors_are_reported_not_fatal() {
    let root = app_root();
    let engine = engine(root.path());
    let err = engine
        .eval(EvalInput::Source("throw new Error('boom');".into()), None)
        .await
        .unwrap_err();
    match err {
        EngineError::Js(message) => assert!(message.contains("boom"), "unexpected: {message}"),
        other => panic!("expected Js error, got {other:?}"),
    }
    // The engine stays usable.
    let value = engine
        .eval(
            EvalInput::Source("export default 'still alive';".into()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!("still alive"));
}

#[tokio::test]
async fn memory_cap_terminates_cleanly() {
    let root = app_root();
    let mut config = EngineConfig::new(root.path());
    config.memory_limit_bytes = Some(128 * 1024 * 1024);
    let engine = JsEngine::spawn(config, None, None).unwrap();
    let err = engine
        .eval(
            EvalInput::Source(
                r#"
            const chunks = [];
            for (;;) chunks.push(new Array(1024 * 1024).fill(Math.random()));
            "#
                .into(),
            ),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, EngineError::MemoryLimit),
        "expected MemoryLimit, got {err:?}"
    );
}

#[tokio::test]
async fn memory_cap_fails_a_parked_call_as_memory_limit_not_deadline() {
    // An async export that allocates AFTER an await blows the heap during
    // event-loop progress, where the termination can leave the promise
    // permanently unsettled: the call must fail as MemoryLimit promptly, not
    // ride out its deadline as a bogus timeout.
    let root = app_root();
    std::fs::write(
        root.path().join("hog.mjs"),
        r#"
        const hog = [];
        export async function run() {
          await new Promise((r) => setTimeout(r, 1));
          for (;;) hog.push(new Array(1024 * 1024).fill(Math.random()));
        }
        "#,
    )
    .unwrap();
    let mut config = EngineConfig::new(root.path());
    config.memory_limit_bytes = Some(128 * 1024 * 1024);
    config.default_deadline = Some(Duration::from_secs(30));
    let engine = JsEngine::spawn(config, None, None).unwrap();
    let started = std::time::Instant::now();
    let err = engine
        .call(
            root.path().join("hog.mjs").to_string_lossy().into_owned(),
            "run",
            vec![],
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, EngineError::MemoryLimit),
        "expected MemoryLimit, got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the failure must not wait out the 30s call deadline"
    );
}

#[tokio::test]
async fn background_oom_condemns_the_isolate_for_the_next_job() {
    // Background work (a timer an eval left behind) blows the cap with
    // nothing parked: the flag stays SET, so the next job fails as
    // MemoryLimit and its owner replaces the condemned isolate — instead of
    // the doubled limit compounding silently with no one told.
    let root = app_root();
    let mut config = EngineConfig::new(root.path());
    config.memory_limit_bytes = Some(128 * 1024 * 1024);
    let engine = JsEngine::spawn(config, None, None).unwrap();
    // Armed through `call`, which settles on its returned value and leaves
    // the timer as background work (an eval would wait out the event loop
    // and take the blast itself).
    std::fs::write(
        root.path().join("bomb.mjs"),
        r#"
        export function arm() {
          globalThis.hog = [];
          setTimeout(() => { for (;;) globalThis.hog.push(new Array(1024 * 1024).fill(1)); }, 10);
          return "armed";
        }
        "#,
    )
    .unwrap();
    let armed = engine
        .call(
            root.path().join("bomb.mjs").to_string_lossy().into_owned(),
            "arm",
            vec![],
            None,
        )
        .await
        .unwrap();
    assert_eq!(armed, serde_json::json!("armed"));
    // Let the timer fire and exhaust the heap during background event-loop
    // progress (the scheduler keeps polling: a live timer is not idle).
    tokio::time::sleep(Duration::from_millis(500)).await;
    let err = engine
        .eval(EvalInput::Source("export default 1;".into()), None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, EngineError::MemoryLimit),
        "the job after a background OOM must fail as MemoryLimit, got {err:?}"
    );
}

#[tokio::test]
async fn deadline_terminates_infinite_loop() {
    let root = app_root();
    let engine = engine(root.path());
    let err = within(engine.eval(
        EvalInput::Source("for (;;) {}".into()),
        Some(Duration::from_millis(500)),
    ))
    .await
    .unwrap_err();
    assert!(
        matches!(err, EngineError::Deadline),
        "expected Deadline, got {err:?}"
    );
    // The engine stays usable after a terminated job.
    let value = engine
        .eval(EvalInput::Source("export default 7;".into()), None)
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!(7));
}

#[tokio::test]
async fn deadline_times_out_a_parked_never_settling_call() {
    // The hang `terminate_execution` cannot reach: the promise never settles,
    // the event loop drains, and the scheduler parks. The park must be
    // bounded by the pending call's deadline.
    let root = app_root();
    std::fs::write(
        root.path().join("hang.mjs"),
        "export function hang() { return new Promise(() => {}); }\n\
         export function ok() { return 'alive'; }\n",
    )
    .unwrap();
    let mut config = EngineConfig::new(root.path());
    config.default_deadline = Some(Duration::from_millis(500));
    let engine = JsEngine::spawn(config, None, None).unwrap();
    let err = within(engine.call("hang.mjs", "hang", vec![], None))
        .await
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Deadline),
        "expected Deadline, got {err:?}"
    );
    // The engine stays usable after the timed-out call.
    let value = engine.call("hang.mjs", "ok", vec![], None).await.unwrap();
    assert_eq!(value, serde_json::json!("alive"));
}

#[tokio::test]
async fn deadline_terminates_an_infinite_loop_call() {
    // The busy-loop shape must keep working through the watchdog's
    // terminate_execution path.
    let root = app_root();
    std::fs::write(
        root.path().join("spin.mjs"),
        "export function spin() { for (;;) {} }\n\
         export function ok() { return 'alive'; }\n",
    )
    .unwrap();
    let mut config = EngineConfig::new(root.path());
    config.default_deadline = Some(Duration::from_millis(500));
    let engine = JsEngine::spawn(config, None, None).unwrap();
    let err = within(engine.call("spin.mjs", "spin", vec![], None))
        .await
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Deadline),
        "expected Deadline, got {err:?}"
    );
    let value = engine.call("spin.mjs", "ok", vec![], None).await.unwrap();
    assert_eq!(value, serde_json::json!("alive"));
}

#[tokio::test]
async fn a_parked_deadline_never_terminates_another_calls_js() {
    // The parked call's deadline passes while another call holds the loop in
    // synchronous JS. Only the parked call may expire; the busy one must
    // finish, not die with "execution terminated".
    let root = app_root();
    std::fs::write(
        root.path().join("mix.mjs"),
        "export function hang() { return new Promise(() => {}); }\n\
         export function busy() { const end = Date.now() + 1000; while (Date.now() < end) {} return 'done'; }\n\
         export function ok() { return 'alive'; }\n",
    )
    .unwrap();
    let engine = engine(root.path());
    let (parked, busy) = within(async {
        tokio::join!(
            engine.call("mix.mjs", "hang", vec![], Some(Duration::from_millis(300))),
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                engine.call("mix.mjs", "busy", vec![], None).await
            },
        )
    })
    .await;
    assert_eq!(busy.unwrap(), serde_json::json!("done"));
    assert!(
        matches!(parked, Err(EngineError::Deadline)),
        "expected Deadline, got {parked:?}"
    );
    let value = engine.call("mix.mjs", "ok", vec![], None).await.unwrap();
    assert_eq!(value, serde_json::json!("alive"));
}

#[tokio::test]
async fn a_setup_deadline_never_terminates_a_parked_calls_continuation() {
    // Evaluating a module with top-level await drives the event loop, so a
    // parked call's continuation runs inside another call's setup. The
    // setup's deadline must not kill it: a killed continuation never
    // settles, and its call would hang forever.
    let root = app_root();
    std::fs::write(
        root.path().join("parked.mjs"),
        "export async function slow() { await new Promise((r) => setTimeout(r, 100)); \
         const end = Date.now() + 800; while (Date.now() < end) {} return 'done'; }\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("tla.mjs"),
        "await new Promise((r) => setTimeout(r, 1500));\nexport function a() { return 'a'; }\n",
    )
    .unwrap();
    let engine = engine(root.path());
    let (parked, late) = within(async {
        tokio::join!(engine.call("parked.mjs", "slow", vec![], None), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            engine
                .call("tla.mjs", "a", vec![], Some(Duration::from_millis(200)))
                .await
        })
    })
    .await;
    assert_eq!(parked.unwrap(), serde_json::json!("done"));
    assert!(
        matches!(late, Err(EngineError::Deadline)),
        "expected Deadline, got {late:?}"
    );
}

#[tokio::test]
async fn no_deadline_call_parks_indefinitely_without_timing_out() {
    // SSR semantics: without a deadline a pending call parks for as long as
    // it takes, and the parked scheduler still serves other calls.
    let root = app_root();
    std::fs::write(
        root.path().join("park.mjs"),
        "export function park() { return new Promise(() => {}); }\n\
         export function ok() { return 'alive'; }\n",
    )
    .unwrap();
    let engine = engine(root.path());
    let parked = engine.call("park.mjs", "park", vec![], None);
    tokio::pin!(parked);
    let raced = tokio::time::timeout(Duration::from_millis(700), parked.as_mut()).await;
    assert!(raced.is_err(), "a no-deadline call must stay parked");
    let value = engine.call("park.mjs", "ok", vec![], None).await.unwrap();
    assert_eq!(value, serde_json::json!("alive"));
}

#[test]
fn two_engines_run_concurrently() {
    // init_platform must hold across engines spawned from different threads.
    let run = || {
        let root = app_root();
        let engine = engine(root.path());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let value = rt
            .block_on(engine.eval(
                EvalInput::Source("export default [1, 2, 3].map((n) => n * 2);".into()),
                None,
            ))
            .unwrap();
        assert_eq!(value, serde_json::json!([2, 4, 6]));
    };
    let a = std::thread::spawn(run);
    let b = std::thread::spawn(run);
    a.join().unwrap();
    b.join().unwrap();
}

/// Loads a real napi addon through createRequire. Needs npm and network, so it
/// is ignored by default; run it with:
///
/// ```sh
/// cargo test -p oj_js -- --ignored napi
/// ```
///
/// Loading a `.node` addon resolves napi_* symbols against the running
/// executable, so this doubles as a check that the test binary exports them
/// (the `oj` binary gets them explicitly via `deno_napi::print_linker_flags`
/// in crates/oj/build.rs).
#[tokio::test]
#[ignore = "needs npm + network; see doc comment"]
async fn napi_addon_loads() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("package.json"),
        r#"{"name":"napi-fixture","version":"1.0.0"}"#,
    )
    .unwrap();
    let status = std::process::Command::new("npm")
        .args(["install", "lightningcss@1"])
        .current_dir(root.path())
        .status()
        .expect("npm must be installed to run this test");
    assert!(status.success(), "npm install failed");

    let engine = engine(root.path());
    let value = engine
        .eval(
            EvalInput::Source(
                r#"
            import { createRequire } from "node:module";
            const require = createRequire(import.meta.url);
            const css = require("lightningcss");
            const out = css.transform({
                filename: "t.css",
                code: new TextEncoder().encode(".a { color: #ff0000; }"),
                minify: true,
            });
            export default new TextDecoder().decode(out.code);
            "#
                .into(),
            ),
            None,
        )
        .await
        .unwrap();
    assert_eq!(value, serde_json::json!(".a{color:red}"));
}

/// The ModuleHost seam: a host serving synthetic versioned modules, exercised
/// the way oj's SSR runner uses it (version-stamped specifiers, invalidation
/// by bumping versions up the importer chain, externals falling through to
/// byonm resolution).
mod host_seam {
    use super::*;
    use std::collections::HashMap;
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::sync::Mutex;

    use oj_js::HostModule;
    use oj_js::HostModuleType;
    use oj_js::HostRequest;
    use oj_js::HostResolved;
    use oj_js::ModuleHost;

    /// Serves modules from an in-memory map under `test://m/<id>?v=<version>`.
    /// Relative imports resolve to the current version of the named module;
    /// specifiers in `externals` defer to the engine's own node resolution.
    #[derive(Default)]
    struct TestHost {
        modules: Mutex<HashMap<String, String>>,
        versions: Mutex<HashMap<String, u64>>,
        externals: Mutex<HashSet<String>>,
    }

    impl TestHost {
        fn set(&self, id: &str, code: &str) {
            self.modules
                .lock()
                .unwrap()
                .insert(id.to_string(), code.to_string());
        }

        fn bump(&self, id: &str) {
            *self
                .versions
                .lock()
                .unwrap()
                .entry(id.to_string())
                .or_insert(0) += 1;
        }

        fn spec(&self, id: &str) -> String {
            let v = self.versions.lock().unwrap().get(id).copied().unwrap_or(0);
            format!("test://m/{id}?v={v}")
        }

        fn id_of(specifier: &str) -> Option<String> {
            let rest = specifier.strip_prefix("test://m/")?;
            Some(rest.split('?').next().unwrap_or(rest).to_string())
        }
    }

    impl TestHost {
        fn resolve(&self, specifier: &str) -> Result<Option<HostResolved>, String> {
            if self.externals.lock().unwrap().contains(specifier) {
                return Ok(Some(HostResolved::External(specifier.to_string())));
            }
            let id = specifier.trim_start_matches("./");
            if self.modules.lock().unwrap().contains_key(id) {
                return Ok(Some(HostResolved::Url(self.spec(id))));
            }
            Ok(None)
        }

        fn load(&self, specifier: &str) -> Result<Option<HostModule>, String> {
            let Some(id) = TestHost::id_of(specifier) else {
                return Ok(None);
            };
            match self.modules.lock().unwrap().get(&id) {
                Some(code) => Ok(Some(HostModule {
                    code: code.clone(),
                    module_type: HostModuleType::JavaScript,
                })),
                None => Err(format!("host has no module \"{id}\"")),
            }
        }

        /// Spawns a serving loop for this host and returns the engine's end.
        fn link(self: &Arc<Self>) -> ModuleHost {
            let (link, mut requests) = ModuleHost::channel();
            let host = Arc::clone(self);
            tokio::spawn(async move {
                while let Some(request) = requests.recv().await {
                    match request {
                        HostRequest::Resolve {
                            specifier, reply, ..
                        } => {
                            let _ = reply.send(host.resolve(&specifier));
                        }
                        HostRequest::Load {
                            specifier, reply, ..
                        } => {
                            let _ = reply.send(host.load(&specifier));
                        }
                    }
                }
            });
            link
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn synthetic_modules_resolve_and_load_through_the_host() {
        let root = app_root();
        let host = Arc::new(TestHost::default());
        host.set("dep", r#"export const word = "world";"#);
        host.set(
            "entry",
            r#"import { word } from "./dep";
               export function greet(name) { return `${name} ${word}`; }"#,
        );
        let engine =
            JsEngine::spawn(EngineConfig::new(root.path()), Some(host.link()), None).unwrap();
        let value = engine
            .call(
                host.spec("entry"),
                "greet",
                vec![serde_json::json!("hello")],
                None,
            )
            .await
            .unwrap();
        assert_eq!(value, serde_json::json!("hello world"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn version_bumps_reevaluate_changed_modules_and_keep_state() {
        let root = app_root();
        let host = Arc::new(TestHost::default());
        // Both modules count their evaluations in globals, so instance reuse
        // is observable: an unchanged specifier must reuse the instance (the
        // count stays), a bumped one must evaluate fresh.
        host.set(
            "dep",
            "export const stamp = (globalThis.__depRuns = (globalThis.__depRuns ?? 0) + 1);",
        );
        host.set(
            "entry",
            r#"import { stamp } from "./dep";
               const run = (globalThis.__entryRuns = (globalThis.__entryRuns ?? 0) + 1);
               export function stat() { return { stamp, run }; }"#,
        );
        let engine =
            JsEngine::spawn(EngineConfig::new(root.path()), Some(host.link()), None).unwrap();

        let first = engine
            .call(host.spec("entry"), "stat", vec![], None)
            .await
            .unwrap();
        assert_eq!(first, serde_json::json!({ "stamp": 1, "run": 1 }));

        // Same specifier: fully cached, nothing re-evaluates.
        let again = engine
            .call(host.spec("entry"), "stat", vec![], None)
            .await
            .unwrap();
        assert_eq!(again, serde_json::json!({ "stamp": 1, "run": 1 }));

        // The entry changed: its version (and only its version) bumps. The
        // fresh entry instance re-links against the untouched dep instance.
        host.bump("entry");
        let entry_only = engine
            .call(host.spec("entry"), "stat", vec![], None)
            .await
            .unwrap();
        assert_eq!(entry_only, serde_json::json!({ "stamp": 1, "run": 2 }));

        // The dep changed: the bump propagates up the importer chain (dep and
        // entry both), so both evaluate fresh.
        host.bump("dep");
        host.bump("entry");
        let both = engine
            .call(host.spec("entry"), "stat", vec![], None)
            .await
            .unwrap();
        assert_eq!(both, serde_json::json!({ "stamp": 2, "run": 3 }));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn external_specifiers_fall_through_to_byonm() {
        let root = app_root();
        let host = Arc::new(TestHost::default());
        host.externals.lock().unwrap().insert("oj-fixture".into());
        host.set(
            "entry",
            r#"import fixture from "oj-fixture";
               export function greet(name) { return fixture.greet(name); }"#,
        );
        let engine =
            JsEngine::spawn(EngineConfig::new(root.path()), Some(host.link()), None).unwrap();
        let value = engine
            .call(
                host.spec("entry"),
                "greet",
                vec![serde_json::json!("oj")],
                None,
            )
            .await
            .unwrap();
        assert_eq!(value, serde_json::json!("hello oj"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_calls_share_the_isolate_without_serializing() {
        let root = app_root();
        let host = Arc::new(TestHost::default());
        // Two in-flight calls hand each other the baton: neither can finish
        // if the engine serializes jobs.
        host.set(
            "entry",
            r#"const state = (globalThis.__baton ??= { resolve: null, waiter: null });
               export function waitForBaton() {
                 return new Promise((resolve) => { state.resolve = resolve; });
               }
               export function handBaton(value) {
                 if (!state.resolve) return "no waiter";
                 state.resolve(value);
                 return "handed";
               }"#,
        );
        let engine = Arc::new(
            JsEngine::spawn(EngineConfig::new(root.path()), Some(host.link()), None).unwrap(),
        );
        let spec = host.spec("entry");
        let waiter = {
            let engine = engine.clone();
            let spec = spec.clone();
            tokio::spawn(async move { engine.call(spec, "waitForBaton", vec![], None).await })
        };
        // Let the waiter's call reach its pending promise before handing off.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let handed = engine
            .call(spec, "handBaton", vec![serde_json::json!("relay")], None)
            .await
            .unwrap();
        assert_eq!(handed, serde_json::json!("handed"));
        let waited = waiter.await.unwrap().unwrap();
        assert_eq!(waited, serde_json::json!("relay"));
    }
}

#[tokio::test]
async fn code_cache_persists_and_later_engines_still_run() {
    let root = app_root();
    let cache_dir = root.path().join("cc");
    std::fs::write(
        root.path().join("main.mjs"),
        r#"
        import fixture from "oj-fixture";
        export function run() { return fixture.greet("cache"); }
        "#,
    )
    .unwrap();

    let mut config = EngineConfig::new(root.path());
    config.code_cache_dir = Some(cache_dir.clone());

    // First engine: cold cache — must run and leave compiled entries behind
    // (the disk ESM module plus the CJS fixture's bytecode/analysis).
    let engine = JsEngine::spawn(config.clone(), None, None).unwrap();
    let value = engine.call("main.mjs", "run", vec![], None).await.unwrap();
    assert_eq!(value, serde_json::json!("hello cache"));
    drop(engine);
    // A dropped engine's entries land on a writer thread; the exit flush
    // waits for it.
    oj_js::code_cache::flush_at_exit();
    let entries = std::fs::read_dir(&cache_dir)
        .expect("cache dir was created")
        .count();
    assert!(entries > 0, "compiled entries were persisted");

    // Second engine: warm cache — same behavior, entries consumed not grown
    // for unchanged sources. Drop joins the worker thread, and shutdown
    // flushes pending code-cache writes before the loop exits, so this count
    // is exact: without that flush an engine dropped right after its last
    // call loses entries the next engine then re-writes (a CI-load flake).
    let engine = JsEngine::spawn(config, None, None).unwrap();
    let value = engine.call("main.mjs", "run", vec![], None).await.unwrap();
    assert_eq!(value, serde_json::json!("hello cache"));
    drop(engine);
    oj_js::code_cache::flush_at_exit();
    assert_eq!(std::fs::read_dir(&cache_dir).unwrap().count(), entries);

    // An edited source must not execute stale bytecode.
    std::fs::write(
        root.path().join("main.mjs"),
        r#"
        import fixture from "oj-fixture";
        export function run() { return fixture.greet("fresh"); }
        "#,
    )
    .unwrap();
    let mut config = EngineConfig::new(root.path());
    config.code_cache_dir = Some(cache_dir);
    let engine = JsEngine::spawn(config, None, None).unwrap();
    let value = engine.call("main.mjs", "run", vec![], None).await.unwrap();
    assert_eq!(value, serde_json::json!("hello fresh"));
}

/// Regression: an [`oj_js::EngineRegistry`] holds only WEAK job senders.
/// A strong entry keeps the dropped engine's channel open, its thread never
/// exits, and drop's join hangs the caller — a one-shot config extraction
/// then wedges its whole build for the extract timeout.
#[test]
fn dropping_an_engine_is_not_blocked_by_its_registry() {
    let root = app_root();
    let registry = oj_js::EngineRegistry::new();
    let done = std::sync::mpsc::channel();
    let path = root.path().to_path_buf();
    let handle = registry.clone();
    std::thread::spawn(move || {
        let mut config = EngineConfig::new(&path);
        config.registry = Some(handle);
        let engine = JsEngine::spawn(config, None, None).unwrap();
        drop(engine);
        let _ = done.0.send(());
    });
    done.1
        .recv_timeout(Duration::from_secs(20))
        .expect("engine drop deadlocked: the registry is keeping the job channel open");
}

/// The fan-out reaches a live registered engine and reports it collected; a
/// dropped engine is pruned rather than counted.
#[test]
fn registry_gc_counts_only_live_engines() {
    let root = app_root();
    let registry = oj_js::EngineRegistry::new();
    let mut config = EngineConfig::new(root.path());
    config.registry = Some(registry.clone());
    let engine = JsEngine::spawn(config, None, None).unwrap();
    assert_eq!(registry.collect_garbage(Duration::from_secs(10)), 1);
    drop(engine);
    assert_eq!(
        registry.collect_garbage(Duration::from_secs(10)),
        0,
        "a dropped engine must be pruned, not counted"
    );
}

/// A plugin that spawns oj itself (Lovable's StyleX compiler runs
/// `oj stylex serve` from `OJ_BINARY`, the binary hosting the build) must
/// have its arguments reach the child as given. Deno's node compat rewrites a
/// spawn of its own executable into a `deno run` of the first argument unless
/// the runtime is a standalone binary, which oj's is: here the executable is
/// this test binary, whose `--list` prints its tests only when untouched.
#[tokio::test]
async fn a_spawn_of_the_own_executable_keeps_its_arguments() {
    let root = app_root();
    let engine = engine(root.path());
    let value = engine
        .eval(
            EvalInput::Source(
                r#"
            import { spawnSync } from "node:child_process";
            const child = spawnSync(process.execPath, ["--list", "--format", "terse"], { encoding: "utf8" });
            export default { status: child.status, listed: child.stdout.includes("own_executable_keeps_its_arguments"), stderr: child.stderr.slice(0, 200) };
            "#
                .into(),
            ),
            None,
        )
        .await
        .unwrap();
    assert_eq!(value["listed"], serde_json::json!(true), "{value}");
    assert_eq!(value["status"], serde_json::json!(0), "{value}");
}
