// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use super::*;

/// What extraction records for `@lovable.dev/vite-tanstack-config`'s
/// defaults: errors in dev, `**/server/**` and `server-only` denied to the
/// client on top of Start's own rules.
fn lovable_options() -> Value {
    serde_json::json!({
        "version": "1.171.49",
        "srcDirectory": "src",
        "enabled": true,
        "devBehavior": "error",
        "mockAccess": "error",
        "onViolation": false,
        "include": [],
        "exclude": [],
        "ignoreImporters": [],
        "client": {
            "specifiers": [{ "text": "server-only" }],
            "files": [{ "text": "**/server/**" }],
            "excludeFiles": null,
        },
        "server": { "specifiers": null, "files": null, "excludeFiles": null },
        "maxTraceDepth": null,
    })
}

/// `tanstackStart({ rsc: { enabled: true } })` is declined: its plugin list
/// is another one (a third environment, the RSC plugins), which the
/// package runs; `rsc` off, or unrecorded, changes nothing.
#[test]
fn an_app_with_rsc_on_keeps_the_package() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut options = lovable_options();
    options["rsc"] = Value::Bool(true);
    assert!(ImportProtection::native(&root, Some(&options)).is_none());
    options["rsc"] = Value::Bool(false);
    assert!(ImportProtection::native(&root, Some(&options)).is_some());
    assert!(ImportProtection::native(&root, Some(&lovable_options())).is_some());
}

struct App {
    _dir: tempfile::TempDir,
    root: String,
    ip: Arc<ImportProtection>,
}

fn app_with(options: &Value, files: &[(&str, &str)]) -> App {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for (name, code) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, code).unwrap();
    }
    let ip = ImportProtection::native(&root, Some(options)).expect("native import protection");
    App {
        _dir: dir,
        root: root.to_string_lossy().into_owned(),
        ip,
    }
}

fn app(files: &[(&str, &str)]) -> App {
    app_with(&lovable_options(), files)
}

impl App {
    fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.root)
    }

    /// One import as a bundle resolves it: `to` is the file `source` names.
    fn import(&self, side: Side, from: &str, source: &str, to: &str) -> Result<(), String> {
        let from = self.path(from);
        match self.ip.before_resolve(side, &from, source) {
            Before::Pass | Before::Virtual(_) | Before::Mocked(_) => Ok(()),
            Before::Denied(message) => Err(message),
            Before::Check => self
                .ip
                .after_resolve(side, &from, source, Some(&self.path(to)))
                .map(|_| ()),
        }
    }
}

const ROUTER: &str = "import { createRouter } from \"@tanstack/react-router\";\n\nimport { routeTree } from \"./routeTree.gen\";\n";
const ROUTE_TREE: &str = "import { Route as IndexRouteImport } from \"./routes/index\";\n";

#[test]
fn a_denied_file_reads_as_starts_message() {
    let app = app(&[
        ("src/router.tsx", ROUTER),
        ("src/routeTree.gen.ts", ROUTE_TREE),
        (
            "src/routes/index.tsx",
            "import { readSecret } from \"../server/secret\";\n\nexport function Index() {\n  return (\n    <img\n      alt={readSecret()}\n    />\n  );\n}\n",
        ),
        ("src/server/secret.ts", "export const readSecret = () => 1;\n"),
    ]);
    let client = Side::Client;
    app.import(
        client,
        "src/router.tsx",
        "./routeTree.gen",
        "src/routeTree.gen.ts",
    )
    .unwrap();
    app.import(
        client,
        "src/routeTree.gen.ts",
        "./routes/index",
        "src/routes/index.tsx",
    )
    .unwrap();
    let denied = app
        .import(
            client,
            "src/routes/index.tsx?tsr-split=component",
            "../server/secret",
            "src/server/secret.ts",
        )
        .unwrap_err();
    assert_eq!(
        denied,
        r#"
[import-protection] Import denied in client environment

  Denied by file pattern: **/server/**
  Importer: src/routes/index.tsx:6:12
  Import: "../server/secret"
  Resolved: src/server/secret.ts

  Trace:
    1. src/router.tsx:3:28 (entry) (import "./routeTree.gen")
    2. src/routeTree.gen.ts:1:44 (import "./routes/index")
    3. src/routes/index.tsx:6:12 (import "../server/secret")

  Code:
    4 |   return (
    5 |     <img
  > 6 |       alt={readSecret()}
      |            ^
    7 |     />
    8 |   );

  src/routes/index.tsx:6:12

  Suggestions:
    - Use createServerFn().handler(() => ...) to keep the logic on the server and call it from the client via an RPC bridge
    - Use createServerOnlyFn(() => ...) to mark it as server-only (it will throw if accidentally called from the client)
    - Use createIsomorphicFn().client(() => ...).server(() => ...) to provide separate client and server implementations
    - Move the server-only import out of this file into a separate .server.ts module that is not imported by any client code
"#
    );
}

#[test]
fn a_use_inside_a_server_function_is_not_where_the_violation_points() {
    let app = app(&[
        (
            "src/a.ts",
            "import { db } from \"./server/db\";\nconst load = createServerFn().handler(() => db.all());\nexport const leak = db;\n",
        ),
        ("src/server/db.ts", "export const db = {};\n"),
    ]);
    let denied = app
        .import(Side::Client, "src/a.ts", "./server/db", "src/server/db.ts")
        .unwrap_err();
    assert!(denied.contains("  Importer: src/a.ts:3:21\n"), "{denied}");
}

#[test]
fn a_denied_specifier_is_reported_before_it_resolves() {
    let app = app(&[("src/a.ts", "import \"server-only\";\n")]);
    let before = app
        .ip
        .before_resolve(Side::Client, &app.path("src/a.ts"), "server-only");
    let Before::Denied(message) = before else {
        panic!("{before:?}");
    };
    assert!(
        message.contains("  Denied by specifier pattern: server-only\n  Importer: src/a.ts:1:9\n  Import: \"server-only\"\n\n  Trace:"),
        "{message}"
    );
    // The server may import it.
    assert_eq!(
        app.ip
            .before_resolve(Side::Server, &app.path("src/a.ts"), "server-only"),
        Before::Check
    );
}

#[test]
fn a_marked_module_is_denied_to_the_other_side() {
    let app = app(&[
        ("src/a.ts", "import { db } from \"./db\";\ndb();\n"),
        (
            "src/db.ts",
            "import \"@tanstack/react-start/server-only\";\nexport const db = () => 1;\n",
        ),
    ]);
    let marker = "@tanstack/react-start/server-only";
    // The server render reads the marker first and takes the marker module.
    assert_eq!(
        app.ip
            .before_resolve(Side::Server, &app.path("src/db.ts"), marker),
        Before::Virtual("\0tanstack-start-import-protection:marker:server-only".into())
    );
    let denied = app
        .import(Side::Client, "src/a.ts", "./db", "src/db.ts")
        .unwrap_err();
    assert!(
        denied.contains("  Denied by marker: module is restricted to the opposite environment\n  Importer: src/a.ts:2:1\n"),
        "{denied}"
    );
    // The marked module's own import is the violation where the client
    // reaches it before any importer was checked against the marker.
    let Before::Denied(own) = app
        .ip
        .before_resolve(Side::Client, &app.path("src/db.ts"), marker)
    else {
        panic!("the client took a server-only marker");
    };
    assert!(own.contains("  Importer: src/db.ts:1:9\n"), "{own}");
}

#[test]
fn a_file_with_both_markers_is_refused() {
    let app = app(&[("src/a.ts", "")]);
    let file = app.path("src/a.ts");
    app.ip
        .before_resolve(Side::Server, &file, "@tanstack/react-start/server-only");
    assert_eq!(
        app.ip
            .before_resolve(Side::Server, &file, "@tanstack/react-start/client-only"),
        Before::Denied(
            "[import-protection] File \"src/a.ts\" has both server-only and client-only markers. This is not allowed."
                .into()
        )
    );
}

/// An edit of `path`: its modification time moves on by a second.
fn touch(path: &str) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    let modified = file.metadata().unwrap().modified().unwrap();
    file.set_modified(modified + std::time::Duration::from_secs(1))
        .unwrap();
}

#[test]
fn an_edit_forgets_the_files_marker() {
    // The file names the marker it imports: a stamp is kept for one that
    // does (`read` hashes no other).
    let marked = "import \"@tanstack/react-start/server-only\";\n";
    let app = app(&[("src/a.ts", "import \"./db\";\n"), ("src/db.ts", marked)]);
    let db = app.path("src/db.ts");
    app.ip.read(Side::Server, &db, marked);
    app.ip
        .before_resolve(Side::Server, &db, "@tanstack/react-start/server-only");
    assert!(app
        .import(Side::Client, "src/a.ts", "./db", "src/db.ts")
        .is_err());
    // A change notification for the file as it was read keeps the marker,
    // and so does one for a rewrite of the same text (the modification
    // time alone moved).
    app.ip.changed(Side::Server, &db);
    assert!(app
        .import(Side::Client, "src/a.ts", "./db", "src/db.ts")
        .is_err());
    touch(&db);
    app.ip.changed(Side::Server, &db);
    assert!(app
        .import(Side::Client, "src/a.ts", "./db", "src/db.ts")
        .is_err());
    // An edit drops it.
    std::fs::write(&db, "export {};\n").unwrap();
    app.ip.changed(Side::Server, &db);
    app.import(Side::Client, "src/a.ts", "./db", "src/db.ts")
        .unwrap();
}

#[test]
fn an_edit_after_a_sides_read_drops_the_marker_whatever_the_modification_time() {
    // The server read db.ts with its marker; before it resolved the marker
    // import, an edit took the marker out and left the modification time
    // as it was (a copy with `cp -p`, two writes in one clock tick). The
    // notification for that edit drops the marker: the file has none now.
    let app = mock_app(&[
        (
            "src/db.ts",
            "import \"@tanstack/react-start/server-only\";\nexport const db = () => 1;\n",
        ),
        ("src/b.ts", "import { db } from \"./db\";\n"),
    ]);
    let marker = "@tanstack/react-start/server-only";
    let db = app.path("src/db.ts");
    let b = app.path("src/b.ts");
    let old = std::fs::read_to_string(&db).unwrap();
    app.ip.read(Side::Server, &db, &old);
    let modified = std::fs::metadata(&db).unwrap().modified().unwrap();
    std::fs::write(&db, "export const db = () => 1;\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&db)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert!(matches!(
        app.ip.before_resolve(Side::Server, &db, marker),
        Before::Virtual(_)
    ));
    app.ip.changed(Side::Client, &db);
    assert!(
        matches!(
            app.ip
                .after_resolve(Side::Client, &b, "./db", Some(&db))
                .unwrap(),
            After::Keep
        ),
        "the marker outlived the edit"
    );
}

#[test]
fn one_edit_notified_twice_keeps_the_marker_the_other_side_re_read() {
    // The client bundle and the server render learn of an edit at different
    // times. The client's notification clears the marker, the client reads
    // the edited file and records it again; the server's notification for
    // the same edit must not drop it, or a client bundle in between would
    // take the server-only module with no violation.
    let app = mock_app(&[
        (
            "src/db.ts",
            "import \"@tanstack/react-start/server-only\";\nexport const db = () => 1;\n",
        ),
        (
            "src/b.ts",
            "import { db } from \"./db\";\nexport const n = db();\n",
        ),
    ]);
    let marker = "@tanstack/react-start/server-only";
    let db = app.path("src/db.ts");
    let b = app.path("src/b.ts");
    let text = std::fs::read_to_string(&db).unwrap();
    app.ip.read(Side::Server, &db, &text);
    assert!(matches!(
        app.ip.before_resolve(Side::Server, &db, marker),
        Before::Virtual(_)
    ));
    let edited = format!("{text}// edited\n");
    std::fs::write(&db, &edited).unwrap();
    app.ip.changed(Side::Client, &db);
    app.ip.read(Side::Client, &db, &edited);
    assert!(matches!(
        app.ip.before_resolve(Side::Client, &db, marker),
        Before::Mocked(_)
    ));
    app.ip.changed(Side::Server, &db);
    let After::Mocked(mocked) = app
        .ip
        .after_resolve(Side::Client, &b, "./db", Some(&db))
        .unwrap()
    else {
        panic!("the marker was dropped");
    };
    assert_eq!(
        edge_payload(mocked.id.as_deref().unwrap())["exports"],
        serde_json::json!(["db"])
    );
}

#[test]
fn a_file_denied_on_both_sides_is_warned_about_on_each() {
    // Start's seenViolations is per environment: the same import is one
    // violation in the client environment and another in the server's.
    let mut options = start_defaults();
    options["client"]["files"] = serde_json::json!([{ "text": "**/legacy/**" }]);
    let app = app_with(
        &options,
        &[
            (
                "src/routes/index.tsx",
                "import { widget } from \"../legacy/widget.client\";\nexport const Index = () => widget();\n",
            ),
            ("src/legacy/widget.client.ts", "export const widget = () => 1;\n"),
        ],
    );
    let index = app.path("src/routes/index.tsx");
    let widget = app.path("src/legacy/widget.client.ts");
    for (side, denied) in [
        (
            Side::Client,
            "client environment\n\n  Denied by file pattern: **/legacy/**\n",
        ),
        (
            Side::Server,
            "server environment\n\n  Denied by file pattern: **/*.client.*\n",
        ),
    ] {
        let After::Mocked(mocked) = app
            .ip
            .after_resolve(side, &index, "../legacy/widget.client", Some(&widget))
            .unwrap()
        else {
            panic!("not mocked on {side:?}");
        };
        assert_eq!(mocked.warnings.len(), 1, "{side:?}: {:?}", mocked.warnings);
        assert!(
            mocked.warnings[0].contains(denied),
            "{}",
            mocked.warnings[0]
        );
    }
}

#[test]
fn a_dropped_mock_is_withdrawn_so_the_next_check_warns() {
    let app = mock_app(&[
        ("src/a.ts", "import { token } from \"./secret.server\";\n"),
        (
            "src/secret.server.ts",
            "import \"@tanstack/react-start/server-only\";\nexport const token = 1;\n",
        ),
    ]);
    let a = app.path("src/a.ts");
    let secret = app.path("src/secret.server.ts");
    let check = || match app
        .ip
        .after_resolve(Side::Client, &a, "./secret.server", Some(&secret))
    {
        Ok(After::Mocked(mocked)) => mocked,
        other => panic!("{other:?}"),
    };
    let first = check();
    assert_eq!(first.warnings.len(), 1);
    assert!(check().warnings.is_empty());
    // A caller that could not print the warnings hands the answer back.
    app.ip.withdraw(first);
    assert_eq!(check().warnings.len(), 1);
    // The retro-marker warnings of a marker import are withdrawn with it.
    let Before::Mocked(mocked) =
        app.ip
            .before_resolve(Side::Client, &secret, "@tanstack/react-start/server-only")
    else {
        panic!("not mocked");
    };
    assert_eq!(mocked.warnings.len(), 2, "{:?}", mocked.warnings);
    app.ip.withdraw(mocked);
    let Before::Mocked(again) =
        app.ip
            .before_resolve(Side::Client, &secret, "@tanstack/react-start/server-only")
    else {
        panic!("not mocked");
    };
    // The marked file's own violation again, and the retro pass with it:
    // the answer it ran for was withdrawn, so a.ts, which reached the file
    // before its marker, is still to be warned about.
    assert_eq!(again.warnings.len(), 2, "{:?}", again.warnings);
    assert!(again.warnings[0].contains("  Importer: src/secret.server.ts:1:9\n"));
    assert!(
        again.warnings[1].contains("  Importer: src/a.ts:1:24\n"),
        "{}",
        again.warnings[1]
    );
    // Accepted, the pass is done: a later resolve of the marker warns no more.
    let Before::Mocked(accepted) =
        app.ip
            .before_resolve(Side::Client, &secret, "@tanstack/react-start/server-only")
    else {
        panic!("not mocked");
    };
    assert!(accepted.warnings.is_empty(), "{:?}", accepted.warnings);
}

#[test]
#[cfg(unix)]
fn a_violations_files_are_read_with_the_lock_released() {
    // The importer is a named pipe: reading it blocks until the test writes
    // it. A violation's message reads the importer (and the files of its
    // trace), so that read must not hold the shared state, or the other
    // side's resolves wait behind one slow importer file.
    let app = app(&[
        ("src/server/secret.ts", "export const token = 1;\n"),
        ("src/b.ts", "import { c } from \"./c\";\n"),
        ("src/c.ts", "export const c = 1;\n"),
    ]);
    let a = app.path("src/a.ts");
    let pipe = std::ffi::CString::new(a.as_str()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    let ip = Arc::clone(&app.ip);
    let secret = app.path("src/server/secret.ts");
    let blocked = std::thread::spawn({
        let ip = Arc::clone(&ip);
        let a = a.clone();
        move || {
            ip.after_resolve(Side::Client, &a, "./server/secret", Some(&secret))
                .unwrap_err()
        }
    });
    // Until the pipe has a writer, the violation's thread sits in the read.
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!blocked.is_finished(), "the importer was not read");
    let (done, other) = std::sync::mpsc::channel();
    std::thread::spawn({
        let ip = Arc::clone(&ip);
        let b = app.path("src/b.ts");
        let c = app.path("src/c.ts");
        move || {
            let answer = ip.after_resolve(Side::Server, &b, "./c", Some(&c));
            let _ = done.send(answer);
        }
    });
    let answer = other.recv_timeout(std::time::Duration::from_secs(5));
    // The pipe gets its text either way, so the blocked thread ends.
    std::fs::write(&a, "import { token } from \"./server/secret\";\n").unwrap();
    let denied = blocked.join().unwrap();
    assert!(
        matches!(answer, Ok(Ok(After::Keep))),
        "the other side's resolve waited on the importer's read: {answer:?}"
    );
    assert!(
        denied.contains("  Importer: src/a.ts:1:24\n"),
        "the message was built off the text read: {denied}"
    );
}

#[test]
fn under_log_always_every_resolve_warns() {
    let mut options = start_defaults();
    options["log"] = "always".into();
    let app = app_with(
        &options,
        &[
            ("src/a.ts", "import { token } from \"./secret.server\";\n"),
            ("src/secret.server.ts", "export const token = 1;\n"),
        ],
    );
    let a = app.path("src/a.ts");
    let secret = app.path("src/secret.server.ts");
    for _ in 0..2 {
        let After::Mocked(mocked) = app
            .ip
            .after_resolve(Side::Client, &a, "./secret.server", Some(&secret))
            .unwrap()
        else {
            panic!("not mocked");
        };
        assert_eq!(mocked.warnings.len(), 1);
    }
    // `"once"`, and an extraction from before `log` was recorded, dedupe;
    // a mode this module does not know stays with Start's plugin.
    let dir = tempfile::tempdir().unwrap();
    let native = |log: Value| {
        let mut options = start_defaults();
        options["log"] = log;
        ImportProtection::native(dir.path(), Some(&options)).is_some()
    };
    assert!(native("once".into()));
    assert!(native(Value::Null));
    assert!(!native("sometimes".into()));
}

#[test]
fn importers_and_files_outside_the_rules_pass() {
    let app = app(&[]);
    // An importer outside `srcDirectory` is not checked.
    assert_eq!(
        app.ip
            .before_resolve(Side::Client, &app.path("scripts/a.ts"), "../src/server/x"),
        Before::Pass
    );
    assert_eq!(
        app.ip.before_resolve(
            Side::Client,
            &app.path("node_modules/pkg/index.js"),
            "./x.server.js"
        ),
        Before::Pass
    );
    // A dependency's `.server.` file is excluded by default; `**/server/**`
    // replaced Start's `**/*.server.*` for the client.
    app.import(
        Side::Client,
        "src/a.ts",
        "pkg",
        "node_modules/pkg/dist/server/index.js",
    )
    .unwrap();
    app.import(Side::Client, "src/a.ts", "./b.server", "src/b.server.ts")
        .unwrap();
    // The server's default rule denies client files.
    assert!(app
        .import(Side::Server, "src/a.ts", "./b.client", "src/b.client.ts")
        .is_err());
    app.import(Side::Client, "src/a.ts", "./b.client", "src/b.client.ts")
        .unwrap();
}

#[test]
fn a_denied_file_an_unchecked_importer_reaches_is_mocked() {
    let app = app(&[]);
    let code = "export const a = 1;\nexport function b() {}\nexport { c as \"d-e\", f as default };\nexport type T = string;\nexport default 1;\n";
    let mock = app
        .ip
        .self_denial(Side::Client, &app.path("src/server/x.ts"), code)
        .expect("a mock");
    let (import, exports) = mock.split_once('\n').unwrap();
    assert!(
        import.starts_with("import mock from \"tanstack-start-import-protection:mock-runtime:"),
        "{mock}"
    );
    assert_eq!(
        exports,
        "export const a = mock.a;\nexport const b = mock.b;\nconst __tss_str_2 = mock[\"d-e\"];\nexport { __tss_str_2 as \"d-e\" };\nexport default mock;\n"
    );
    // The mock's runtime resolves and loads, and reports each access.
    let id = import
        .trim_start_matches("import mock from \"")
        .trim_end_matches("\";");
    let resolved = resolve_virtual(id).expect("resolves");
    let runtime = load_virtual(&resolved).expect("loads");
    assert!(
        runtime.contains("\"specifier\":\"src/server/x.ts\""),
        "{runtime}"
    );
    assert!(runtime.contains("function __createMock(name)"), "{runtime}");
    // The server gets the silent mock; a file no rule denies gets none.
    assert!(app
        .ip
        .self_denial(Side::Server, &app.path("src/x.client.ts"), "")
        .is_some_and(
            |m| m.starts_with("import mock from \"tanstack-start-import-protection:mock\";")
        ));
    assert!(app
        .ip
        .self_denial(Side::Client, &app.path("src/x.ts"), code)
        .is_none());
}

#[test]
fn only_what_rust_reads_as_start_does_runs_natively() {
    let dir = tempfile::tempdir().unwrap();
    let native = |edit: &dyn Fn(&mut Value)| {
        let mut options = lovable_options();
        edit(&mut options);
        ImportProtection::native(dir.path(), Some(&options)).is_some()
    };
    assert!(native(&|_| {}));
    assert!(ImportProtection::native(dir.path(), None).is_none());
    // A plugin core this was not checked against.
    assert!(!native(&|o| o["version"] = "1.169.6".into()));
    assert!(!native(&|o| o["version"] = "1.171.33".into()));
    assert!(native(&|o| o["version"] = "1.171.34".into()));
    assert!(!native(&|o| o["version"] = "1.173.0".into()));
    assert!(!native(&|o| o["version"] = Value::Null));
    assert!(native(&|o| o["version"] = "1.172.0".into()));
    assert!(native(&|o| o["devBehavior"] = "mock".into()));
    assert!(!native(&|o| o["devBehavior"] = "warn".into()));
    assert!(!native(&|o| o["onViolation"] = true.into()));
    assert!(!native(&|o| o["enabled"] = false.into()));
    // An extglob, which globset has no spelling for.
    assert!(!native(
        &|o| o["client"]["files"] = serde_json::json!([{ "text": "**/!(a).ts" }])
    ));
    assert!(!native(
        &|o| o["exclude"] = serde_json::json!([{ "other": true }])
    ));
    // A regular expression Rust reads the same way.
    assert!(native(
        &|o| o["client"]["files"] = serde_json::json!([{ "source": "\\.secret\\.", "flags": "" }])
    ));
    // A lookahead, which it cannot.
    assert!(!native(
        &|o| o["client"]["files"] = serde_json::json!([{ "source": "a(?=b)", "flags": "" }])
    ));
}

#[test]
fn a_trace_still_reaches_the_entry_after_the_importer_is_edited() {
    let app = app(&[
        ("src/router.tsx", ROUTER),
        ("src/routeTree.gen.ts", ROUTE_TREE),
        (
            "src/routes/index.tsx",
            "import { secret } from \"../server/secret\";\nsecret();\n",
        ),
        ("src/server/secret.ts", "export const secret = () => 1;\n"),
    ]);
    app.import(
        Side::Client,
        "src/router.tsx",
        "./routeTree.gen",
        "src/routeTree.gen.ts",
    )
    .unwrap();
    app.import(
        Side::Client,
        "src/routeTree.gen.ts",
        "./routes/index",
        "src/routes/index.tsx",
    )
    .unwrap();
    app.ip
        .changed(Side::Client, &app.path("src/routes/index.tsx"));
    let message = app
        .import(
            Side::Client,
            "src/routes/index.tsx",
            "../server/secret",
            "src/server/secret.ts",
        )
        .unwrap_err();
    assert!(message.contains("1. src/router.tsx"), "{message}");
}

#[test]
fn a_glob_picomatch_reads_another_way_stays_with_starts_plugin() {
    for glob in [
        "./src/generated/**",
        "src/routes/(auth)/**",
        "src/routes/{-$locale}/**",
        "src/legacy[old/*",
    ] {
        assert!(Pattern::from_text(glob).is_none(), "{glob}");
    }
    assert!(Pattern::from_text("**/*.{server,client}.*").is_some());
}

#[test]
fn a_trace_starts_at_the_router_a_route_imports_back() {
    let app = app(&[
        ("src/router.tsx", ROUTER),
        ("src/routeTree.gen.ts", ROUTE_TREE),
        (
            "src/routes/index.tsx",
            "import { getRouter } from \"../router\";\nimport { secret } from \"../server/secret\";\nsecret(getRouter);\n",
        ),
        ("src/server/secret.ts", "export const secret = () => 1;\n"),
    ]);
    for (from, source, to) in [
        ("src/router.tsx", "./routeTree.gen", "src/routeTree.gen.ts"),
        (
            "src/routeTree.gen.ts",
            "./routes/index",
            "src/routes/index.tsx",
        ),
        ("src/routes/index.tsx", "../router", "src/router.tsx"),
    ] {
        app.import(Side::Client, from, source, to).unwrap();
    }
    let message = app
        .import(
            Side::Client,
            "src/routes/index.tsx",
            "../server/secret",
            "src/server/secret.ts",
        )
        .unwrap_err();
    assert!(message.contains("1. src/router.tsx"), "{message}");
    assert!(message.contains("3. src/routes/index.tsx"), "{message}");
}

#[test]
fn a_pattern_ending_in_a_globstar_matches_its_prefix_as_picomatch_does() {
    let pattern = Pattern::from_text("drizzle-orm/**").unwrap();
    assert!(pattern.is_match("drizzle-orm"));
    assert!(pattern.is_match("drizzle-orm/pg-core"));
    assert!(!pattern.is_match("drizzle-orm-extra"));
}

/// Start's own defaults: `"mock"` in dev, `**/*.server.*` and
/// `@tanstack/react-start/server` denied to the client.
fn start_defaults() -> Value {
    let mut options = lovable_options();
    options["devBehavior"] = "mock".into();
    options["client"]["specifiers"] = Value::Null;
    options["client"]["files"] = Value::Null;
    options
}

fn mock_app(files: &[(&str, &str)]) -> App {
    app_with(&start_defaults(), files)
}

/// The exports and runtime id a mock-edge module id carries.
fn edge_payload(id: &str) -> Value {
    use base64::Engine;
    let encoded = id
        .trim_start_matches('\0')
        .strip_prefix("tanstack-start-import-protection:mock-edge:")
        .unwrap_or_else(|| panic!("not a mock edge: {id}"));
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn under_mock_a_denied_specifier_is_a_mock_edge_warned_about_once() {
    let app = mock_app(&[
        ("src/router.tsx", ROUTER),
        ("src/routeTree.gen.ts", ROUTE_TREE),
        (
            "src/routes/index.tsx",
            "import { getRequestHeaders } from \"@tanstack/react-start/server\";\nimport * as server from \"@tanstack/react-start/server\";\n\nexport function Index() {\n  return <p>{typeof getRequestHeaders} {typeof server.getRequestHeader} {server[\"get-cookie\"]}</p>;\n}\n",
        ),
    ]);
    let client = Side::Client;
    app.import(
        client,
        "src/router.tsx",
        "./routeTree.gen",
        "src/routeTree.gen.ts",
    )
    .unwrap();
    app.import(
        client,
        "src/routeTree.gen.ts",
        "./routes/index",
        "src/routes/index.tsx",
    )
    .unwrap();
    let index = app.path("src/routes/index.tsx");
    let spec = "@tanstack/react-start/server";
    // The warning names what the specifier resolves to: the check waits.
    assert_eq!(app.ip.before_resolve(client, &index, spec), Before::Check);
    let resolved = app.path("node_modules/@tanstack/react-start/dist/esm/server.js");
    let After::Mocked(mocked) = app
        .ip
        .after_resolve(client, &index, spec, Some(&resolved))
        .unwrap()
    else {
        panic!("not mocked");
    };
    let id = mocked.id.expect("a mock edge");
    let payload = edge_payload(&id);
    assert_eq!(
        payload["exports"],
        serde_json::json!(["get-cookie", "getRequestHeader", "getRequestHeaders"])
    );
    let runtime = payload["runtimeId"].as_str().unwrap().to_string();
    assert!(
        runtime.starts_with("tanstack-start-import-protection:mock-runtime:"),
        "{runtime}"
    );
    assert_eq!(mocked.warnings.len(), 1, "{:?}", mocked.warnings);
    let warning = &mocked.warnings[0];
    assert!(
        warning.starts_with("\n[import-protection] Import denied in client environment\n\n  Denied by specifier pattern: @tanstack/react-start/server\n  Importer: src/routes/index.tsx:"),
        "{warning}"
    );
    assert!(
        warning.contains("\n  Import: \"@tanstack/react-start/server\"\n  Resolved: node_modules/@tanstack/react-start/dist/esm/server.js\n\n  Trace:\n    1. src/router.tsx:3:28 (entry) (import \"./routeTree.gen\")\n"),
        "{warning}"
    );
    // The edge loads as the mock with the importer's names, from the
    // runtime that reports each use of this import.
    let code = load_virtual(&resolve_virtual(&id).unwrap()).unwrap();
    assert_eq!(
        code,
        format!(
            "import mock from {};\nconst __tss_str_0 = mock[\"get-cookie\"];\nexport const getRequestHeader = mock.getRequestHeader;\nexport const getRequestHeaders = mock.getRequestHeaders;\nexport {{ __tss_str_0 as \"get-cookie\" }};\nexport default mock;\n",
            Value::String(runtime.clone())
        )
    );
    let runtime_code = load_virtual(&resolve_virtual(&runtime).unwrap()).unwrap();
    assert!(
        runtime_code.contains(&format!("\"importer\":{}", Value::String(index.clone()))),
        "{runtime_code}"
    );
    assert!(runtime_code.contains("\"specifier\":\"@tanstack/react-start/server\""));
    // Reported once.
    let After::Mocked(again) = app
        .ip
        .after_resolve(client, &index, spec, Some(&resolved))
        .unwrap()
    else {
        panic!("not mocked");
    };
    assert_eq!(again.id, Some(id));
    assert!(again.warnings.is_empty(), "{:?}", again.warnings);
    // With nothing resolving the specifier, mocked all the same.
    let After::Mocked(unresolved) = app.ip.after_resolve(client, &index, spec, None).unwrap()
    else {
        panic!("not mocked");
    };
    assert!(unresolved.id.is_some());
    assert_eq!(unresolved.warnings.len(), 1);
    assert!(!unresolved.warnings[0].contains("  Resolved:"));
    // The server imports it as it may.
    assert_eq!(
        app.ip.before_resolve(Side::Server, &index, spec),
        Before::Check
    );
    assert_eq!(
        app.ip
            .after_resolve(Side::Server, &index, spec, Some(&resolved))
            .unwrap(),
        After::Keep
    );
}

#[test]
fn under_mock_a_denied_file_is_a_mock_edge_of_the_importers_names_off_the_files_runtime() {
    // The barrel exports `token` through `export *` alone: a name its own
    // text does not show. Start rewrites the importer to read each name off
    // the default export of the file's self-denial module, so the importer
    // links whatever the file exports; the edge carries the same names,
    // from the same runtime.
    let app = mock_app(&[
        (
            "src/routes/index.tsx",
            "import { token } from \"../secret.server\";\n\nexport const Index = () => <p>{token}</p>;\n",
        ),
        ("src/secret.server.ts", "export * from \"./secret-impl\";\n"),
        ("src/secret-impl.ts", "export const token = \"s3cret\";\n"),
        (
            "src/routes/later.tsx",
            "export const Later = async () => (await import(\"../secret.server\")).token;\n",
        ),
    ]);
    let client = Side::Client;
    let index = app.path("src/routes/index.tsx");
    let later = app.path("src/routes/later.tsx");
    let secret = app.path("src/secret.server.ts");
    // A dynamic `import()` is no import statement: Start's rewrite leaves it
    // as written, the resolution stands, and the file's own transform is the
    // mock (the self-denial module below).
    let After::Mocked(dynamic) = app
        .ip
        .after_resolve(client, &later, "../secret.server", Some(&secret))
        .unwrap()
    else {
        panic!("not mocked");
    };
    assert_eq!(dynamic.id, None);
    assert_eq!(dynamic.warnings.len(), 1);
    assert_eq!(
        app.ip.before_resolve(client, &index, "../secret.server"),
        Before::Check
    );
    let After::Mocked(mocked) = app
        .ip
        .after_resolve(client, &index, "../secret.server", Some(&secret))
        .unwrap()
    else {
        panic!("not mocked");
    };
    let payload = edge_payload(mocked.id.as_deref().unwrap());
    assert_eq!(payload["exports"], serde_json::json!(["token"]));
    let runtime = payload["runtimeId"].as_str().unwrap();
    let runtime_code = load_virtual(&resolve_virtual(runtime).unwrap()).unwrap();
    assert!(
        runtime_code.contains(&format!("\"importer\":{}", Value::String(secret.clone()))),
        "{runtime_code}"
    );
    assert!(
        runtime_code.contains("\"specifier\":\"src/secret.server.ts\""),
        "{runtime_code}"
    );
    // The file's own self-denial module, for an importer outside import
    // protection's scope, takes the same runtime.
    let own = app
        .ip
        .self_denial(client, &secret, "export * from \"./secret-impl\";\n")
        .unwrap();
    assert_eq!(
        own,
        format!(
            "import mock from {};\n\nexport default mock;\n",
            Value::String(runtime.to_string())
        )
    );
    assert_eq!(mocked.warnings.len(), 1);
    assert!(
        mocked.warnings[0].contains("\n  Denied by file pattern: **/*.server.*\n  Importer: src/routes/index.tsx:3:32\n  Import: \"../secret.server\"\n  Resolved: src/secret.server.ts\n"),
        "{}",
        mocked.warnings[0]
    );
    assert!(app.ip.denies(client, &secret));
    let mock = app
        .ip
        .self_denial(client, &secret, "export const token = \"s3cret\";\n")
        .unwrap();
    assert!(
        mock.contains("\nexport const token = mock.token;\n"),
        "{mock}"
    );
    assert_eq!(
        app.ip
            .after_resolve(Side::Server, &index, "../secret.server", Some(&secret))
            .unwrap(),
        After::Keep
    );
}

#[test]
fn under_mock_a_wrong_side_marker_is_its_module_and_its_importers_are_warned() {
    let app = mock_app(&[
        ("src/a.ts", "import { db } from \"./db\";\ndb();\n"),
        (
            "src/db.ts",
            "import \"@tanstack/react-start/server-only\";\nexport const db = () => 1;\n",
        ),
        (
            "src/b.ts",
            "import { db } from \"./db\";\nexport const n = db();\n",
        ),
    ]);
    let client = Side::Client;
    let marker = "@tanstack/react-start/server-only";
    let a = app.path("src/a.ts");
    let b = app.path("src/b.ts");
    let db = app.path("src/db.ts");
    // a reaches db before its marker is read: no violation yet.
    assert_eq!(
        app.ip.after_resolve(client, &a, "./db", Some(&db)).unwrap(),
        After::Keep
    );
    let Before::Mocked(mocked) = app.ip.before_resolve(client, &db, marker) else {
        panic!("not mocked");
    };
    assert_eq!(
        mocked.id.as_deref(),
        Some("\0tanstack-start-import-protection:marker:server-only")
    );
    assert_eq!(
        load_virtual(mocked.id.as_deref().unwrap()).as_deref(),
        Some("export {}")
    );
    // The marked file's own import, then (Start's retro-marker pass) the
    // importer that reached it already, with the file as it resolved it.
    assert_eq!(mocked.warnings.len(), 2, "{:?}", mocked.warnings);
    assert!(
        mocked.warnings[0].contains("\n  Denied by marker: module is restricted to the opposite environment\n  Importer: src/db.ts:1:9\n  Import: \"@tanstack/react-start/server-only\"\n"),
        "{}",
        mocked.warnings[0]
    );
    assert!(
        mocked.warnings[1].contains("\n  Denied by marker: module is restricted to the opposite environment\n  Importer: src/a.ts:2:1\n  Import: \"./db\"\n  Resolved: src/db.ts\n"),
        "{}",
        mocked.warnings[1]
    );
    // An importer checked after the marker is read gets the mock edge.
    let After::Mocked(edge) = app.ip.after_resolve(client, &b, "./db", Some(&db)).unwrap() else {
        panic!("not mocked");
    };
    assert_eq!(
        edge_payload(edge.id.as_deref().unwrap())["exports"],
        serde_json::json!(["db"])
    );
    assert_eq!(edge.warnings.len(), 1);
    // Both markers are still refused; the server reads its own with no
    // violation.
    assert!(matches!(
        app.ip
            .before_resolve(client, &db, "@tanstack/react-start/client-only"),
        Before::Denied(_)
    ));
    assert!(matches!(
        app.ip.before_resolve(Side::Server, &db, marker),
        Before::Virtual(_)
    ));
}

#[test]
fn a_mock_edge_exports_the_names_the_importer_takes_from_the_source() {
    let code = "import def, { a, type T, b as c } from \"./s\";\nimport * as ns from \"./s\";\nimport type { U } from \"./s\";\nimport { other } from \"./other\";\nexport { d, type V } from \"./s\";\nexport type { W } from \"./s\";\nconst x = def.e + ns.f + ns[\"g-h\"] + other.i + def.default;\nns.f.j;\n";
    let path = Path::new("/app/src/x.ts");
    let names = |code: &str, source: &str| report::imported_names(code, path, source);
    assert_eq!(
        names(code, "./s").as_deref(),
        Some(
            ["a", "b", "d", "e", "f", "g-h"]
                .map(String::from)
                .as_slice()
        )
    );
    assert_eq!(
        names(code, "./other").as_deref(),
        Some(["other".to_string()].as_slice())
    );
    assert_eq!(names("import {", "./s"), None);
    // A barrel's `export *` names nothing, as it names nothing to Start's
    // analysis: the mock edge it gets has the default export alone.
    let barrel = "export * from \"./s\";\nexport { a } from \"./s\";\n";
    assert_eq!(
        names(barrel, "./s").as_deref(),
        Some(["a".to_string()].as_slice())
    );
    assert_eq!(names("export * from \"./s\";\n", "./s"), Some(Vec::new()));
    // A source loaded with `import()` alone is in no import statement:
    // Start's rewrite leaves the importer as written.
    assert_eq!(
        names("const m = await import(\"./s\");\nm.a;\n", "./s"),
        None
    );
    assert_eq!(
        names("import \"./other\";\nimport(\"./s\");\n", "./s"),
        None
    );
}

#[test]
fn a_mock_edge_through_an_alias_exports_the_names_the_importer_takes() {
    // The bundle hands import protection the aliased specifier (`@/lib/db`
    // as the absolute path); the names come from the import as written.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for (name, code) in [
        (
            "src/routes/index.tsx",
            "import { db } from \"@/lib/db\";\n\nexport const Index = () => <p>{db()}</p>;\n",
        ),
        (
            "src/lib/db.ts",
            "import \"@tanstack/react-start/server-only\";\nexport const db = () => 1;\n",
        ),
    ] {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, code).unwrap();
    }
    let src = root.join("src").to_string_lossy().into_owned();
    let mut config: oj_config::OjConfig = serde_json::from_str(&format!(
        r#"{{ "resolve": {{ "alias": {{ "@": {} }} }} }}"#,
        Value::String(src.clone())
    ))
    .unwrap();
    config.vite_start_import_protection = Some(start_defaults());
    let ip = ImportProtection::for_dev(&root, &config).expect("native import protection");
    let path = |name: &str| format!("{}/{name}", root.to_string_lossy());
    let db = path("src/lib/db.ts");
    assert!(matches!(
        ip.before_resolve(Side::Server, &db, "@tanstack/react-start/server-only"),
        Before::Virtual(_)
    ));
    let After::Mocked(mocked) = ip
        .after_resolve(
            Side::Client,
            &path("src/routes/index.tsx"),
            &format!("{src}/lib/db"),
            Some(&db),
        )
        .unwrap()
    else {
        panic!("not mocked");
    };
    assert_eq!(
        edge_payload(mocked.id.as_deref().unwrap())["exports"],
        serde_json::json!(["db"])
    );
    assert_eq!(mocked.warnings.len(), 1);
    assert!(
        mocked.warnings[0]
            .contains("  Importer: src/routes/index.tsx:3:32\n  Import: \"@/lib/db\"\n"),
        "{}",
        mocked.warnings[0]
    );
}

#[test]
fn an_aliased_import_is_found_in_the_importer_by_its_written_form() {
    // The bundle hands import protection the specifier after the aliases
    // (`@/server/secret` as the absolute path the `@` entry gives); the
    // report still finds the import, and its use, in the importer's code.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for (name, code) in [
        ("src/router.tsx", "import { createRouter } from \"@tanstack/react-router\";\n\nimport { routeTree } from \"@/routeTree.gen\";\n"),
        ("src/routeTree.gen.ts", ROUTE_TREE),
        (
            "src/routes/index.tsx",
            "import { readSecret } from \"@/server/secret\";\n\nexport function Index() {\n  return (\n    <img\n      alt={readSecret()}\n    />\n  );\n}\n",
        ),
        ("src/server/secret.ts", "export const readSecret = () => 1;\n"),
    ] {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, code).unwrap();
    }
    let src = root.join("src").to_string_lossy().into_owned();
    let mut config: oj_config::OjConfig = serde_json::from_str(&format!(
        r#"{{ "resolve": {{ "alias": {{ "@/lib/client": "/backend.ts", "@": {} }} }} }}"#,
        Value::String(src.clone())
    ))
    .unwrap();
    config.vite_start_import_protection = Some(lovable_options());
    let ip = ImportProtection::for_dev(&root, &config).expect("native import protection");
    let path = |name: &str| format!("{}/{name}", root.to_string_lossy());
    let client = Side::Client;
    // The edges as the bundle records them: the aliased ids.
    ip.after_resolve(
        client,
        &path("src/router.tsx"),
        &format!("{src}/routeTree.gen"),
        Some(&path("src/routeTree.gen.ts")),
    )
    .unwrap();
    ip.after_resolve(
        client,
        &path("src/routeTree.gen.ts"),
        "./routes/index",
        Some(&path("src/routes/index.tsx")),
    )
    .unwrap();
    let denied = ip
        .after_resolve(
            client,
            &path("src/routes/index.tsx"),
            &format!("{src}/server/secret"),
            Some(&path("src/server/secret.ts")),
        )
        .unwrap_err();
    assert!(
        denied.contains(
            "  Denied by file pattern: **/server/**\n  Importer: src/routes/index.tsx:6:12\n  Import: \"@/server/secret\"\n  Resolved: src/server/secret.ts\n\n  Trace:\n    1. src/router.tsx:3:28 (entry) (import \"@/routeTree.gen\")\n    2. src/routeTree.gen.ts:1:44 (import \"./routes/index\")\n    3. src/routes/index.tsx:6:12 (import \"@/server/secret\")\n\n  Code:\n"
        ),
        "{denied}"
    );
}

#[test]
fn an_import_through_a_regexp_alias_is_found_in_the_importer_too() {
    // `resolve.alias: [{ find: /^~\//, replacement: "<src>/" }]`: the bundle
    // hands import protection the rewritten specifier, and the importer
    // wrote `~/server/secret`. The report finds the import, its location
    // and its use the way it does for a string alias, and the mock edge
    // takes the names the importer imports.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for (name, code) in [
        (
            "src/routes/index.tsx",
            "import { readSecret } from \"~/server/secret\";\n\nexport const Index = () => <p>{readSecret()}</p>;\n",
        ),
        ("src/server/secret.ts", "export const readSecret = () => 1;\n"),
    ] {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, code).unwrap();
    }
    let src = root.join("src").to_string_lossy().into_owned();
    let mut config = oj_config::OjConfig {
        resolve: Some(oj_config::ResolveConfig {
            alias: Some(oj_config::AliasList(vec![(
                oj_resolver::alias::regex_find("^~/", ""),
                format!("{src}/"),
            )])),
            ..Default::default()
        }),
        ..Default::default()
    };
    let path = |name: &str| format!("{}/{name}", root.to_string_lossy());
    let index = path("src/routes/index.tsx");
    let secret = path("src/server/secret.ts");
    let specifier = format!("{src}/server/secret");

    config.vite_start_import_protection = Some(lovable_options());
    let ip = ImportProtection::for_dev(&root, &config).expect("native import protection");
    let denied = ip
        .after_resolve(Side::Client, &index, &specifier, Some(&secret))
        .unwrap_err();
    assert!(
        denied.contains(
            "  Importer: src/routes/index.tsx:3:32\n  Import: \"~/server/secret\"\n  Resolved: src/server/secret.ts\n"
        ),
        "{denied}"
    );

    config.vite_start_import_protection = Some(start_defaults());
    let ip = ImportProtection::for_dev(&root, &config).expect("native import protection");
    assert!(matches!(
        ip.before_resolve(Side::Server, &secret, "@tanstack/react-start/server-only"),
        Before::Virtual(_)
    ));
    let After::Mocked(mocked) = ip
        .after_resolve(Side::Client, &index, &specifier, Some(&secret))
        .unwrap()
    else {
        panic!("not mocked");
    };
    assert_eq!(
        edge_payload(mocked.id.as_deref().unwrap())["exports"],
        serde_json::json!(["readSecret"])
    );
}

/// The ids a bundle and a render write are normal already and borrowed;
/// any other comes out as `normalize` writes it.
#[test]
fn an_id_is_normalized_only_where_it_needs_to_be() {
    for plain in [
        "/app/src/a.ts",
        "/app/src/a.ts?tsr-split=component",
        "a/b.ts",
        "",
        "/app/.oj/x.js",
    ] {
        let want = plain.split(['?', '#']).next().unwrap_or(plain);
        assert!(
            matches!(normalize_id(plain), Cow::Borrowed(got) if got == want),
            "{plain:?}"
        );
    }
    for (odd, want) in [
        ("/app/src/./a.ts", "/app/src/a.ts"),
        ("/app/src/../lib/a.ts#x", "/app/lib/a.ts"),
        ("/app//src/a.ts", "/app/src/a.ts"),
        ("/app/src/", "/app/src"),
        ("./a.ts", "a.ts"),
        ("../a.ts", "../a.ts"),
        ("C:\\app\\a.ts", "C:/app/a.ts"),
    ] {
        let got = normalize_id(odd);
        assert!(matches!(got, Cow::Owned(_)), "{odd:?}");
        assert_eq!(
            got,
            normalize(odd.split(['?', '#']).next().unwrap()),
            "{odd:?}"
        );
        assert_eq!(got, want, "{odd:?}");
    }
}

/// Only a file naming a marker is stamped: the rest are not hashed.
#[test]
fn only_a_file_naming_a_marker_is_stamped() {
    assert!(names_a_marker(
        "import \"@tanstack/react-start/server-only\";"
    ));
    assert!(names_a_marker(
        "export * from '@tanstack/solid-start/client-only'"
    ));
    assert!(!names_a_marker(
        "import { createServerFn } from \"@tanstack/react-start\";"
    ));
}

/// Under `"mock"`, a module whose own text imports the other side's marker
/// is its mock where the side reads it, whatever the order of the
/// resolves: an importer bound to the file ahead of its marker takes the
/// mock through the file, the file's own import and that importer are
/// warned about once (the marker import's own resolve has nothing left to
/// say), and an importer checked after gets the mock edge.
#[test]
fn a_marked_module_is_its_own_mock_where_its_text_is_read() {
    let app = mock_app(&[
        ("src/a.ts", "import { db } from \"./db\";\ndb();\n"),
        (
            "src/db.ts",
            "import \"@tanstack/react-start/server-only\";\nexport const db = () => 1;\nexport default db;\n",
        ),
        (
            "src/b.ts",
            "import { db } from \"./db\";\nexport const n = db();\n",
        ),
    ]);
    let client = Side::Client;
    let marker = "@tanstack/react-start/server-only";
    let a = app.path("src/a.ts");
    let b = app.path("src/b.ts");
    let db = app.path("src/db.ts");
    let code = std::fs::read_to_string(&db).unwrap();
    // a reaches db before its marker is read: bound to the file.
    assert_eq!(
        app.ip.after_resolve(client, &a, "./db", Some(&db)).unwrap(),
        After::Keep
    );
    app.ip.read(client, &db, &code);
    let denial = app
        .ip
        .marker_self_denial(client, &db, &code)
        .expect("the marked module is denied");
    // The mock a denied file becomes, off the file's own runtime.
    let runtime = mock::runtime_id(client, &db, app.ip.relative(&db), MockAccess::Error);
    assert_eq!(
        denial.code,
        format!(
            "import mock from {};\nexport const db = mock.db;\nexport default mock;\n",
            Value::String(runtime)
        )
    );
    // The file's own import, then (Start's retro-marker pass) the importer
    // that reached it already.
    assert_eq!(denial.warnings.len(), 2, "{:?}", denial.warnings);
    assert!(
        denial.warnings[0].contains("\n  Denied by marker: module is restricted to the opposite environment\n  Importer: src/db.ts:1:9\n  Import: \"@tanstack/react-start/server-only\"\n"),
        "{}",
        denial.warnings[0]
    );
    assert!(
        denial.warnings[1].contains("\n  Denied by marker: module is restricted to the opposite environment\n  Importer: src/a.ts:2:1\n  Import: \"./db\"\n  Resolved: src/db.ts\n"),
        "{}",
        denial.warnings[1]
    );
    // Read again (the next bundle): the same mock, nothing new to warn about;
    // nor has the marker import's own resolve, should it come.
    let again = app.ip.marker_self_denial(client, &db, &code).unwrap();
    assert_eq!(again.code, denial.code);
    assert!(again.warnings.is_empty(), "{:?}", again.warnings);
    let Before::Mocked(mocked) = app.ip.before_resolve(client, &db, marker) else {
        panic!("not mocked");
    };
    assert!(mocked.warnings.is_empty(), "{:?}", mocked.warnings);
    // An importer checked after the marker is read gets the mock edge.
    let After::Mocked(edge) = app.ip.after_resolve(client, &b, "./db", Some(&db)).unwrap() else {
        panic!("not mocked");
    };
    assert_eq!(
        edge_payload(edge.id.as_deref().unwrap())["exports"],
        serde_json::json!(["db"])
    );
    assert_eq!(edge.warnings.len(), 1);
    // The marker was stamped with the file's text: the other side's change
    // notification for the unchanged file keeps it.
    app.ip.changed(Side::Server, &db);
    assert!(matches!(
        app.ip.after_resolve(client, &a, "./db", Some(&db)).unwrap(),
        After::Mocked(_)
    ));
    // The server reads its own marker with no denial; a type-only import of
    // the marker marks nothing; a module of no marker is left alone.
    assert_eq!(app.ip.marker_self_denial(Side::Server, &db, &code), None);
    assert_eq!(
        app.ip.marker_self_denial(
            client,
            &db,
            "import type { T } from \"@tanstack/react-start/server-only\";\nexport const db = 1;\n"
        ),
        None
    );
    assert_eq!(
        app.ip
            .marker_self_denial(client, &a, "import { db } from \"./db\";\ndb();\n"),
        None
    );
    // Under `"error"` the marker import's own resolve fails the import, as
    // Start's does: the module is read as written.
    let errors = app_with(&lovable_options(), &[("src/db.ts", code.as_str())]);
    let db = errors.path("src/db.ts");
    assert_eq!(errors.ip.marker_self_denial(client, &db, &code), None);
    assert!(matches!(
        errors.ip.before_resolve(client, &db, marker),
        Before::Denied(_)
    ));
}

/// Under `"mock"`, a barrel that re-exports a denied file with `export *`
/// gets an edge carrying the file's own names (what its self-denial module
/// exports), so an importer of the barrel links on the mock's members
/// where rolldown would fail the bundle for a name nothing exports. A
/// denied specifier nothing resolves has no names to carry.
#[test]
fn under_mock_an_export_star_barrel_of_a_denied_file_carries_the_files_names() {
    let app = mock_app(&[
        (
            "src/routes/index.tsx",
            "import { db } from \"../lib/db-barrel\";\n\nexport const Index = () => <p>{db.name}</p>;\n",
        ),
        (
            "src/lib/db-barrel.ts",
            "export * from \"./db.server\";\nexport { query as q } from \"./db.server\";\n",
        ),
        (
            "src/lib/db.server.ts",
            "export const db = { name: \"db\" };\nexport function query() {\n  return 1;\n}\nexport default 1;\n",
        ),
        (
            "src/lib/spec-barrel.ts",
            "export * from \"@tanstack/react-start/server\";\n",
        ),
    ]);
    let client = Side::Client;
    let barrel = app.path("src/lib/db-barrel.ts");
    let file = app.path("src/lib/db.server.ts");
    let After::Mocked(mocked) = app
        .ip
        .after_resolve(client, &barrel, "./db.server", Some(&file))
        .unwrap()
    else {
        panic!("not mocked");
    };
    assert_eq!(
        edge_payload(mocked.id.as_deref().unwrap())["exports"],
        serde_json::json!(["db", "query"])
    );
    let spec_barrel = app.path("src/lib/spec-barrel.ts");
    let specifier = "@tanstack/react-start/server";
    assert_eq!(
        app.ip.before_resolve(client, &spec_barrel, specifier),
        Before::Check
    );
    let After::Mocked(mocked) = app
        .ip
        .after_resolve(client, &spec_barrel, specifier, None)
        .unwrap()
    else {
        panic!("not mocked");
    };
    assert_eq!(
        edge_payload(mocked.id.as_deref().unwrap())["exports"],
        serde_json::json!([])
    );
}

#[test]
fn the_marker_import_of_a_module_is_found_outside_type_only_imports() {
    use report::Markers;
    let path = Path::new("/app/src/x.ts");
    let find = |code: &str| report::marker_import(code, path);
    assert_eq!(
        find("import \"@tanstack/react-start/server-only\";\nexport const x = 1;\n"),
        Some(Markers::One(
            Side::Server,
            "@tanstack/react-start/server-only".to_string()
        ))
    );
    assert_eq!(
        find("import type { T } from \"@tanstack/solid-start/client-only\";\nexport * from \"@tanstack/solid-start/client-only\";\n"),
        Some(Markers::One(
            Side::Client,
            "@tanstack/solid-start/client-only".to_string()
        ))
    );
    assert_eq!(
        find("import type { T } from \"@tanstack/react-start/server-only\";\n"),
        None
    );
    assert_eq!(
        find("import { createServerFn } from \"@tanstack/react-start\";\n"),
        None
    );
    assert_eq!(find("import {"), None);
    // Both markers, in either order and however imported, are both; the
    // same marker twice is the one.
    assert_eq!(
        find("import \"@tanstack/react-start/server-only\";\nimport \"@tanstack/react-start/client-only\";\n"),
        Some(Markers::Both)
    );
    assert_eq!(
        find("import \"@tanstack/react-start/client-only\";\nexport * from \"@tanstack/react-start/server-only\";\n"),
        Some(Markers::Both)
    );
    assert_eq!(
        find("import \"@tanstack/react-start/server-only\";\nimport \"@tanstack/react-start/server-only\";\n"),
        Some(Markers::One(
            Side::Server,
            "@tanstack/react-start/server-only".to_string()
        ))
    );
}

/// A module importing both markers is refused on each side, whichever
/// marker is first, as Start refuses it: the second marker import's resolve
/// is the denial. Under `"mock"` the module is no self-denial of its own
/// (its mock would carry no import for that resolve to refuse), so the
/// denial reaches the side that reads the other side's marker first too.
/// Under `"error"` the other side's marker is refused as it is imported,
/// as Start's resolveId refuses it: as the file's violation when it is
/// first, as the second marker when it is second.
#[test]
fn a_module_importing_both_markers_is_refused_on_each_side_whichever_marker_is_first() {
    const SERVER: &str = "@tanstack/react-start/server-only";
    const CLIENT: &str = "@tanstack/react-start/client-only";
    let both = "[import-protection] File \"src/x.ts\" has both server-only and client-only markers. This is not allowed.";
    for mock in [true, false] {
        for side in [Side::Client, Side::Server] {
            for (first, second) in [(SERVER, CLIENT), (CLIENT, SERVER)] {
                let code =
                    format!("import \"{first}\";\nimport \"{second}\";\nexport const x = 1;\n");
                let files = [("src/x.ts", code.as_str())];
                let app = if mock { mock_app(&files) } else { app(&files) };
                let x = app.path("src/x.ts");
                let case = format!("mock {mock}, {} reads {first} first", side.name());
                app.ip.read(side, &x, &code);
                assert_eq!(app.ip.marker_self_denial(side, &x, &code), None, "{case}");
                let own_first = marker_kind(first) == Some(side);
                match app.ip.before_resolve(side, &x, first) {
                    Before::Virtual(_) => assert!(own_first, "{case}"),
                    Before::Mocked(_) => assert!(mock && !own_first, "{case}"),
                    Before::Denied(message) => {
                        assert!(!mock && !own_first, "{case}: {message}");
                        assert!(message.contains("Denied by marker"), "{case}: {message}");
                        continue;
                    }
                    other => panic!("{case}: {other:?}"),
                }
                assert_eq!(
                    app.ip.before_resolve(side, &x, second),
                    Before::Denied(both.into()),
                    "{case}"
                );
            }
        }
    }
}
