// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Parity of oj's port of TanStack Start's compiler with Start's own test
//! fixtures and snapshots (`@tanstack/start-plugin-core/tests/*`), and with
//! the real compiler's output on extra inputs.
//!
//! Each fixture is compiled the way the matching `*.test.ts` compiles it
//! (`createServerFn`: id `/test/src/test.ts`, root `/test`, build mode, the
//! three sides; `createIsomorphicFn`/`envOnly`: client and server, id the
//! file name; `createMiddleware`: client only; `clientOnlyJSX`: server only,
//! id the file name) and compared with the
//! snapshot: byte for byte; after Babel-style reprinting of both sides (oxc
//! parse + codegen, comments dropped), which removes the formatting Babel's
//! printer imposes; the same with empty statements dropped; and with
//! whitespace and semicolons dropped, for text oxc cannot parse.
//!
//! Two more groups take expected outputs the real compiler wrote
//! (`run_start.mjs` in the scratchpad): `full`, every fixture with every
//! kind enabled as Start's plugin runs on a build (oj: the env-function pass
//! then the createServerFn pass, as `StartCodePlugin::compile` orders them),
//! and `probes`, inputs the snapshots lack.
//!
//! Env: `START_PLUGIN_CORE_TESTS` (the package's `tests` dir),
//! `START_PARITY_FULL`, `START_PARITY_PROBES` (dirs of `<input>.<mode>.expected`),
//! `START_PARITY_OUT` (where outputs land for diffing). Run with
//! `--nocapture` for the table; `START_PARITY_STRICT=1` fails on divergence.

use std::fs;
use std::path::{Path, PathBuf};

use oj_compiler::client_only_jsx::prune_client_only_jsx;
use oj_compiler::env_fns::{rewrite_env_fns, Env};
use oj_compiler::server_fns::{
    rewrite_client, rewrite_server_provider, rewrite_ssr_caller, Modules,
};

const SCRATCH: &str = "/tmp/claude-609298436/-home-raphael-amorim-lovable-dev-src-oj/012a9add-b0f2-4ba4-b75f-db50d98f7932/scratchpad";

/// The test drivers' `loadModule: async () => {}`: no other module is ever
/// read, so an import from another file resolves to nothing.
struct NoModules;

impl Modules for NoModules {
    fn read(&self, _from: &str, _specifier: &str) -> Option<(String, String)> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Client,
    ServerCaller,
    ServerProvider,
    EnvClient,
    EnvServer,
    /// The `<ClientOnly>` pruning, a server-only kind.
    ClientOnlyServer,
    AllClient,
    AllServer,
    AllServerProvider,
}

impl Side {
    fn folder(self) -> &'static str {
        match self {
            Side::Client => "client",
            Side::ServerCaller => "server-caller",
            Side::ServerProvider => "server-provider",
            Side::EnvClient => "env-client",
            Side::EnvServer => "env-server",
            Side::ClientOnlyServer => "server",
            Side::AllClient => "all-client",
            Side::AllServer => "all-server",
            Side::AllServerProvider => "all-server-provider",
        }
    }

    fn from_mode(mode: &str) -> Option<Side> {
        Some(match mode {
            "client" => Side::Client,
            "server-caller" => Side::ServerCaller,
            "server-provider" => Side::ServerProvider,
            "env-client" => Side::EnvClient,
            "env-server" => Side::EnvServer,
            "all-client" => Side::AllClient,
            "all-server" => Side::AllServer,
            "all-server-provider" => Side::AllServerProvider,
            _ => return None,
        })
    }
}

/// oj's output for `code` on `side`: `Ok(None)` when oj leaves the module as
/// it is (Start returns null then).
fn run_oj(code: &str, side: Side, rel: &str) -> Result<Option<String>, String> {
    let out = match side {
        Side::Client => rewrite_client(code, rel, &NoModules).map_err(|e| e.to_string()),
        Side::ServerCaller => rewrite_ssr_caller(code, rel, &NoModules).map_err(|e| e.to_string()),
        Side::ServerProvider => {
            rewrite_server_provider(code, rel, &NoModules).map_err(|e| e.to_string())
        }
        Side::EnvClient => rewrite_env_fns(code, rel, Env::Client),
        Side::EnvServer => rewrite_env_fns(code, rel, Env::Server),
        Side::ClientOnlyServer => Ok(prune_client_only_jsx(code, rel)),
        Side::AllClient | Side::AllServer | Side::AllServerProvider => {
            // StartCodePlugin::compile: on the server the `<ClientOnly>`
            // pruning, then the environment functions, then the
            // createServerFn split on what they left.
            let env = if side == Side::AllClient {
                Env::Client
            } else {
                Env::Server
            };
            let pruned = if env == Env::Server {
                prune_client_only_jsx(code, rel)
            } else {
                None
            };
            let code1 = pruned.clone().unwrap_or_else(|| code.to_string());
            let after_env = rewrite_env_fns(&code1, rel, env)?.or(pruned);
            let code2 = after_env.clone().unwrap_or_else(|| code.to_string());
            let after_fns = match side {
                Side::AllClient => {
                    rewrite_client(&code2, rel, &NoModules).map_err(|e| e.to_string())?
                }
                Side::AllServer => {
                    rewrite_ssr_caller(&code2, rel, &NoModules).map_err(|e| e.to_string())?
                }
                _ => rewrite_server_provider(&code2, rel, &NoModules).map_err(|e| e.to_string())?,
            };
            Ok(after_fns.or(after_env))
        }
    }?;
    // Start's createServerFn tests hash and print the id's path `src/test.ts`
    // while parsing the fixture as its own extension (`parserFilename`); oj
    // takes both from `rel`, so a `.tsx` fixture is run as `src/test.tsx` and
    // its ids and `filename` are mapped to the `.ts` ones here. The mapping
    // itself checks oj's id formula against the snapshot's ids.
    let Some(out) = out else { return Ok(None) };
    if rel == "src/test.ts" || !rel.starts_with("src/test.") {
        return Ok(Some(out));
    }
    let mut mapped = out.replace("filename: \"src/test.tsx\"", "filename: \"src/test.ts\"");
    for f in oj_compiler::server_fns::find_server_fns(code, rel, &NoModules) {
        mapped = mapped.replace(
            &oj_compiler::server_fns::server_fn_id(rel, &f.name),
            &oj_compiler::server_fns::server_fn_id("src/test.ts", &f.name),
        );
    }
    Ok(Some(mapped))
}

fn source_type(path: &str) -> oxc_span::SourceType {
    oxc_span::SourceType::from_path(path.split('?').next().unwrap_or(path))
        .unwrap_or_else(|_| oxc_span::SourceType::tsx())
}

/// Babel-style reprint: parse and print again with comments dropped, so only
/// the token stream (and its tree) is compared. None when it does not parse.
fn reprint(code: &str, path: &str) -> Option<String> {
    let allocator = oxc_allocator::Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, code, source_type(path)).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return None;
    }
    Some(
        oxc_codegen::Codegen::new()
            .with_options(oxc_codegen::CodegenOptions {
                comments: oxc_codegen::CommentOptions::disabled(),
                ..Default::default()
            })
            .build(&parsed.program)
            .code,
    )
}

/// The reprint without its empty statements (codegen prints each as a line
/// holding `;`).
fn without_empty_statements(reprinted: &str) -> String {
    reprinted
        .lines()
        .filter(|l| l.trim() != ";")
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whitespace, semicolons and quote style dropped.
fn squash(code: &str) -> String {
    code.chars()
        .filter(|c| !c.is_whitespace() && *c != ';')
        .map(|c| if c == '\'' { '"' } else { c })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Identical,
    TokenIdentical,
    /// Token-identical once empty statements are dropped.
    EmptyStmtOnly,
    SquashIdentical,
    Divergent,
    /// Start changed the module, oj did not.
    OjNoChange,
    /// oj changed the module, Start did not (`no-transform`).
    OjChanged,
    /// Both refuse the module.
    BothError,
    /// Start throws, oj compiles.
    OjShouldError,
    OjError,
}

struct Case {
    group: &'static str,
    name: String,
    side: Side,
    /// The `rel`/path oj is given (also picks the parser's language).
    rel: String,
    input: String,
    expected: String,
}

fn fixture_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy();
            (n.ends_with(".ts") || n.ends_with(".tsx")) && !n.contains(".expected")
        })
        .collect();
    files.sort();
    files
}

fn fixture_cases(tests: &Path) -> Vec<Case> {
    let mut cases = Vec::new();
    let mut read_dir =
        |group: &'static str, sides: &[(Side, &str)], rel_of: &dyn Fn(&str) -> String| {
            let dir = tests.join(group);
            for file in fixture_files(&dir.join("test-files")) {
                let name = file.file_name().unwrap().to_string_lossy().into_owned();
                let input = fs::read_to_string(&file).unwrap();
                for &(side, folder) in sides {
                    let snap = dir.join("snapshots").join(folder).join(&name);
                    let Ok(expected) = fs::read_to_string(&snap) else {
                        continue;
                    };
                    cases.push(Case {
                        group,
                        name: name.clone(),
                        side,
                        rel: rel_of(&name),
                        input: input.clone(),
                        expected,
                    });
                }
            }
        };
    // createServerFn.test.ts: id `/test/src/test.ts`, root `/test`,
    // parserFilename `/test/src/<filename>` (the language), mode build.
    read_dir(
        "createServerFn",
        &[
            (Side::Client, "client"),
            (Side::ServerCaller, "server-caller"),
            (Side::ServerProvider, "server-provider"),
        ],
        &|name| {
            let ext = name.rsplit('.').next().unwrap_or("tsx");
            format!("src/test.{ext}")
        },
    );
    let env_sides = [(Side::EnvClient, "client"), (Side::EnvServer, "server")];
    read_dir("createIsomorphicFn", &env_sides, &|name| name.to_string());
    read_dir("envOnly", &env_sides, &|name| name.to_string());
    read_dir(
        "createMiddleware",
        &[(Side::EnvClient, "client")],
        &|name| name.to_string(),
    );
    // clientOnlyJSX.test.ts: server only, id the file name.
    read_dir(
        "clientOnlyJSX",
        &[(Side::ClientOnlyServer, "server")],
        &|name| name.to_string(),
    );
    cases
}

/// `<input>.<mode>.expected` files next to (or, for `full`, in `expected_dir`
/// for) each input: what the real compiler made of it with the mode's
/// kinds, id `/test/src/<input>`.
fn generated_cases(group: &'static str, inputs: &[PathBuf], expected_dir: &Path) -> Vec<Case> {
    let mut cases = Vec::new();
    for file in inputs {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        let input = fs::read_to_string(file).unwrap();
        for mode in [
            "client",
            "server-caller",
            "server-provider",
            "env-client",
            "env-server",
            "all-client",
            "all-server",
            "all-server-provider",
        ] {
            let Ok(expected) =
                fs::read_to_string(expected_dir.join(format!("{name}.{mode}.expected")))
            else {
                continue;
            };
            let side = Side::from_mode(mode).unwrap();
            // The env drivers compile with id = the file name; the others
            // with `/test/src/<name>` under root `/test`.
            let rel = match side {
                Side::EnvClient | Side::EnvServer => name.clone(),
                _ => format!("src/{name}"),
            };
            cases.push(Case {
                group,
                name: name.clone(),
                side,
                rel,
                input: input.clone(),
                expected,
            });
        }
    }
    cases
}

/// The inline snapshots of createServerFn.test.ts and createMiddleware.test.ts.
fn inline_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let mut add = |name: &str, side: Side, rel: &str, input: &str, expected: &str| {
        cases.push(Case {
            group: "inline",
            name: name.to_string(),
            side,
            rel: rel.to_string(),
            input: input.to_string(),
            expected: expected.to_string(),
        });
    };
    let validator = "
        import { createServerFn } from '@tanstack/react-start'
        const myServerFn = createServerFn()
          .validator((input: string) => input)
          .handler(({ input }) => input)";
    add(
        "validator-method",
        Side::Client,
        "src/test.ts",
        validator,
        "import { createClientRpc } from '@tanstack/react-start/client-rpc';
import { createServerFn } from '@tanstack/react-start';
const myServerFn = createServerFn().handler(createClientRpc(\"2c205add8e6755de551521133ddff3d48859b1631add5f1bbe5c48a5664f319b\"));",
    );
    let identifiers = "
        import { createServerFn } from '@tanstack/react-start'
        const myFunc = () => {
          return 'hello from the server'
        }
        const myServerFn = createServerFn().handler(myFunc)";
    add(
        "identifiers-of-functions",
        Side::Client,
        "src/test.ts",
        identifiers,
        "import { createClientRpc } from '@tanstack/react-start/client-rpc';
import { createServerFn } from '@tanstack/react-start';
const myServerFn = createServerFn().handler(createClientRpc(\"2c205add8e6755de551521133ddff3d48859b1631add5f1bbe5c48a5664f319b\"));",
    );
    add(
        "identifiers-of-functions",
        Side::ServerCaller,
        "src/test.ts",
        identifiers,
        "import { createSsrRpc } from '@tanstack/react-start/ssr-rpc';
import { createServerFn } from '@tanstack/react-start';
const myServerFn = createServerFn().handler(createSsrRpc(\"2c205add8e6755de551521133ddff3d48859b1631add5f1bbe5c48a5664f319b\"));",
    );
    add(
        "identifiers-of-functions",
        Side::ServerProvider,
        "src/test.ts",
        identifiers,
        "import { createServerRpc } from '@tanstack/react-start/server-rpc';
import { createServerFn } from '@tanstack/react-start';
const myFunc = () => {
  return 'hello from the server';
};
const myServerFn_createServerFn_handler = createServerRpc({
  id: \"2c205add8e6755de551521133ddff3d48859b1631add5f1bbe5c48a5664f319b\",
  name: \"myServerFn\",
  filename: \"src/test.ts\"
}, opts => myServerFn.__executeServer(opts));
const myServerFn = createServerFn().handler(myServerFn_createServerFn_handler, myFunc);
export { myServerFn_createServerFn_handler };",
    );
    add(
        "remove-import-only-handler",
        Side::Client,
        "src/test.ts",
        "
      import { createServerFn } from '@tanstack/react-start'
      import { getUsers } from './server'

      export const getUsersFn = createServerFn().handler(getUsers)
    ",
        "import { createClientRpc } from '@tanstack/react-start/client-rpc';
import { createServerFn } from '@tanstack/react-start';
export const getUsersFn = createServerFn().handler(createClientRpc(\"a78c63d4bb3c0b10a8b70902c73611fbf0b9229e0807b065c03c939f9c0ce100\"));",
    );
    add(
        "keep-import-still-referenced",
        Side::Client,
        "src/test.ts",
        "
      import { createServerFn } from '@tanstack/react-start'
      import { getUsers } from './server'

      export const getUsersFn = createServerFn().handler(getUsers)
      console.log(getUsers)
    ",
        "import { createClientRpc } from '@tanstack/react-start/client-rpc';
import { createServerFn } from '@tanstack/react-start';
import { getUsers } from './server';
export const getUsersFn = createServerFn().handler(createClientRpc(\"a78c63d4bb3c0b10a8b70902c73611fbf0b9229e0807b065c03c939f9c0ce100\"));
console.log(getUsers);",
    );
    let dce = "
      import { createServerFn } from '@tanstack/react-start'
      const exportedVar = 'exported'
      export const exportedFn = createServerFn().handler(async () => {
        return exportedVar
      })
      const nonExportedVar = 'non-exported'
      const nonExportedFn = createServerFn().handler(async () => {
        return nonExportedVar
      })";
    add(
        "dce-by-default",
        Side::Client,
        "src/test.ts",
        dce,
        "import { createClientRpc } from '@tanstack/react-start/client-rpc';
import { createServerFn } from '@tanstack/react-start';
export const exportedFn = createServerFn().handler(createClientRpc(\"c306c96e9256c7604f2a6022c4c94eb89f863274c022bc45b03970f067ea9864\"));
const nonExportedFn = createServerFn().handler(createClientRpc(\"f4403dc0b18e216dfe0a9711cab028bc1b9768175daa9236d7115e29c99d76c2\"));",
    );
    add(
        "dce-by-default",
        Side::ServerCaller,
        "src/test.ts",
        dce,
        "import { createSsrRpc } from '@tanstack/react-start/ssr-rpc';
import { createServerFn } from '@tanstack/react-start';
export const exportedFn = createServerFn().handler(createSsrRpc(\"c306c96e9256c7604f2a6022c4c94eb89f863274c022bc45b03970f067ea9864\"));
const nonExportedFn = createServerFn().handler(createSsrRpc(\"f4403dc0b18e216dfe0a9711cab028bc1b9768175daa9236d7115e29c99d76c2\"));",
    );
    add(
        "dce-by-default",
        Side::ServerProvider,
        "src/test.ts",
        dce,
        "import { createServerRpc } from '@tanstack/react-start/server-rpc';
import { createServerFn } from '@tanstack/react-start';
const exportedVar = 'exported';
const exportedFn_createServerFn_handler = createServerRpc({
  id: \"c306c96e9256c7604f2a6022c4c94eb89f863274c022bc45b03970f067ea9864\",
  name: \"exportedFn\",
  filename: \"src/test.ts\"
}, opts => exportedFn.__executeServer(opts));
const exportedFn = createServerFn().handler(exportedFn_createServerFn_handler, async () => {
  return exportedVar;
});
const nonExportedVar = 'non-exported';
const nonExportedFn_createServerFn_handler = createServerRpc({
  id: \"f4403dc0b18e216dfe0a9711cab028bc1b9768175daa9236d7115e29c99d76c2\",
  name: \"nonExportedFn\",
  filename: \"src/test.ts\"
}, opts => nonExportedFn.__executeServer(opts));
const nonExportedFn = createServerFn().handler(nonExportedFn_createServerFn_handler, async () => {
  return nonExportedVar;
});
export { exportedFn_createServerFn_handler, nonExportedFn_createServerFn_handler };",
    );
    add(
        "middleware-validator-method",
        Side::EnvClient,
        "test.ts",
        "
      import { createMiddleware } from '@tanstack/react-start'
      const myMiddleware = createMiddleware({ type: 'function' })
        .validator((input: string) => input)
        .server(async ({ next }) => {
          return next()
        })",
        "import { createMiddleware } from '@tanstack/react-start';
const myMiddleware = createMiddleware({
  type: 'function'
});",
    );
    cases
}

fn classify(case: &Case, out: &Result<Option<String>, String>) -> (Status, String) {
    let expected_error = case.expected.starts_with("<error>");
    let expected_none = case.expected.trim() == "no-transform";
    match out {
        Err(e) => {
            if expected_error {
                (Status::BothError, e.clone())
            } else {
                (Status::OjError, e.clone())
            }
        }
        Ok(None) => {
            if expected_none {
                (Status::Identical, String::new())
            } else if expected_error {
                (Status::OjShouldError, String::new())
            } else {
                (Status::OjNoChange, String::new())
            }
        }
        Ok(Some(actual)) => {
            if expected_error {
                return (Status::OjShouldError, String::new());
            }
            if expected_none {
                return (Status::OjChanged, String::new());
            }
            if actual == &case.expected {
                return (Status::Identical, String::new());
            }
            let a = reprint(actual, &case.rel);
            let e = reprint(&case.expected, &case.rel);
            match (&a, &e) {
                (Some(a), Some(e)) if a == e => (Status::TokenIdentical, String::new()),
                (Some(a), Some(e))
                    if without_empty_statements(a) == without_empty_statements(e) =>
                {
                    (Status::EmptyStmtOnly, String::new())
                }
                _ => {
                    let note = match (&a, &e) {
                        (None, _) => "oj output does not parse".to_string(),
                        (_, None) => "snapshot does not parse with oxc".to_string(),
                        _ => String::new(),
                    };
                    if squash(actual) == squash(&case.expected) {
                        (Status::SquashIdentical, note)
                    } else {
                        (Status::Divergent, note)
                    }
                }
            }
        }
    }
}

fn first_token_diff(a: &str, b: &str) -> String {
    let at: Vec<&str> = a.split_whitespace().collect();
    let bt: Vec<&str> = b.split_whitespace().collect();
    let mut i = 0;
    while i < at.len() && i < bt.len() && at[i] == bt[i] {
        i += 1;
    }
    let ctx = |t: &[&str]| {
        let lo = i.saturating_sub(6);
        let hi = (i + 14).min(t.len());
        t[lo..hi].join(" ")
    };
    format!("    expected: …{}…\n    oj:       …{}…", ctx(&bt), ctx(&at))
}

#[test]
fn start_fixture_parity() {
    let scratch = PathBuf::from(SCRATCH);
    let tests = std::env::var("START_PLUGIN_CORE_TESTS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| scratch.join("refs/router/packages/start-plugin-core/tests"));
    if !tests.is_dir() {
        eprintln!("start_parity: {} missing, skipping", tests.display());
        return;
    }
    let full_dir = std::env::var("START_PARITY_FULL")
        .map(PathBuf::from)
        .unwrap_or_else(|_| scratch.join("full_expected"));
    let probes_dir = std::env::var("START_PARITY_PROBES")
        .map(PathBuf::from)
        .unwrap_or_else(|_| scratch.join("probes"));
    let out_dir = std::env::var("START_PARITY_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| scratch.join("_oj_parity_out"));

    let mut cases = fixture_cases(&tests);
    cases.extend(inline_cases());
    if full_dir.is_dir() {
        let mut inputs = Vec::new();
        for group in [
            "createServerFn",
            "createMiddleware",
            "createIsomorphicFn",
            "envOnly",
        ] {
            inputs.extend(fixture_files(&tests.join(group).join("test-files")));
        }
        cases.extend(generated_cases("full", &inputs, &full_dir));
    }
    if probes_dir.is_dir() {
        let inputs = fixture_files(&probes_dir);
        cases.extend(generated_cases("probes", &inputs, &probes_dir));
    }

    let mut rows = Vec::new();
    let mut divergent = 0;
    for case in &cases {
        let out = run_oj(&case.input, case.side, &case.rel);
        let (status, note) = classify(case, &out);
        if !matches!(
            status,
            Status::Identical | Status::TokenIdentical | Status::BothError
        ) {
            divergent += 1;
        }
        let dir = out_dir.join(case.group).join(case.side.folder());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{}.expected", case.name)), &case.expected).unwrap();
        let actual_text = match &out {
            Ok(Some(a)) => a.clone(),
            Ok(None) => "no-transform".to_string(),
            Err(e) => format!("<error> {e}"),
        };
        fs::write(dir.join(format!("{}.oj", case.name)), &actual_text).unwrap();
        if let (Some(a), Some(e)) = (
            reprint(&actual_text, &case.rel),
            reprint(&case.expected, &case.rel),
        ) {
            fs::write(dir.join(format!("{}.oj.reprint", case.name)), &a).unwrap();
            fs::write(dir.join(format!("{}.expected.reprint", case.name)), &e).unwrap();
        }
        let detail = match status {
            Status::Divergent | Status::SquashIdentical => {
                let a = reprint(&actual_text, &case.rel).unwrap_or(actual_text.clone());
                let e = reprint(&case.expected, &case.rel).unwrap_or(case.expected.clone());
                first_token_diff(&a, &e)
            }
            Status::OjError | Status::BothError => format!("    oj: {note}"),
            Status::OjShouldError => format!(
                "    start: {}",
                case.expected
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(120)
                    .collect::<String>()
            ),
            _ => String::new(),
        };
        rows.push((
            case.group,
            case.name.clone(),
            case.side,
            status,
            note,
            detail,
        ));
    }

    println!(
        "\n{:<16} {:<44} {:<20} status",
        "group", "fixture", "side"
    );
    for (group, name, side, status, note, detail) in &rows {
        println!(
            "{:<16} {:<44} {:<20} {:?}{}",
            group,
            name,
            side.folder(),
            status,
            if note.is_empty() || matches!(status, Status::OjError | Status::BothError) {
                String::new()
            } else {
                format!("  ({note})")
            }
        );
        if !detail.is_empty() {
            println!("{detail}");
        }
    }
    println!(
        "\n{} cases, {} not token-identical; outputs in {}",
        rows.len(),
        divergent,
        out_dir.display()
    );
    if std::env::var("START_PARITY_STRICT").is_ok() {
        assert_eq!(divergent, 0);
    }
}
