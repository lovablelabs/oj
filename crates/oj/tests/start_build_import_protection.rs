// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! `oj build` of a TanStack Start app under Start's import protection. A
//! build runs Start's plugin pair as the package ships it (oj checks the
//! imports itself in dev only: `oj_server::import_protection`), so what is
//! on trial is oj's bundler honoring the plugin: its resolve-time denials,
//! the self-denial transform of a denied file, the mock modules it loads,
//! and the `generateBundle` survival check that reports what tree-shaking
//! kept. Each case builds one app with `oj build` and with the fixture's
//! `vite build` and compares the two: the violations reported (side, rule,
//! importer with its location, import, resolution), the strings each side's
//! output carries, and the verdict under `"error"`.
//!
//! The app is the config package fixture (e2e/fixtures/start-config-package,
//! start-plugin-core 1.171.50) under a plain `tanstackStart()` config:
//! two routes importing one `*.server.*` file, a barrel that `export *`s
//! it, a `@tanstack/react-start/server` import, a module marked server-only,
//! and on the server side a `*.client.*` file and a module marked
//! client-only. Skips without the fixture's install unless
//! `OJ_REQUIRE_FIXTURES` is set.

#[allow(dead_code)]
mod start_app;

use std::path::{Path, PathBuf};
use std::process::Command;

use start_app::config_package_app;

/// The app over the fixture's sources, `tanstackStart` given `options`.
fn write_app(root: &Path, options: &str) {
    let files: &[(&str, &str)] = &[
        (
            "vite.config.ts",
            &format!(
                "import {{ tanstackStart }} from \"@tanstack/react-start/plugin/vite\";\n\
                 import react from \"@vitejs/plugin-react\";\n\
                 import {{ defineConfig }} from \"vite\";\n\n\
                 export default defineConfig({{\n  \
                 plugins: [tanstackStart({{ server: {{ entry: \"server\" }}, {options} }}), \
                 react()],\n}});\n"
            ),
        ),
        // The fixture's sheet imports Tailwind, which the config package's
        // plugin list serves and this plain config does not.
        ("src/styles.css", "main { color: rgb(1, 2, 3); }\n"),
        (
            "src/lib/db.server.ts",
            "export const db = { name: \"db-server-file\" };\n\
             export function query() {\n  return \"q\";\n}\n",
        ),
        ("src/lib/db-barrel.ts", "export * from \"./db.server\";\n"),
        (
            "src/lib/marked-server.ts",
            "import \"@tanstack/react-start/server-only\";\n\
             export const marked = \"marked-server-value\";\n",
        ),
        (
            "src/lib/widget.client.ts",
            "export const widget = \"widget-client-value\";\n",
        ),
        (
            "src/lib/gadget.ts",
            "import \"@tanstack/react-start/client-only\";\n\
             export const gadget = \"gadget-client-value\";\n",
        ),
        (
            "src/routes/index.tsx",
            "import { createFileRoute } from \"@tanstack/react-router\";\n\
             import { db } from \"../lib/db.server\";\n\
             import { query } from \"../lib/db-barrel\";\n\
             import { widget } from \"../lib/widget.client\";\n\n\
             export const Route = createFileRoute(\"/\")({\n  component: Index,\n});\n\n\
             function Index() {\n  \
             return <main id=\"fixture-home\">{db.name} {query()} {String(widget)}</main>;\n}\n",
        ),
        (
            "src/routes/other.tsx",
            "import { createFileRoute } from \"@tanstack/react-router\";\n\
             import { getRequestHeader } from \"@tanstack/react-start/server\";\n\
             import { db, query } from \"../lib/db.server\";\n\
             import { marked } from \"../lib/marked-server\";\n\
             import { gadget } from \"../lib/gadget\";\n\n\
             export const Route = createFileRoute(\"/other\")({\n  component: Other,\n});\n\n\
             function Other() {\n  \
             return <main id=\"fixture-other\">{db.name} {query()} {marked} {String(gadget)} \
             {String(getRequestHeader(\"x\"))}</main>;\n}\n",
        ),
    ];
    for (rel, body) in files {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    // The fixture's tree names its routes alone; both builds generate it.
    let _ = std::fs::remove_file(root.join("src/routeTree.gen.ts"));
}

/// The app under `options`, once per tool, or None without the fixture.
fn apps(name: &str, options: &str) -> Option<[PathBuf; 2]> {
    let oj = config_package_app(&format!("ip-build-{name}-oj"))?;
    let vite = config_package_app(&format!("ip-build-{name}-vite"))?;
    write_app(&oj, options);
    write_app(&vite, options);
    Some([oj, vite])
}

/// A build's verdict and its output, both streams together.
fn run(mut command: Command) -> (bool, String) {
    let out = command.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn oj_build(root: &Path) -> (bool, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oj"));
    command.arg("build").arg(root);
    run(command)
}

/// The fixture's own Vite, with Start's plugins as the config lists them.
fn vite_build(root: &Path) -> (bool, String) {
    let mut command = Command::new("node");
    command
        .arg(root.join("node_modules/vite/bin/vite.js"))
        .arg("build")
        .current_dir(root);
    run(command)
}

/// One violation as Start's `formatViolation` prints it, the lines a tool's
/// framing does not change: the side, the rule, the importer with its
/// location, the import as written, and the resolution (a package file by
/// its path inside `node_modules`, so the two apps' installs compare).
#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Violation {
    side: String,
    rule: String,
    importer: String,
    import: String,
    resolved: String,
}

impl Violation {
    fn new(side: &str, rule: &str, importer: &str, import: &str, resolved: &str) -> Violation {
        Violation {
            side: side.to_string(),
            rule: rule.to_string(),
            importer: importer.to_string(),
            import: import.to_string(),
            resolved: resolved.to_string(),
        }
    }
}

/// Every violation in a build's output, sorted, each once (Start reports
/// each once; a tool's error framing may print it twice).
fn violations(text: &str) -> Vec<Violation> {
    let mut out = Vec::new();
    let mut current: Option<Violation> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(side) = line.strip_prefix("[import-protection] Import denied in ") {
            out.extend(current.take());
            current = Some(Violation {
                side: side.trim_end_matches(" environment").to_string(),
                ..Violation::default()
            });
            continue;
        }
        let Some(v) = current.as_mut() else {
            continue;
        };
        if let Some(rule) = line.strip_prefix("Denied by ") {
            v.rule = rule.to_string();
        } else if let Some(importer) = line.strip_prefix("Importer: ") {
            v.importer = importer.to_string();
        } else if let Some(import) = line.strip_prefix("Import: ") {
            v.import = import.trim_matches('"').to_string();
        } else if let Some(resolved) = line.strip_prefix("Resolved: ") {
            v.resolved = resolved
                .rsplit("node_modules/")
                .next()
                .unwrap_or(resolved)
                .to_string();
        }
    }
    out.extend(current);
    out.sort();
    out.dedup();
    out
}

/// What the app's client build violates: Start's defaults deny the client
/// every `*.server.*` file (the barrel's `export *` of one included), the
/// framework's server module, and a module marked server-only.
fn client_violations() -> Vec<Violation> {
    let file = "file pattern: **/*.server.*";
    let db = "src/lib/db.server.ts";
    let mut v = vec![
        Violation::new(
            "client",
            file,
            "src/routes/index.tsx:11:35",
            "../lib/db.server",
            db,
        ),
        Violation::new(
            "client",
            file,
            "src/routes/other.tsx:12:36",
            "../lib/db.server",
            db,
        ),
        Violation::new(
            "client",
            file,
            "src/lib/db-barrel.ts:1:15",
            "./db.server",
            db,
        ),
        Violation::new(
            "client",
            "specifier pattern: @tanstack/react-start/server",
            "src/routes/other.tsx:12:89",
            "@tanstack/react-start/server",
            "@tanstack/react-start/dist/esm/server.js",
        ),
        Violation::new(
            "client",
            "marker: module is restricted to the opposite environment",
            "src/lib/marked-server.ts:1:8",
            "@tanstack/react-start/server-only",
            "",
        ),
    ];
    v.sort();
    v
}

/// And the server build: every `*.client.*` file, and a module marked
/// client-only.
fn server_violations() -> Vec<Violation> {
    let mut v = vec![
        Violation::new(
            "server",
            "file pattern: **/*.client.*",
            "src/routes/index.tsx:11:62",
            "../lib/widget.client",
            "src/lib/widget.client.ts",
        ),
        Violation::new(
            "server",
            "marker: module is restricted to the opposite environment",
            "src/lib/gadget.ts:1:8",
            "@tanstack/react-start/client-only",
            "",
        ),
    ];
    v.sort();
    v
}

/// The files under `dir`, recursively, as (path, text); a file that is not
/// text reads as empty.
fn files(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files(&path));
        } else {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            out.push((path, text));
        }
    }
    out.sort();
    out
}

/// The build's client output, and the rest of it (Vite's `dist/server`,
/// oj's server bundle and its chunks), each as one text.
fn outputs(root: &Path) -> (String, String) {
    let client_dir = root.join("dist/client");
    let (client, server): (Vec<_>, Vec<_>) = files(&root.join("dist"))
        .into_iter()
        .partition(|(path, _)| path.starts_with(&client_dir));
    let text =
        |list: Vec<(PathBuf, String)>| list.into_iter().map(|(_, text)| text).collect::<String>();
    (text(client), text(server))
}

/// The strings whose side of the output tells where a module's code went.
const SENTINELS: [&str; 5] = [
    "db-server-file",
    "marked-server-value",
    "widget-client-value",
    "gadget-client-value",
    "[import-protection mock]",
];

/// Which sentinels `text` holds.
fn holds(text: &str) -> Vec<&'static str> {
    SENTINELS
        .iter()
        .copied()
        .filter(|needle| text.contains(needle))
        .collect()
}

/// Under `"mock"` both builds pass and report the same seven violations,
/// each once, at the same source locations; the client output holds the
/// denied file's mock in place of its code (the two routes and the barrel
/// bound to one chunk of it), the server output holds the client file's
/// mock, and the two tools' outputs carry the same module strings on each
/// side. A module marked for the other side keeps its code in a build on
/// both (the plugin's build replaces the marker import alone and reports
/// the importer); what is denied by file or specifier is mocked.
#[test]
fn under_mock_the_build_warns_as_vite_build_does_and_ships_the_mocks() {
    let Some([oj, vite]) = apps("mock", "importProtection: { behavior: \"mock\" }") else {
        return;
    };
    let (ok, oj_text) = oj_build(&oj);
    assert!(ok, "oj build failed:\n{oj_text}");
    let (ok, vite_text) = vite_build(&vite);
    assert!(ok, "vite build failed:\n{vite_text}");

    let mut expected = client_violations();
    expected.extend(server_violations());
    expected.sort();
    assert_eq!(
        violations(&oj_text),
        expected,
        "oj build's violations:\n{oj_text}"
    );
    assert_eq!(
        violations(&vite_text),
        expected,
        "vite build's violations:\n{vite_text}"
    );
    // Each once in the output (`log: "once"`, the default), under Vite's
    // warning framing or oj's.
    assert_eq!(
        oj_text.matches("[import-protection] Import denied").count(),
        expected.len(),
        "{oj_text}"
    );

    let (oj_client, oj_server) = outputs(&oj);
    let (vite_client, vite_server) = outputs(&vite);
    assert!(
        !oj_client.is_empty() && !oj_server.is_empty(),
        "oj wrote no bundle"
    );
    assert_eq!(
        holds(&oj_client),
        holds(&vite_client),
        "the client outputs differ"
    );
    assert_eq!(
        holds(&oj_server),
        holds(&vite_server),
        "the server outputs differ"
    );
    assert!(
        !oj_client.contains("db-server-file"),
        "the client holds the server file"
    );
    assert!(
        oj_client.contains("[import-protection mock]"),
        "the client holds no mock"
    );
    assert!(
        !oj_server.contains("widget-client-value"),
        "the server holds the client file"
    );
    assert!(
        oj_server.contains("db-server-file"),
        "the server lost its own file"
    );
    // The denied file's self-contained mock, one chunk both routes and the
    // barrel import, named after the file as Vite names it; every chunk
    // name fits the file system.
    let client_files: Vec<String> = files(&oj.join("dist/client"))
        .into_iter()
        .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(
        client_files
            .iter()
            .any(|name| name.starts_with("db.server-") && name.ends_with(".js")),
        "no chunk of the denied file's mock among {client_files:?}"
    );
    assert!(
        client_files.iter().all(|name| name.len() < 255),
        "a chunk name past the file system's limit: {client_files:?}"
    );
    for root in [oj, vite] {
        let _ = std::fs::remove_dir_all(root);
    }
}

/// Under `"error"` both builds fail in the client build on the first
/// violation tree-shaking kept, one of the client's, named by the plugin
/// with its importer's location, its import and its resolution; nothing
/// is written past the client's assets (the server build never runs).
#[test]
fn under_error_the_build_fails_on_a_surviving_violation_as_vite_build_does() {
    let Some([oj, vite]) = apps("error", "importProtection: { behavior: \"error\" }") else {
        return;
    };
    let (ok, oj_text) = oj_build(&oj);
    assert!(!ok, "oj build succeeded:\n{oj_text}");
    let (ok, vite_text) = vite_build(&vite);
    assert!(!ok, "vite build succeeded:\n{vite_text}");
    for (tool, text, root) in [("oj", &oj_text, &oj), ("vite", &vite_text, &vite)] {
        let found = violations(text);
        assert_eq!(found.len(), 1, "{tool} build reported {found:#?}:\n{text}");
        assert!(
            client_violations().contains(&found[0]),
            "{tool} build failed on {:#?}:\n{text}",
            found[0]
        );
        assert!(
            text.contains("tanstack-start-core:import-protection"),
            "{tool} build's error names no plugin:\n{text}"
        );
        let scripts: Vec<PathBuf> = files(&root.join("dist"))
            .into_iter()
            .map(|(path, _)| path)
            .filter(|path| {
                matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("js" | "mjs" | "cjs")
                )
            })
            .collect();
        assert!(scripts.is_empty(), "{tool} build wrote {scripts:?}");
    }
    for root in [oj, vite] {
        let _ = std::fs::remove_dir_all(root);
    }
}

/// `behavior` as an object: a build reads its `build` entry (Start's
/// `configResolved` picks by the command the host reports), so an app that
/// errors in dev and mocks in its build builds, with the warnings.
#[test]
fn the_object_forms_build_behavior_decides_the_build() {
    let options = "importProtection: { behavior: { dev: \"error\", build: \"mock\" } }";
    let Some(root) = config_package_app("ip-build-object-form") else {
        return;
    };
    write_app(&root, options);
    let (ok, text) = oj_build(&root);
    assert!(ok, "oj build failed:\n{text}");
    let mut expected = client_violations();
    expected.extend(server_violations());
    expected.sort();
    assert_eq!(violations(&text), expected, "{text}");
    let _ = std::fs::remove_dir_all(root);
}
