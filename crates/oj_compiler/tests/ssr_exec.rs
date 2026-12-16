// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Executes ssr_transform output through a mock module-runner runtime (Node) to
//! prove semantic correctness — live bindings, namespaces, re-exports, dynamic
//! import, import.meta — beyond what substring assertions can check.

use std::io::Write;
use std::path::Path;
use std::process::Command;

fn node_available() -> bool {
    Command::new("node")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

const HARNESS: &str = r#"
const AsyncFunction = Object.getPrototypeOf(async function(){}).constructor;
const fs = require("node:fs");
const entries = JSON.parse(fs.readFileSync(process.argv[2], "utf8"));
// As Vite's module runner: a module evaluates on its first import, its exports
// object is handed to a module that imports it in a cycle while it is still
// evaluating, exportAll skips keys already defined, and the body runs strict.
const sources = new Map(entries);
const registry = {};
const importFn = async (id) => registry[id] ?? evalMod(id);
async function evalMod(id) {
  const code = sources.get(id);
  if (code == null) throw new Error("no module " + id);
  const mod = {};
  registry[id] = mod;
  const exportName = (name, getter) =>
    Object.defineProperty(mod, name, { enumerable: true, configurable: true, get: getter });
  const exportAll = (obj) => {
    for (const k in obj) if (k !== "default" && !(k in mod)) exportName(k, () => obj[k]);
  };
  const fn = new AsyncFunction(
    "__vite_ssr_import__", "__vite_ssr_exportName__", "__vite_ssr_exportAll__",
    "__vite_ssr_dynamic_import__", "__vite_ssr_import_meta__", '"use strict";\n' + code);
  await fn(importFn, exportName, exportAll, importFn, { url: id });
  return mod;
}
(async () => {
  for (const [id] of entries) if (!registry[id]) await evalMod(id);
  const out = await registry["./main.js"].run();
  process.stdout.write(JSON.stringify(out));
})().catch((e) => { process.stderr.write(String(e && e.stack || e)); process.exit(1); });
"#;

fn transform(src: &str) -> String {
    oj_compiler::ssr::ssr_transform(src, Path::new("m.js"))
}

/// Runs `./main.js`'s `run()` over the rewritten modules in the harness and
/// returns what it resolved to; panics with the harness's stderr and the
/// modules when the run failed.
fn run_in_harness(modules: &[(&str, &str)]) -> serde_json::Value {
    let codes = serde_json::json!(modules);
    let mut codes_file = tempfile::NamedTempFile::new().unwrap();
    codes_file.write_all(codes.to_string().as_bytes()).unwrap();
    let mut harness = tempfile::Builder::new().suffix(".cjs").tempfile().unwrap();
    harness.write_all(HARNESS.as_bytes()).unwrap();
    let out = Command::new("node")
        .arg(harness.path())
        .arg(codes_file.path())
        .output()
        .expect("run node harness");
    assert!(
        out.status.success(),
        "harness failed: {}\n{}",
        String::from_utf8_lossy(&out.stderr),
        modules
            .iter()
            .map(|(id, code)| format!("--- {id} ---\n{code}\n"))
            .collect::<String>()
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn ssr_output_executes_with_live_bindings_and_reexports() {
    if !node_available() {
        eprintln!("SKIP ssr_exec: node not available");
        return;
    }

    // A dependency with a live `let`, a fn that mutates it, a default, a named
    // const, plus a re-export barrel and a namespace consumer.
    let dep = transform(
        "export let count = 0;\
         export function inc() { count++ }\
         export const label = 'dep';\
         export default 42;",
    );
    let barrel = transform("export * from './dep.js';\nexport { label as tag } from './dep.js';");
    let main = transform(
        "import def, { count, inc, label } from './dep.js';\
         import * as ns from './dep.js';\
         import { tag } from './barrel.js';\
         export async function run() {\
           const before = count;\
           inc(); inc();\
           const dyn = await import('./dep.js');\
           return { def, before, after: count, nsAfter: ns.count, label, tag, dynDefault: dyn.default, meta: import.meta.url };\
         }",
    );

    let codes = serde_json::json!([
        ["./dep.js", dep],
        ["./barrel.js", barrel],
        ["./main.js", main],
    ]);

    let mut codes_file = tempfile::NamedTempFile::new().unwrap();
    codes_file.write_all(codes.to_string().as_bytes()).unwrap();

    let mut harness = tempfile::Builder::new().suffix(".cjs").tempfile().unwrap();
    harness.write_all(HARNESS.as_bytes()).unwrap();

    let out = Command::new("node")
        .arg(harness.path())
        .arg(codes_file.path())
        .output()
        .expect("run node harness");
    assert!(
        out.status.success(),
        "harness failed: {}\n--- main ---\n{main}",
        String::from_utf8_lossy(&out.stderr),
    );
    let result: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("bad json: {}", String::from_utf8_lossy(&out.stdout)));

    assert_eq!(result["def"], 42, "default import");
    assert_eq!(result["before"], 0, "live binding before mutation");
    assert_eq!(
        result["after"], 2,
        "live binding after inc() x2 (member access is live)"
    );
    assert_eq!(result["nsAfter"], 2, "namespace member is live");
    assert_eq!(result["label"], "dep", "named import");
    assert_eq!(result["tag"], "dep", "re-export alias through barrel");
    assert_eq!(result["dynDefault"], 42, "dynamic import default");
    assert_eq!(result["meta"], "./main.js", "import.meta.url");
}

#[test]
fn ssr_output_handles_extends_import_and_this_stripping() {
    if !node_available() {
        eprintln!("SKIP ssr_exec: node not available");
        return;
    }
    // Base has a method that relies on `this`; a free-function export that would
    // bind `this` wrongly if not stripped; and a subclass extending the import.
    let dep = transform(
        "export class Base { who() { return this.kind } constructor() { this.kind = 'base' } }\
         export function raw() { return this === undefined || this === globalThis ? 'unbound' : 'bound' }",
    );
    let main = transform(
        "import { Base, raw } from './dep.js';\
         class Derived extends Base { who() { return 'derived:' + super.who() } }\
         export function run() { return { sub: new Derived().who(), thisMode: raw() }; }",
    );
    let codes = serde_json::json!([["./dep.js", dep], ["./main.js", main]]);

    let mut codes_file = tempfile::NamedTempFile::new().unwrap();
    codes_file.write_all(codes.to_string().as_bytes()).unwrap();
    let mut harness = tempfile::Builder::new().suffix(".cjs").tempfile().unwrap();
    harness.write_all(HARNESS.as_bytes()).unwrap();

    let out = Command::new("node")
        .arg(harness.path())
        .arg(codes_file.path())
        .output()
        .expect("run node harness");
    assert!(
        out.status.success(),
        "harness failed: {}\n--- main ---\n{main}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("bad json: {}", String::from_utf8_lossy(&out.stdout)));

    assert_eq!(
        result["sub"], "derived:base",
        "subclass extending an imported class + super()"
    );
    assert_eq!(
        result["thisMode"], "unbound",
        "(0, import.fn)() strips `this` at call sites"
    );
}

#[test]
fn ssr_output_serves_a_function_export_inside_an_import_cycle() {
    if !node_available() {
        eprintln!("SKIP ssr_exec: node not available");
        return;
    }
    // a imports b, b imports a and calls a's function export at its top level
    // while a is still waiting on that very import: legal in ESM (function
    // declarations are initialised at body entry), and so under Vite's
    // transform, whose export getters precede the hoisted imports.
    let a = transform(
        "import { helper } from './b.js';\
         export function mine() { return 'ok' }\
         export const result = helper();",
    );
    let b = transform("import { mine } from './a.js';\nexport function helper() { return mine() }\nexport const seen = mine()");
    let main = transform(
        "import { result } from './a.js';\
         import { seen } from './b.js';\
         export async function run() { return { result, seen } }",
    );
    let codes = serde_json::json!([["./main.js", main], ["./a.js", a], ["./b.js", b]]);

    let mut codes_file = tempfile::NamedTempFile::new().unwrap();
    codes_file.write_all(codes.to_string().as_bytes()).unwrap();
    let mut harness = tempfile::Builder::new().suffix(".cjs").tempfile().unwrap();
    harness.write_all(HARNESS.as_bytes()).unwrap();

    let out = Command::new("node")
        .arg(harness.path())
        .arg(codes_file.path())
        .output()
        .expect("run node harness");
    assert!(
        out.status.success(),
        "harness failed: {}\n--- a ---\n{a}\n--- b ---\n{b}",
        String::from_utf8_lossy(&out.stderr),
    );
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["result"], "ok");
    assert_eq!(result["seen"], "ok");
}

// A function body is no block statement in oxc, and a directive no statement:
// without the `;` Vite's walker gives them, `const x = 1` ahead of a rewritten
// `(0, ns.a)()` reads as `1(...)` when the function runs, and `'use client'`
// on its own line calls the line after it as the module evaluates.
#[test]
fn ssr_output_of_semicolon_less_function_bodies_and_directives_executes() {
    if !node_available() {
        eprintln!("SKIP ssr_exec: node not available");
        return;
    }
    let dep = transform("export const a = () => 1\nexport const o = { b: () => 2 }");
    let main = transform(
        "'use client'\nimport { a, o } from './dep.js'\na()\nexport function f() {\n  'use strict'\n  const x = 1\n  a()\n  return x\n}\nconst g = () => {\n  let y = 2\n  o.b()\n  return y\n}\nclass K {\n  m() {\n    const z = 3\n    a()\n    return z\n  }\n}\nexport async function run() {\n  return { f: f(), g: g(), m: new K().m() }\n}",
    );
    let result = run_in_harness(&[("./dep.js", &dep), ("./main.js", &main)]);
    assert_eq!(result["f"], 1);
    assert_eq!(result["g"], 2);
    assert_eq!(result["m"], 3);
}

#[test]
fn ssr_output_of_a_semicolon_less_module_executes() {
    if !node_available() {
        eprintln!("SKIP ssr_exec: node not available");
        return;
    }
    let dep =
        transform("export const a = () => 1\nexport let n = 0\nexport function bump() { n++ }");
    let main = transform(
        "import { a, n, bump } from './dep.js'\nconst y = 1\na()\nbump()\nexport async function run() {\n  const r = { y, z: a(), n }\n  return r\n}",
    );
    let codes = serde_json::json!([["./dep.js", dep], ["./main.js", main]]);
    let mut codes_file = tempfile::NamedTempFile::new().unwrap();
    codes_file.write_all(codes.to_string().as_bytes()).unwrap();
    let mut harness = tempfile::Builder::new().suffix(".cjs").tempfile().unwrap();
    harness.write_all(HARNESS.as_bytes()).unwrap();
    let out = Command::new("node")
        .arg(harness.path())
        .arg(codes_file.path())
        .output()
        .expect("run node harness");
    assert!(
        out.status.success(),
        "harness failed: {}\n--- main ---\n{main}",
        String::from_utf8_lossy(&out.stderr),
    );
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["y"], 1);
    assert_eq!(result["z"], 1);
    assert_eq!(result["n"], 1);
}
