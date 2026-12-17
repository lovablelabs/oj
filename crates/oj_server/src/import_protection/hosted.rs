// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Import protection for the environments the plugin host creates from the
//! app's Vite (a worker runtime's `ssr`), whose plugin chains Vite runs in
//! the host. plugin-host.mjs `runnerImportProtection` stands in for Start's
//! two plugins there with hooks that ask this module over the
//! `importProtection` ctx RPC: the check of [`ImportProtection`], one call
//! per import, where Start's transform-cache plugin resolved every import
//! of a module a second time for the graph its deferred violations walk.
//!
//! The dev server's answer for an import Vite resolves ahead of the Start
//! compiler (its dependency scan, a server-function lookup) is what the
//! server render's is (start_host.rs `verdict`): the import resolves as
//! usual, a mock withdrawn, since the compiler may strip the import the
//! violation is about.

use serde_json::{json, Value};

use super::{mock, names_a_marker, After, Before, ImportProtection, Mocked, Side};

/// Answers one `importProtection` RPC; `args[0]` names the operation.
pub(crate) fn rpc(ip: &ImportProtection, args: &[Value]) -> Result<Value, String> {
    let arg = |i: usize| args.get(i).and_then(Value::as_str).unwrap_or("");
    let side = || {
        if arg(1) == "client" {
            Side::Client
        } else {
            Side::Server
        }
    };
    match arg(0) {
        // What the host asks up front: the directory import protection
        // covers when that is the whole of its scope (the host then skips
        // the RPC for an importer outside it), null when `include`,
        // `exclude` or `ignoreImporters` say more.
        "status" => Ok(json!({ "scopeDir": ip.scope_dir() })),
        // Start's resolveId up to its own `this.resolve`: side, importer
        // (empty for an entry), source, and "1" for a resolve ahead of the
        // compiler. `{ pass }`, `{ check }` (resolve, then ask `after`),
        // `{ id }` (a module of import protection's own), `{ error }`.
        "resolve" => Ok(resolve(ip, side(), arg(2), arg(3), arg(4) == "1")),
        // The resolution of a `check`: side, importer, source, the file it
        // resolved to (empty for none or an external), the "1". `{ keep }`,
        // `{ id }` (the mock), `{ error }`.
        "after" => Ok(after(ip, side(), arg(2), arg(3), arg(4), arg(5) == "1")),
        // The code of one of import protection's own modules.
        "load" => {
            Ok(mock::load_virtual(arg(1)).map_or(Value::Null, |code| json!({ "code": code })))
        }
        // Start's self-denial transform: side, id, the module's code or
        // empty. `{ code }` for a module replaced by its mock, `{ needCode }`
        // when the empty code's module is one the rules deny, null otherwise.
        "transform" => Ok(transform(ip, side(), arg(2), arg(3))),
        // A changed file, forgotten on both sides.
        "changed" => {
            ip.changed(Side::Client, arg(1));
            ip.changed(Side::Server, arg(1));
            Ok(Value::Null)
        }
        op => Err(format!("unknown importProtection operation {op:?}")),
    }
}

fn pass() -> Value {
    json!({ "pass": true })
}

fn keep() -> Value {
    json!({ "keep": true })
}

fn warn(warnings: &[String]) {
    for warning in warnings {
        super::print_warning(warning);
    }
}

/// A `"mock"` answer: the mock's id after its warnings are printed, or
/// `plain` (the import as resolved) for a resolve ahead of the compiler,
/// the mock withdrawn so its warnings come when the import is confirmed.
fn mocked(ip: &ImportProtection, mocked: Mocked, pre_transform: bool, plain: Value) -> Value {
    if pre_transform {
        ip.withdraw(mocked);
        return plain;
    }
    warn(&mocked.warnings);
    match mocked.id {
        Some(id) => json!({ "id": id }),
        None => plain,
    }
}

fn resolve(
    ip: &ImportProtection,
    side: Side,
    importer: &str,
    source: &str,
    pre_transform: bool,
) -> Value {
    if let Some(id) = mock::resolve_virtual(source) {
        return json!({ "id": id });
    }
    if importer.is_empty() {
        ip.add_entry(side, source);
        return pass();
    }
    match ip.before_resolve(side, importer, source) {
        Before::Pass => pass(),
        Before::Check => json!({ "check": true }),
        Before::Virtual(id) => json!({ "id": id }),
        Before::Denied(message) => {
            if pre_transform {
                pass()
            } else {
                json!({ "error": message })
            }
        }
        Before::Mocked(m) => mocked(ip, m, pre_transform, pass()),
    }
}

fn after(
    ip: &ImportProtection,
    side: Side,
    importer: &str,
    source: &str,
    file: &str,
    pre_transform: bool,
) -> Value {
    let file = (!file.is_empty()).then_some(file);
    match ip.after_resolve(side, importer, source, file) {
        Ok(After::Keep) => keep(),
        Ok(After::Mocked(m)) => mocked(ip, m, pre_transform, keep()),
        Err(message) => {
            if pre_transform {
                keep()
            } else {
                json!({ "error": message })
            }
        }
    }
}

/// Whether `id` is a file of the app's own: what is read for its marker
/// and mocked by one (a package's file is neither).
fn app_file(id: &str) -> Option<&str> {
    if id.starts_with('\0') || id.starts_with("virtual:") || id.contains("/node_modules/") {
        return None;
    }
    let file = id.split(['?', '#']).next().unwrap_or(id);
    super::is_script(file).then_some(file)
}

fn transform(ip: &ImportProtection, side: Side, id: &str, code: &str) -> Value {
    // The host sends a module's code only when it names a marker or this
    // side asks for it: a module the rules deny, whose transform is its mock.
    if code.is_empty() {
        return if ip.denies(side, id) {
            json!({ "needCode": true })
        } else {
            Value::Null
        };
    }
    let app = app_file(id);
    // The file's text on disk, ahead of the pipeline's transforms: what a
    // marker import of it is stamped with, and what a change notification
    // compares the file against.
    if let Some(file) = app.filter(|_| names_a_marker(code)) {
        if let Ok(text) = std::fs::read_to_string(file) {
            ip.read(side, file, &text);
        }
    }
    if let Some(mock) = ip.self_denial(side, id, code) {
        return json!({ "code": mock });
    }
    if app.is_some() {
        if let Some(denial) = ip.marker_self_denial(side, id, code) {
            warn(&denial.warnings);
            return json!({ "code": denial.code });
        }
    }
    Value::Null
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Value {
        json!({
            "version": "1.171.49",
            "srcDirectory": "src",
            "enabled": true,
            "devBehavior": "mock",
            "mockAccess": "error",
            "onViolation": false,
            "include": [],
            "exclude": [],
            "ignoreImporters": [],
            "client": { "specifiers": null, "files": null, "excludeFiles": null },
            "server": { "specifiers": null, "files": null, "excludeFiles": null },
            "maxTraceDepth": null,
        })
    }

    fn app() -> (tempfile::TempDir, std::sync::Arc<ImportProtection>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/lib")).unwrap();
        std::fs::create_dir_all(root.join("src/routes")).unwrap();
        std::fs::write(
            root.join("src/routes/index.tsx"),
            "import { secret } from \"../lib/secret.client\";\nexport const Route = secret;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/lib/secret.client.ts"),
            "export const secret = \"browser\";\nexport function other() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/lib/browser.ts"),
            "import \"@tanstack/react-start/client-only\";\nexport const label = \"dom\";\n",
        )
        .unwrap();
        let ip = ImportProtection::native(root, Some(&options())).expect("native");
        (dir, ip)
    }

    fn args(list: &[&str]) -> Vec<Value> {
        list.iter()
            .map(|s| Value::String((*s).to_string()))
            .collect()
    }

    fn call(ip: &ImportProtection, list: &[&str]) -> Value {
        rpc(ip, &args(list)).unwrap()
    }

    #[test]
    fn the_status_names_the_directory_the_default_scope_is() {
        let (dir, ip) = app();
        let root = dir.path().to_string_lossy().replace('\\', "/");
        assert_eq!(
            call(&ip, &["status"]),
            json!({ "scopeDir": format!("{root}/src") })
        );
        // A scope the options narrow has the host ask for every importer.
        let mut narrowed = options();
        narrowed["exclude"] = json!([{ "text": "src/vendor/**" }]);
        let ip = ImportProtection::native(dir.path(), Some(&narrowed)).expect("native");
        assert_eq!(call(&ip, &["status"]), json!({ "scopeDir": null }));
    }

    #[test]
    fn a_denied_file_resolves_to_its_mock_edge_after_the_check() {
        let (dir, ip) = app();
        let root = dir.path().to_string_lossy().into_owned();
        let importer = format!("{root}/src/routes/index.tsx");
        let file = format!("{root}/src/lib/secret.client.ts");
        // An entry: recorded, resolved as usual.
        assert_eq!(call(&ip, &["resolve", "server", "", &importer]), pass());
        // Start's own check: the plugin resolves the import itself, then asks.
        assert_eq!(
            call(
                &ip,
                &["resolve", "server", &importer, "../lib/secret.client"]
            ),
            json!({ "check": true })
        );
        let answer = call(
            &ip,
            &["after", "server", &importer, "../lib/secret.client", &file],
        );
        let id = answer["id"].as_str().expect("the mock edge");
        assert!(
            id.starts_with("\0tanstack-start-import-protection:mock-edge:"),
            "{id}"
        );
        // The mock edge loads as a module exporting what the importer takes.
        let loaded = call(&ip, &["load", id]);
        let code = loaded["code"].as_str().expect("the mock's code");
        assert!(code.contains("secret"), "{code}");
        // A resolution of no file, and the client side of the same import,
        // keep their resolution.
        assert_eq!(
            call(
                &ip,
                &["after", "server", &importer, "../lib/secret.client", ""]
            ),
            keep()
        );
        assert_eq!(
            call(
                &ip,
                &["after", "client", &importer, "../lib/secret.client", &file]
            ),
            keep()
        );
    }

    #[test]
    fn a_resolve_ahead_of_the_compiler_keeps_its_resolution() {
        let (dir, ip) = app();
        let root = dir.path().to_string_lossy().into_owned();
        let importer = format!("{root}/src/routes/index.tsx");
        let file = format!("{root}/src/lib/secret.client.ts");
        assert_eq!(
            call(
                &ip,
                &["resolve", "server", &importer, "../lib/secret.client", "1"]
            ),
            json!({ "check": true })
        );
        assert_eq!(
            call(
                &ip,
                &[
                    "after",
                    "server",
                    &importer,
                    "../lib/secret.client",
                    &file,
                    "1"
                ]
            ),
            keep()
        );
        // The violation was withdrawn: the import analysis's own resolve of
        // it, after the compile, is the one that mocks.
        let answer = call(
            &ip,
            &[
                "after",
                "server",
                &importer,
                "../lib/secret.client",
                &file,
                "",
            ],
        );
        assert!(answer["id"].is_string(), "{answer}");
    }

    #[test]
    fn a_denied_files_own_transform_is_its_mock() {
        let (dir, ip) = app();
        let root = dir.path().to_string_lossy().into_owned();
        let file = format!("{root}/src/lib/secret.client.ts");
        let code = std::fs::read_to_string(&file).unwrap();
        // Without the code, the answer says whether the code is wanted.
        assert_eq!(
            call(&ip, &["transform", "server", &file, ""]),
            json!({ "needCode": true })
        );
        assert_eq!(call(&ip, &["transform", "client", &file, ""]), Value::Null);
        let mock = call(&ip, &["transform", "server", &file, &code]);
        let mock = mock["code"].as_str().expect("the mock");
        assert!(mock.contains("secret") && mock.contains("other"), "{mock}");
        assert!(!mock.contains("\"browser\""), "{mock}");
        // A module of no rule's, with its code, is left as it is.
        let plain = format!("{root}/src/routes/index.tsx");
        let plain_code = std::fs::read_to_string(&plain).unwrap();
        assert_eq!(
            call(&ip, &["transform", "server", &plain, &plain_code]),
            Value::Null
        );
    }

    #[test]
    fn a_module_marked_for_the_other_side_is_mocked_where_it_is_read() {
        let (dir, ip) = app();
        let root = dir.path().to_string_lossy().into_owned();
        let file = format!("{root}/src/lib/browser.ts");
        let code = std::fs::read_to_string(&file).unwrap();
        let mock = call(&ip, &["transform", "server", &file, &code]);
        let mock = mock["code"].as_str().expect("the mock");
        assert!(mock.contains("label"), "{mock}");
        // The marker import itself, from the file, resolves to the marker.
        let answer = call(
            &ip,
            &[
                "resolve",
                "server",
                &file,
                "@tanstack/react-start/client-only",
            ],
        );
        let id = answer["id"].as_str().expect("the marker module");
        assert!(
            id.starts_with("\0tanstack-start-import-protection:marker:"),
            "{id}"
        );
        assert_eq!(call(&ip, &["load", id]), json!({ "code": "export {}" }));
        // The file's own side reads it as written.
        assert_eq!(
            call(&ip, &["transform", "client", &file, &code]),
            Value::Null
        );
        // A change forgets the file on both sides.
        assert_eq!(call(&ip, &["changed", &file]), Value::Null);
    }

    #[test]
    fn an_unknown_operation_is_an_error() {
        let (_dir, ip) = app();
        assert!(rpc(&ip, &args(&["frobnicate"])).is_err());
    }
}
