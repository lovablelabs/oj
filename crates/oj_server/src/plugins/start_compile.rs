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
use std::collections::HashSet;
use std::path::Path;

use oj_compiler::env_fns::ReExport;
use oj_compiler::server_fns::{FnIds, FsModules, Modules};
use serde_json::{json, Value};

/// The query flag of Start's provider module id.
const PROVIDER_QUERY: &str = "tss-serverfn-split";

/// `startCompile`'s operations: `["transform", id, code]` for a server
/// environment's module (`{ code }` when a pass changed it, null when none
/// did, `{ fallback: true }` for one the passes do not read, `{ error }`
/// for the compiler's own error over it), `["validate", fnId]` for a dev
/// id Start's resolver asks about (`{ ok: true }` when the function is
/// declared where the id says, null otherwise), `["status"]` for whether
/// the compile is set at all (`{ ok: true }`; the host's RPC answers
/// `{ unavailable: true }` in its place when it is not).
pub(crate) fn rpc(root: &Path, args: &[Value]) -> Result<Value, String> {
    let arg = |i: usize| args.get(i).and_then(|v| v.as_str()).unwrap_or("");
    match arg(0) {
        "status" => Ok(json!({ "ok": true })),
        "transform" => transform(root, arg(1), arg(2)),
        "validate" => Ok(if validates(root, arg(1)) {
            json!({ "ok": true })
        } else {
            Value::Null
        }),
        op => Err(format!("startCompile: unknown operation {op:?}")),
    }
}

pub(crate) fn transform(root: &Path, id: &str, code: &str) -> Result<Value, String> {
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
    let modules = FsModules::new(root);
    let mut out: Cow<str> = Cow::Borrowed(code);
    if oj_compiler::env_fns::has_factory_name(&out) {
        // A factory imported from a module of the app that re-exports
        // TanStack's, and `createMiddleware` on the app's Start instance,
        // count as the bundle's compile counts them (start_bundle/code.rs
        // `reexported_factories`, `start_instances`), the modules read
        // from disk as the server-function passes read them.
        let reexported = imports_declaring(
            &modules,
            oj_compiler::env_fns::foreign_factory_imports(&out, file),
            rel,
            &reexports_a_factory,
        );
        let instances = start_instances(&modules, &out, file, rel);
        if let Some(next) = oj_compiler::env_fns::rewrite_env_fns_with(
            &out,
            file,
            oj_compiler::env_fns::Env::Server,
            &reexported,
            &instances,
        )
        .map_err(|e| format!("{rel}: {e}"))?
        {
            out = Cow::Owned(next);
        }
    }
    if oj_compiler::server_fns::may_declare(&out) {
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
    // The id comes off a request's URL: a path that climbs out of the root
    // (`/../../elsewhere/fns.ts`, root-relative as Start's encoder writes
    // one under the root) names no provider module of the app.
    if rel
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return false;
    }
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

/// Whether a module declares what an import asks of it, or where it
/// re-exports it from (the bundle's `Declares`).
enum Declares {
    Yes,
    No,
    Via(ReExport),
    /// It does if one of these `(source, name)` imports of its own is
    /// TanStack's factory.
    IfFactories(Vec<(String, String)>),
}

/// Whether a module's export `name` is TanStack's factory, re-exported.
fn reexports_a_factory(text: &str, path: &str, name: &str) -> Declares {
    match oj_compiler::env_fns::reexport_of(text, path, name) {
        Some(ReExport::TanStack) => Declares::Yes,
        Some(via) => Declares::Via(via),
        None => Declares::No,
    }
}

/// The `(source, name)` imports the module calls `createMiddleware` on
/// whose module declares the app's Start instance (`createStart(..)`),
/// followed as TanStack's compiler follows the binding to `createStart`.
fn start_instances(
    modules: &FsModules,
    code: &str,
    path: &str,
    importer: &str,
) -> Vec<(String, String)> {
    use oj_compiler::env_fns::{
        declares_start_instance, foreign_factory_imports, instance_imports, reexport_of,
    };
    imports_declaring(
        modules,
        instance_imports(code, path),
        importer,
        &|text, path, export| {
            if declares_start_instance(text, path, export, &[]) {
                return Declares::Yes;
            }
            // `createStart` from a module of the app: an instance when that
            // module re-exports TanStack's.
            let mut foreign = foreign_factory_imports(text, path);
            foreign.retain(|(_, name)| name == "createStart");
            if !foreign.is_empty() && declares_start_instance(text, path, export, &foreign) {
                return Declares::IfFactories(foreign);
            }
            match reexport_of(text, path, export) {
                Some(ReExport::TanStack) | None => Declares::No,
                Some(via) => Declares::Via(via),
            }
        },
    )
}

/// The `(source, name)` imports among `imports` whose module `declares`
/// the name, directly or through the modules it re-exports it from; the
/// modules are the app's files on disk, a specifier resolved as the
/// server-function passes resolve one ([`FsModules`]: relative, a tsconfig
/// `paths` alias, a package.json `imports` entry). `importer` is
/// root-relative.
fn imports_declaring(
    modules: &FsModules,
    imports: Vec<(String, String)>,
    importer: &str,
    declares: &dyn Fn(&str, &str, &str) -> Declares,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (source, name) in imports {
        let mut queue = vec![(source.clone(), name.clone(), importer.to_string())];
        let mut seen = HashSet::new();
        while let Some((spec, export, from)) = queue.pop() {
            if seen.len() >= 32 || !seen.insert((spec.clone(), export.clone(), from.clone())) {
                continue;
            }
            let Some((path, text)) = modules.read(&from, &spec) else {
                continue;
            };
            match declares(&text, &path, &export) {
                Declares::Yes => {
                    out.push((source, name));
                    break;
                }
                Declares::IfFactories(factories) => {
                    if !imports_declaring(modules, factories, &path, &reexports_a_factory)
                        .is_empty()
                    {
                        out.push((source, name));
                        break;
                    }
                }
                Declares::Via(ReExport::From { source, name }) => queue.push((source, name, path)),
                Declares::Via(ReExport::Stars(sources)) => queue.extend(
                    sources
                        .into_iter()
                        .map(|s| (s, export.clone(), path.clone())),
                ),
                Declares::Via(ReExport::TanStack) | Declares::No => {}
            }
        }
    }
    out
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
            lib.join("start.ts"),
            "export { createIsomorphicFn, createServerOnlyFn, createStart } from \"@tanstack/react-start\";\n",
        )
        .unwrap();
        std::fs::write(
            lib.join("via-reexport.ts"),
            "import { createIsomorphicFn, createServerOnlyFn } from \"./start\";\nexport const where = createIsomorphicFn().server(() => \"re-server\").client(() => \"re-client\");\nexport const hidden = createServerOnlyFn(() => \"re-secret\");\n",
        )
        .unwrap();
        std::fs::write(
            lib.join("instance.ts"),
            "import { createStart } from \"./start\";\nexport const startInstance = createStart(() => ({}));\n",
        )
        .unwrap();
        std::fs::write(
            lib.join("middleware.ts"),
            "import { startInstance } from \"./instance\";\nexport const logged = startInstance.createMiddleware().server(({ next }) => next()).client(({ next }) => next());\n",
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
    fn a_factory_imported_through_a_module_that_reexports_tanstacks_compiles_too() {
        let dir = app();
        let root = dir.path();
        let file = root.join("src/lib/via-reexport.ts");
        let source = std::fs::read_to_string(&file).unwrap();
        let out = call(root, json!(["transform", file.to_str().unwrap(), source]));
        let code = code_of(&out);
        assert!(
            code.contains("re-server") && !code.contains("re-client"),
            "{code}"
        );
        assert!(
            code.contains("re-secret") && !code.contains("createServerOnlyFn("),
            "{code}"
        );
    }

    #[test]
    fn the_apps_start_instance_is_followed_to_its_create_start() {
        let dir = app();
        let root = dir.path();
        let file = root.join("src/lib/middleware.ts");
        let source = std::fs::read_to_string(&file).unwrap();
        let modules = FsModules::new(root);
        let rel = "src/lib/middleware.ts";
        assert_eq!(
            start_instances(&modules, &source, file.to_str().unwrap(), rel),
            vec![("./instance".to_string(), "startInstance".to_string())]
        );
        // The server keeps a middleware chain whole, so the module is left as it is.
        let out = call(root, json!(["transform", file.to_str().unwrap(), source]));
        assert_eq!(out, Value::Null);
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
    fn a_dev_id_whose_file_climbs_out_of_the_root_validates_nothing() {
        use base64::Engine as _;
        let dir = app();
        let root = dir.path();
        // A copy of the provider beside the root, reachable by `..` alone.
        let outside = dir.path().parent().unwrap().join(format!(
            "{}-outside",
            dir.path().file_name().unwrap().to_str().unwrap()
        ));
        std::fs::create_dir_all(outside.join("src")).unwrap();
        std::fs::write(outside.join("src/fns.ts"), COUNT).unwrap();
        let outside_name = outside.file_name().unwrap().to_str().unwrap().to_string();
        let id = |file: &str| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                json!({ "file": file, "export": "getCount_createServerFn_handler" }).to_string(),
            )
        };
        for file in [
            format!("/../{outside_name}/src/fns.ts"),
            format!("../{outside_name}/src/fns.ts?tss-serverfn-split"),
            format!(
                "{}/src/lib/../../../{outside_name}/src/fns.ts",
                root.display()
            ),
            format!("/@fs{}/src/../../{outside_name}/src/fns.ts", root.display()),
        ] {
            assert_eq!(
                call(root, json!(["validate", id(&file)])),
                Value::Null,
                "{file}"
            );
        }
        // The same function under the root, root-relative and as an /@fs/ url.
        assert_eq!(
            call(root, json!(["validate", id("/src/lib/count.functions.ts")])),
            json!({ "ok": true })
        );
        assert_eq!(
            call(
                root,
                json!([
                    "validate",
                    id(&format!(
                        "/@fs{}/src/lib/count.functions.ts",
                        root.display()
                    ))
                ])
            ),
            json!({ "ok": true })
        );
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn an_unknown_operation_is_an_error() {
        let dir = app();
        assert!(rpc(dir.path(), &[json!("explode")]).is_err());
    }
}
