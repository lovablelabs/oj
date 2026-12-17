// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Start's compiler (`tanstack-start-core::server-fn:<env>`) for a server
//! environment the plugin host creates from the app's Vite (a worker
//! runtime's), answered over the host's `startCompile` ctx RPC
//! (plugin-host.mjs `runnerStartCompile`) in place of the package's
//! transform. The package compiles each module through Babel, resolving
//! the imports a chain roots in through the environment's
//! `transformRequest`; the passes here are oj's own, which read the app's
//! other modules from disk (`FsModules`) and parse once each: the
//! environment-only functions (`createIsomorphicFn`, `createServerOnlyFn`,
//! `createClientOnlyFn`) for the server, the server functions as the
//! compiler's ssr caller (`createSsrRpc(id)`) or, for a
//! `?tss-serverfn-split` id, its provider module, and the `<ClientOnly>`
//! pruning the server alone runs; in the compiler's order
//! (`BuiltInKindHandlerOrder`, then `handleClientOnlyJSX`). The ids are
//! Start's Vite dev ids ([`FnIds::ViteDev`]): the environment's calls go to
//! Start's own dev resolver, which decodes an id to the provider module and
//! export it names and asks its `validate-server-fn-id` module whether the
//! function exists; the host asks here first (`validate`), as the
//! compiler's registry (`serverFnsById`) only knows what its own transform
//! compiled.
//!
//! A module the passes do not read goes back to the package's handler
//! (`{ fallback: true }`): one outside the root, whose dev specifier would be
//! an `/@fs/` url. The host keeps the package's handler for a `<Hydrate>`
//! boundary (its hydrate compiler plugin works on the AST the compiler
//! holds) and for a client environment's modules, ahead of the RPC.

use std::borrow::Cow;
use std::path::Path;

use oj_compiler::server_fns::{FnIds, FsModules};
use serde_json::{json, Value};

/// The query flag of Start's provider module id.
const PROVIDER_QUERY: &str = "tss-serverfn-split";

/// `startCompile`'s operations: `["transform", id, code]` for a server
/// environment's module (`{ code }` when a pass changed it, null when none
/// did, `{ fallback: true }` for one the passes do not read, `{ error }`
/// for the compiler's own error over it), `["validate", fnId]` for a dev
/// id Start's resolver asks about (`{ ok: true }` when the function is
/// declared where the id says, null otherwise).
pub(crate) fn rpc(root: &Path, args: &[Value]) -> Result<Value, String> {
    let arg = |i: usize| args.get(i).and_then(|v| v.as_str()).unwrap_or("");
    match arg(0) {
        "transform" => transform(root, arg(1), arg(2)),
        "validate" => Ok(if validates(root, arg(1)) {
            json!({ "ok": true })
        } else {
            Value::Null
        }),
        op => Err(format!("startCompile: unknown operation {op:?}")),
    }
}

fn transform(root: &Path, id: &str, code: &str) -> Result<Value, String> {
    let (file, query) = match id.find(['?', '#']) {
        Some(at) => (&id[..at], &id[at..]),
        None => (id, ""),
    };
    if !is_script(file) {
        return Ok(Value::Null);
    }
    let Some(rel) = relative_to(root, file) else {
        return Ok(json!({ "fallback": true }));
    };
    let provider = query
        .strip_prefix('?')
        .map(|q| q.split('#').next().unwrap_or(""))
        .is_some_and(|q| q.split('&').any(|p| p == PROVIDER_QUERY));
    let mut out: Cow<str> = Cow::Borrowed(code);
    if oj_compiler::env_fns::has_factory_name(&out) {
        if let Some(next) =
            oj_compiler::env_fns::rewrite_env_fns(&out, file, oj_compiler::env_fns::Env::Server)
                .map_err(|e| format!("{rel}: {e}"))?
        {
            out = Cow::Owned(next);
        }
    }
    if oj_compiler::server_fns::may_declare(&out) {
        let modules = FsModules::new(root);
        let next = if provider {
            oj_compiler::server_fns::rewrite_server_provider_with(
                &out,
                rel,
                &modules,
                FnIds::ViteDev,
                true,
            )
        } else {
            oj_compiler::server_fns::rewrite_ssr_caller_with(&out, rel, &modules, FnIds::ViteDev)
        }
        .map_err(|e| e.0)?;
        if let Some(next) = next {
            out = Cow::Owned(next);
        }
    }
    if let Some(next) = oj_compiler::client_only_jsx::prune_client_only_jsx(&out, file) {
        out = Cow::Owned(next);
    }
    Ok(match out {
        Cow::Borrowed(_) => Value::Null,
        Cow::Owned(code) => json!({ "code": code }),
    })
}

/// Whether `fn_id`, a Start dev id (`base64url({ file, export })`), names
/// a server function the module at `file` declares: its `export` is the
/// handler sibling's name, its `file` the provider module's dev specifier
/// (root-relative, or an `/@fs/` url), as Start's
/// `decodeViteDevServerModuleSpecifier` reads it.
fn validates(root: &Path, fn_id: &str) -> bool {
    use base64::Engine as _;
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(fn_id) else {
        return false;
    };
    let Ok(decoded) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let (Some(file), Some(export)) = (
        decoded.get("file").and_then(Value::as_str),
        decoded.get("export").and_then(Value::as_str),
    ) else {
        return false;
    };
    let file = file.split('?').next().unwrap_or("");
    let path = if let Some(id) = file.strip_prefix("/@id/") {
        id.to_string()
    } else if let Some(fs) = file.strip_prefix("/@fs/") {
        format!("/{fs}")
    } else {
        file.strip_prefix('/').unwrap_or(file).to_string()
    };
    let rel = if path.starts_with('/') {
        match relative_to(root, &path) {
            Some(rel) => rel.to_string(),
            None => return false,
        }
    } else {
        path
    };
    let Ok(code) = std::fs::read_to_string(root.join(&rel)) else {
        return false;
    };
    oj_compiler::server_fns::find_server_fns_for(
        &code,
        &rel,
        &FsModules::new(root),
        oj_compiler::server_fns::Env::Server,
    )
    .iter()
    .any(|f| f.handler == export)
}

/// `file` relative to `root`, for a file under it.
fn relative_to<'a>(root: &Path, file: &'a str) -> Option<&'a str> {
    let root = root.to_str()?;
    let rest = file.strip_prefix(root)?;
    let rel = rest.strip_prefix('/')?;
    (!rel.is_empty()).then_some(rel)
}

/// A module the compiler's `TRANSFORM_ID_REGEX` names.
fn is_script(file: &str) -> bool {
    Path::new(file)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            matches!(
                e,
                "js" | "jsx" | "ts" | "tsx" | "mjs" | "mts" | "cjs" | "cts"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const COUNT: &str = "import { createServerFn } from \"@tanstack/react-start\";\nimport { stamp } from \"./stamp\";\n\nlet calls = 0;\nexport const getCount = createServerFn({ method: \"GET\" }).handler(async () => {\n  calls += 1;\n  return `count-${calls}-${stamp()}`;\n});\n";

    fn app() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("src/lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("count.functions.ts"), COUNT).unwrap();
        std::fs::write(lib.join("stamp.ts"), "export const stamp = () => \"s\";\n").unwrap();
        std::fs::write(
            lib.join("sides.ts"),
            "import { createIsomorphicFn, createServerOnlyFn } from \"@tanstack/react-start\";\nexport const whichSide = createIsomorphicFn().server(() => \"side-server\").client(() => \"side-client\");\nexport const secret = createServerOnlyFn(() => \"secret-from-server\");\n",
        )
        .unwrap();
        std::fs::write(
            lib.join("home.tsx"),
            "import { ClientOnly } from \"@tanstack/react-router\";\nimport { Heavy } from \"./heavy\";\nexport const Home = () => <ClientOnly fallback={<p>fallback-shown</p>}><Heavy /></ClientOnly>;\n",
        )
        .unwrap();
        dir
    }

    fn call(root: &Path, args: Value) -> Value {
        rpc(root, args.as_array().unwrap()).unwrap()
    }

    fn code_of(out: &Value) -> &str {
        out.get("code")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("no code: {out}"))
    }

    #[test]
    fn a_callers_handler_becomes_starts_ssr_stub_under_its_dev_id() {
        let dir = app();
        let root = dir.path();
        let id = root.join("src/lib/count.functions.ts");
        let out = call(root, json!(["transform", id.to_str().unwrap(), COUNT]));
        let code = code_of(&out);
        let dev_id = oj_compiler::server_fns::vite_dev_server_fn_id(
            "src/lib/count.functions.ts",
            "getCount",
        );
        assert!(
            code.contains(&format!("createSsrRpc({dev_id:?})")),
            "{code}"
        );
        assert!(code.contains("@tanstack/react-start/ssr-rpc"), "{code}");
        // The handler body, and the import only it used, are gone.
        assert!(
            !code.contains("calls += 1") && !code.contains("./stamp"),
            "{code}"
        );
        assert_eq!(code.lines().count(), COUNT.lines().count(), "{code}");
    }

    #[test]
    fn a_provider_module_keeps_its_handlers_under_the_dev_id_and_accepts_its_update() {
        let dir = app();
        let root = dir.path();
        let id = format!(
            "{}?tss-serverfn-split",
            root.join("src/lib/count.functions.ts").display()
        );
        let out = call(root, json!(["transform", id, COUNT]));
        let code = code_of(&out);
        let dev_id = oj_compiler::server_fns::vite_dev_server_fn_id(
            "src/lib/count.functions.ts",
            "getCount",
        );
        assert!(
            code.contains(&format!(
                "createServerRpc({{ id: {dev_id:?}, name: \"getCount\", filename: \"src/lib/count.functions.ts\" }}"
            )),
            "{code}"
        );
        assert!(code.contains("calls += 1"), "{code}");
        assert!(
            code.contains("export { getCount_createServerFn_handler };"),
            "{code}"
        );
        assert!(code.contains("import.meta.hot.accept(() => {});"), "{code}");
    }

    #[test]
    fn the_environment_only_functions_keep_the_servers_side() {
        let dir = app();
        let root = dir.path();
        let file = root.join("src/lib/sides.ts");
        let source = std::fs::read_to_string(&file).unwrap();
        let out = call(root, json!(["transform", file.to_str().unwrap(), source]));
        let code = code_of(&out);
        assert!(
            code.contains("side-server") && !code.contains("side-client"),
            "{code}"
        );
        assert!(
            code.contains("secret-from-server") && !code.contains("createServerOnlyFn("),
            "{code}"
        );
    }

    #[test]
    fn a_client_only_elements_children_are_pruned_with_their_import() {
        let dir = app();
        let root = dir.path();
        let file = root.join("src/lib/home.tsx");
        let source = std::fs::read_to_string(&file).unwrap();
        let out = call(root, json!(["transform", file.to_str().unwrap(), source]));
        let code = code_of(&out);
        assert!(
            !code.contains("<Heavy") && !code.contains("./heavy"),
            "{code}"
        );
        assert!(code.contains("fallback-shown"), "{code}");
    }

    #[test]
    fn a_module_the_passes_leave_alone_is_null_and_one_outside_the_root_the_packages() {
        let dir = app();
        let root = dir.path();
        let plain = root.join("src/lib/stamp.ts");
        let out = call(
            root,
            json!([
                "transform",
                plain.to_str().unwrap(),
                "export const stamp = () => \"s\";\n"
            ]),
        );
        assert_eq!(out, Value::Null);
        let out = call(root, json!(["transform", "/elsewhere/src/x.ts", COUNT]));
        assert_eq!(out, json!({ "fallback": true }));
        let out = call(
            root,
            json!(["transform", root.join("src/a.css").to_str().unwrap(), COUNT]),
        );
        assert_eq!(out, Value::Null);
    }

    #[test]
    fn a_dev_id_validates_where_its_file_declares_the_function() {
        let dir = app();
        let root = dir.path();
        let known = oj_compiler::server_fns::vite_dev_server_fn_id(
            "src/lib/count.functions.ts",
            "getCount",
        );
        assert_eq!(
            call(root, json!(["validate", known])),
            json!({ "ok": true })
        );
        let unknown =
            oj_compiler::server_fns::vite_dev_server_fn_id("src/lib/count.functions.ts", "other");
        assert_eq!(call(root, json!(["validate", unknown])), Value::Null);
        let missing = oj_compiler::server_fns::vite_dev_server_fn_id("src/lib/none.ts", "getCount");
        assert_eq!(call(root, json!(["validate", missing])), Value::Null);
        assert_eq!(call(root, json!(["validate", "not-an-id"])), Value::Null);
        // The build id, which Start's resolver does not know either.
        let build = oj_compiler::server_fns::server_fn_id("src/lib/count.functions.ts", "getCount");
        assert_eq!(call(root, json!(["validate", build])), Value::Null);
    }

    #[test]
    fn an_unknown_operation_is_an_error() {
        let dir = app();
        assert!(rpc(dir.path(), &[json!("explode")]).is_err());
    }
}
