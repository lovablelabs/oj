// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! TanStack Start's import protection on the `oj` binary, which runs Start's
//! own plugin pair. Every outcome here is the one `vite build` / `vite dev`
//! gives the same app: a client-used `*.server.*` file, a
//! `@tanstack/react-start/server` import and a `server-only` marker fail the
//! build with Start's message (its code frame on the source, through
//! `getCombinedSourcemap`), as a `*.client.*` file does in the server build;
//! an import only a server function's handler uses compiles away and builds;
//! `importProtection` options reach the plugin. In dev the import is mocked,
//! its use logged in the page, and a page opened once the import is gone
//! hydrates.
//!
//! Under `importProtection.behavior: "error"` the dev server checks imports
//! itself (`oj_server::import_protection`) and the plugin host leaves Start's
//! plugins out: the violations it logs are the ones Start's plugin logs for
//! the same app, a handler-only import passes, and a page serves again once
//! its denied import is gone. The server render denies a `*.client.*` file
//! reached through an alias or a relative path, as Vite's import analysis
//! hands either to Start's plugin; under `"mock"` the render runs on the
//! mock. An app whose documents a worker renders keeps
//! Start's plugin, which denies that render's imports.
//!
//! The app is the Start fixture (see `start_app`). The browser half skips
//! without Chrome, unless `OJ_REQUIRE_BROWSER` is set.

#[path = "../../oj_server/tests/dev/browser.rs"]
#[allow(dead_code)]
mod browser;
#[allow(dead_code)]
mod start_app;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use browser::Page;
use start_app::{app, cloudflare_app, Server};

const SECRET: &str = "export const secret = () => \"server-secret\";\n";

/// The about route, importing `import` and rendering `extra` (set by `body`).
fn about(import: &str, body: &str) -> String {
    format!(
        r#"import {{ createRoute }} from "@tanstack/react-router";
import {{ useEffect, useState }} from "react";
{import}
import {{ rootRoute }} from "./__root";

export const aboutRoute = createRoute({{
  getParentRoute: () => rootRoute,
  path: "/about",
  component: About,
}});

function About() {{
  const [state, setState] = useState("ssr");
  useEffect(() => setState("hydrated"), []);
  {body}
  return (
    <main>
      <h1 className="fixture-heading">about-page-marker</h1>
      <p id="hydrated">{{state}}</p>
      {{extra}}
    </main>
  );
}}
"#
    )
}

const USES_SECRET: &str = "const extra = <p id=\"secret\">{secret()}</p>;";

/// The fixture with `files` written over it and `options` added to
/// `tanstackStart({ ... })`.
fn app_with(name: &str, files: &[(&str, String)], options: Option<&str>) -> Option<start_app::App> {
    let app = app(name)?;
    write_app(&app.0, files, options);
    Some(app)
}

fn write_app(root: &Path, files: &[(&str, String)], options: Option<&str>) {
    for (rel, body) in files {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    if let Some(options) = options {
        let config = root.join("vite.config.ts");
        let source = std::fs::read_to_string(&config).unwrap();
        let call = "tanstackStart({ server: { entry: \"ssr-entry\" } })";
        assert!(source.contains(call), "{source}");
        let with = format!("tanstackStart({{ server: {{ entry: \"ssr-entry\" }}, {options} }})");
        std::fs::write(&config, source.replacen(call, &with, 1)).unwrap();
    }
}

/// `oj build`: whether it succeeded, and its output.
fn build(root: &Path) -> (bool, String) {
    let _ = std::fs::remove_dir_all(root.join(".oj-cache"));
    let out = Command::new(env!("CARGO_BIN_EXE_oj"))
        .arg("build")
        .arg(root)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

/// Whether any client asset holds `needle`.
fn client_has(root: &Path, needle: &str) -> bool {
    fn walk(dir: &Path, needle: &str) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries.flatten().any(|e| {
            let path = e.path();
            if path.is_dir() {
                walk(&path, needle)
            } else {
                std::fs::read_to_string(&path).is_ok_and(|s| s.contains(needle))
            }
        })
    }
    walk(&root.join("dist/client"), needle)
}

fn assert_denied(text: &str, lines: &[&str]) {
    for line in lines {
        assert!(text.contains(line), "the output lacks {line:?}:\n{text}");
    }
}

#[test]
fn a_server_only_file_the_client_uses_fails_the_build() {
    let files = [
        ("src/server/secret.server.ts", SECRET.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { secret } from \"../server/secret.server\";",
                USES_SECRET,
            ),
        ),
    ];
    let Some(app) = app_with("ip-file", &files, None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(!ok, "the build succeeded:\n{text}");
    assert_denied(
        &text,
        &[
            "[import-protection] Import denied in client environment",
            "Denied by file pattern: **/*.server.*",
            "Importer: src/routes/about.tsx:15:33",
            "Import: \"../server/secret.server\"",
            "Resolved: src/server/secret.server.ts",
            "1. src/router.tsx:2:28 (entry) (import \"./routeTree\")",
            // The frame is the source the importer wrote, not compiled JSX.
            "> 15 |   const extra = <p id=\"secret\">{secret()}</p>;",
        ],
    );
}

#[test]
fn a_server_only_import_only_a_server_fn_uses_builds() {
    let files = [
        ("src/server/secret.server.ts", SECRET.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { createServerFn } from \"@tanstack/react-start\";\n\
                 import { secret } from \"../server/secret.server\";\n\
                 export const getSecret = createServerFn().handler(async () => secret());",
                "const extra = <button onClick={() => getSecret()}>go</button>;",
            ),
        ),
    ];
    let Some(app) = app_with("ip-server-fn", &files, None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(ok, "the build failed:\n{text}");
    assert!(!text.contains("[import-protection]"), "{text}");
    assert!(
        !client_has(&app.0, "server-secret"),
        "the client holds the server module"
    );
}

/// A `*.functions.ts` module outside the routes (so the router's code
/// splitter never sees it) whose only use of `@tanstack/react-start/server`
/// is inside a server function's handler. Start's compiler drops the handler
/// on the client and, with its dead-code pass, the import it used: the client
/// never imports the server entry, the build passes, and the dev page
/// hydrates without an import-protection error.
const HANDLER_ONLY_FNS: &str = r#"import { createServerFn } from "@tanstack/react-start";
import { getRequest } from "@tanstack/react-start/server";

export const whoAsks = createServerFn({ method: "POST" }).handler(async () => {
  return getRequest()?.method ?? "none";
});
"#;

fn handler_only_files() -> [(&'static str, String); 2] {
    [
        ("src/lib/who.functions.ts", HANDLER_ONLY_FNS.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { whoAsks } from \"../lib/who.functions\";",
                "const extra = <button onClick={() => whoAsks()}>ask</button>;",
            ),
        ),
    ]
}

#[test]
fn a_functions_modules_server_import_only_its_handler_uses_builds() {
    let Some(app) = app_with("ip-fns-module", &handler_only_files(), None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(ok, "the build failed:\n{text}");
    assert!(!text.contains("[import-protection]"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_a_page_whose_functions_module_imports_the_server_entry() {
    let Some(app) = app_with("ip-fns-module-dev", &handler_only_files(), None) else {
        return;
    };
    if browser::skip() {
        return;
    }
    let dev = Server::oj_dev(&app.0);
    let (hydrated, _, console, errors) = visit(&dev).await;
    assert!(
        hydrated,
        "the page did not hydrate: {errors:?} {console:?}\n{}",
        dev.output()
    );
    assert!(
        !dev.output().contains("[import-protection]")
            && !console.iter().any(|c| c.contains("[import-protection]")),
        "import protection flagged a handler-only import: {console:?}\n{}",
        dev.output()
    );
}

/// The same, with the server module loaded by `await import()` inside the
/// handler, and that module importing `@tanstack/react-start/server`. Start's
/// compiler drops the handler, and the dynamic import with it, on the client.
const DYNAMIC_SERVER: &str = r#"import { getRequest } from "@tanstack/react-start/server";

export const inspect = () => getRequest()?.method ?? "dynamic-server-secret";
"#;

const DYNAMIC_FNS: &str = r#"import { createServerFn } from "@tanstack/react-start";

export const inspectFn = createServerFn({ method: "POST" }).handler(async () => {
  const { inspect } = await import("./inspect.server");
  return inspect();
});
"#;

fn dynamic_handler_files() -> [(&'static str, String); 3] {
    [
        ("src/lib/inspect.server.ts", DYNAMIC_SERVER.to_string()),
        ("src/lib/inspect.functions.ts", DYNAMIC_FNS.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { inspectFn } from \"../lib/inspect.functions\";",
                "const extra = <button onClick={() => inspectFn()}>inspect</button>;",
            ),
        ),
    ]
}

#[test]
fn a_server_module_a_handler_imports_dynamically_builds() {
    let Some(app) = app_with("ip-dynamic", &dynamic_handler_files(), None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(ok, "the build failed:\n{text}");
    assert!(!text.contains("[import-protection]"), "{text}");
    assert!(
        !client_has(&app.0, "dynamic-server-secret"),
        "the client holds the server module"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_a_page_whose_handler_imports_a_server_module_dynamically() {
    let Some(app) = app_with("ip-dynamic-dev", &dynamic_handler_files(), None) else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    let (status, _) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    assert_eq!(status, 200, "the client entry\n{}", dev.output());
    assert!(
        !dev.output().contains("[import-protection]"),
        "import protection flagged a handler-only dynamic import\n{}",
        dev.output()
    );
    if browser::skip() {
        return;
    }
    let (hydrated, _, console, errors) = visit(&dev).await;
    assert!(
        hydrated,
        "the page did not hydrate: {errors:?} {console:?}\n{}",
        dev.output()
    );
    assert!(
        !console.iter().any(|c| c.contains("[import-protection]")),
        "import protection flagged a handler-only dynamic import: {console:?}"
    );
}

#[test]
fn the_start_server_entry_in_client_code_fails_the_build() {
    let files = [(
        "src/routes/about.tsx",
        about(
            "import { getRequestHeader } from \"@tanstack/react-start/server\";",
            "const extra = <p>{String(getRequestHeader(\"x\"))}</p>;",
        ),
    )];
    let Some(app) = app_with("ip-specifier", &files, None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(!ok, "the build succeeded:\n{text}");
    assert_denied(
        &text,
        &[
            "[import-protection] Import denied in client environment",
            "Denied by specifier pattern: @tanstack/react-start/server",
            "Import: \"@tanstack/react-start/server\"",
        ],
    );
}

#[test]
fn a_server_only_marked_module_the_client_uses_fails_the_build() {
    let files = [
        (
            "src/lib/secret.ts",
            format!("import \"@tanstack/react-start/server-only\";\n{SECRET}"),
        ),
        (
            "src/routes/about.tsx",
            about("import { secret } from \"../lib/secret\";", USES_SECRET),
        ),
    ];
    let Some(app) = app_with("ip-marker", &files, None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(!ok, "the build succeeded:\n{text}");
    assert_denied(
        &text,
        &[
            "[import-protection] Import denied in client environment",
            "Denied by marker: module is restricted to the opposite environment",
            "Importer: src/lib/secret.ts:1:8",
        ],
    );
}

#[test]
fn a_client_only_file_server_code_uses_fails_the_build() {
    let files = [
        (
            "src/lib/widget.client.ts",
            "export const widget = () => \"client-widget\";\n".to_string(),
        ),
        (
            "src/routes/about.tsx",
            about(
                "import { widget } from \"../lib/widget.client\";",
                "const extra = <p>{widget()}</p>;",
            ),
        ),
    ];
    let Some(app) = app_with("ip-client-file", &files, None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(!ok, "the build succeeded:\n{text}");
    assert_denied(
        &text,
        &[
            "[import-protection] Import denied in server environment",
            "Denied by file pattern: **/*.client.*",
        ],
    );
}

#[test]
fn import_protection_options_reach_the_plugin() {
    let files = [
        ("src/server/secret.server.ts", SECRET.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { secret } from \"../server/secret.server\";",
                USES_SECRET,
            ),
        ),
    ];
    // `behavior: "mock"`: the build warns, and ships the mock.
    let Some(app) = app_with(
        "ip-mock",
        &files,
        Some("importProtection: { behavior: \"mock\" }"),
    ) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(ok, "the mock build failed:\n{text}");
    assert_denied(
        &text,
        &["[import-protection] Import denied in client environment"],
    );
    assert!(
        !client_has(&app.0, "server-secret"),
        "the client holds the server module"
    );
    drop(app);

    // `enabled: false`: no check at all, as under Vite.
    let Some(app) = app_with(
        "ip-off",
        &files,
        Some("importProtection: { enabled: false }"),
    ) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(ok, "the unprotected build failed:\n{text}");
    assert!(!text.contains("[import-protection]"), "{text}");
}

/// A page's hydration, its secret's text, its console and its errors.
async fn visit(server: &Server) -> (bool, Option<String>, Vec<String>, Vec<String>) {
    let page = Page::open(&server.url("/about")).await;
    let hydrated = page
        .poll(
            r##"document.querySelector("#hydrated")?.textContent === "hydrated""##,
            Duration::from_secs(30),
        )
        .await;
    let secret: Option<String> = page
        .eval("document.querySelector('#secret')?.textContent ?? null")
        .await;
    let (console, errors) = (page.console(), page.errors());
    page.close().await;
    (hydrated, secret, console, errors)
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_mocks_a_server_only_import_and_recovers_once_it_is_gone() {
    let clean = about("", "const extra = null;");
    let Some(app) = app_with("ip-dev", &[("src/routes/about.tsx", clean.clone())], None) else {
        return;
    };
    if browser::skip() {
        return;
    }
    let root: &Path = &app.0;
    std::fs::write(root.join("src/server/secret.server.ts"), SECRET).unwrap();
    let route = root.join("src/routes/about.tsx");
    let dev = Server::oj_dev(root);
    let (hydrated, _, _, errors) = visit(&dev).await;
    assert!(
        hydrated,
        "the clean page did not hydrate: {errors:?}\n{}",
        dev.output()
    );

    std::fs::write(
        &route,
        about(
            "import { secret } from \"../server/secret.server\";",
            USES_SECRET,
        ),
    )
    .unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (_, secret, console, _) = visit(&dev).await;
    assert_ne!(
        secret.as_deref(),
        Some("server-secret"),
        "the page ran the server module\n{}",
        dev.output()
    );
    assert!(
        console
            .iter()
            .any(|c| c.contains("[import-protection] Mocked import used in dev client")),
        "the mock's use was not logged: {console:?}"
    );

    std::fs::write(&route, clean).unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (hydrated, _, _, errors) = visit(&dev).await;
    assert!(
        hydrated,
        "the page did not hydrate once the import was gone: {errors:?}\n{}",
        dev.output()
    );
    assert_eq!(
        errors,
        Vec::<String>::new(),
        "page errors once the import was gone"
    );
}

/// A middleware's server half, which calls into `@tanstack/react-start/server`,
/// compiles out of the client (Start's handleCreateMiddleware), so the client
/// neither ships it nor trips import protection.
#[test]
fn a_middlewares_server_half_stays_out_of_the_client() {
    let files = [
        (
            "src/server/auth.ts",
            "import { createMiddleware } from \"@tanstack/react-start\";\n\
             import { getRequestHeader } from \"@tanstack/react-start/server\";\n\
             export const authed = createMiddleware({ type: \"function\" }).server(({ next }) =>\n\
             \x20 next({ context: { who: getRequestHeader(\"x-who\") ?? \"server-secret\" } }),\n);\n"
                .to_string(),
        ),
        (
            "src/server/guarded.functions.ts",
            "import { createServerFn } from \"@tanstack/react-start\";\n\
             import { authed } from \"./auth\";\n\
             export const guarded = createServerFn({ method: \"POST\" })\n\
             \x20 .middleware([authed])\n\
             \x20 .handler(async ({ context }) => context.who);\n"
                .to_string(),
        ),
        (
            "src/routes/about.tsx",
            about(
                "import { guarded } from \"../server/guarded.functions\";",
                "const extra = <button onClick={() => guarded()}>go</button>;",
            ),
        ),
    ];
    let Some(app) = app_with("ip-middleware", &files, None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(ok, "the build failed:\n{text}");
    assert!(!text.contains("[import-protection]"), "{text}");
    assert!(
        !client_has(&app.0, "server-secret"),
        "the client holds the middleware's server half"
    );
}

/// A `server-only` marker in dev: once Start's plugin knows the marked file,
/// the importer's next compile gets the mock; once the marker is gone, the
/// client gets the module itself again (the plugin forgets a changed file's
/// marker).
#[tokio::test(flavor = "multi_thread")]
async fn dev_serves_a_module_again_once_its_server_only_marker_is_gone() {
    let marked = format!("import \"@tanstack/react-start/server-only\";\n{SECRET}");
    let route = |n: u32| {
        about(
            &format!("import {{ secret }} from \"../lib/secret\"; // {n}"),
            USES_SECRET,
        )
    };
    let files = [
        ("src/lib/secret.ts", marked),
        ("src/routes/about.tsx", route(0)),
    ];
    let Some(app) = app_with("ip-dev-marker", &files, None) else {
        return;
    };
    if browser::skip() {
        return;
    }
    let dev = Server::oj_dev(&app.0);
    // The first load resolves the importer before the marked file's own
    // imports reveal the marker, as in Vite; the importer's next compile
    // gets the mock.
    let _ = visit(&dev).await;
    std::fs::write(app.0.join("src/routes/about.tsx"), route(1)).unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (_, mocked, console, _) = visit(&dev).await;
    assert_ne!(
        mocked.as_deref(),
        Some("server-secret"),
        "the marked module ran in the page\n{}",
        dev.output()
    );
    assert!(
        console
            .iter()
            .any(|c| c.contains("[import-protection] Mocked import used in dev client")),
        "the page did not use the mock: {console:?}"
    );

    std::fs::write(app.0.join("src/lib/secret.ts"), SECRET).unwrap();
    std::fs::write(app.0.join("src/routes/about.tsx"), route(2)).unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (hydrated, secret, _, errors) = visit(&dev).await;
    assert_eq!(
        secret.as_deref(),
        Some("server-secret"),
        "the unmarked module is still mocked; errors: {errors:?}\n{}",
        dev.output()
    );
    assert!(hydrated, "the page did not hydrate: {errors:?}");
}

/// A server-only module imported at the top of a `*.functions.ts` module
/// and used only inside a server function's handler, where the server-only
/// module itself imports `@tanstack/react-start/server`.
const DB_SERVER: &str = r#"import { getRequest } from "@tanstack/react-start/server";

export const db = { method: () => getRequest()?.method ?? "db-server-secret" };
"#;

fn data_fns(n: u32) -> String {
    format!(
        r#"import {{ createServerFn }} from "@tanstack/react-start";
import {{ db }} from "./db.server";

// edit {n}
export const readMethod = createServerFn({{ method: "POST" }})
  .inputValidator((input: {{ who: string }}) => input)
  .handler(async ({{ data }}) => {{
    return `${{data.who}}:${{db.method()}}`;
  }});
"#
    )
}

fn top_level_server_files() -> [(&'static str, String); 3] {
    [
        ("src/lib/db.server.ts", DB_SERVER.to_string()),
        ("src/lib/data.functions.ts", data_fns(0)),
        (
            "src/routes/about.tsx",
            about(
                "import { readMethod } from \"../lib/data.functions\";",
                "const extra = <button onClick={() => readMethod({ data: { who: \"me\" } })}>read</button>;",
            ),
        ),
    ]
}

/// The client bundle after an edit to the functions module: Start's compiler
/// drops the handler and the server-only import with it on the client, so the
/// rebuild must pass import protection as the first bundle did.
fn rebuild_keeps_handler_only_imports(name: &str, env: &[(&str, &str)]) {
    let Some(app) = app_with(
        name,
        &top_level_server_files(),
        Some("importProtection: { behavior: \"error\" }"),
    ) else {
        return;
    };
    let dev = Server::oj_dev_with(&app.0, env);
    let (status, _) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    assert_eq!(status, 200, "the client entry\n{}", dev.output());
    assert!(
        !dev.output().contains("[import-protection]"),
        "the first bundle flagged a handler-only import\n{}",
        dev.output()
    );
    for n in 1..=4 {
        match n {
            1 | 4 => std::fs::write(app.0.join("src/lib/data.functions.ts"), data_fns(n)).unwrap(),
            2 => {
                let route = app.0.join("src/routes/about.tsx");
                let text = std::fs::read_to_string(&route).unwrap();
                std::fs::write(&route, format!("{text}\n// edit {n}\n")).unwrap();
            }
            _ => {
                let server = app.0.join("src/lib/db.server.ts");
                std::fs::write(&server, format!("{DB_SERVER}// edit {n}\n")).unwrap();
            }
        }
        std::thread::sleep(Duration::from_secs(4));
        let (status, _) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
        assert_eq!(
            status,
            200,
            "the client entry after edit {n}\n{}",
            dev.output()
        );
        let output = dev.output();
        assert!(
            !output.contains("[import-protection]") && !output.contains("client bundle failed"),
            "rebuild {n} flagged a handler-only import\n{output}"
        );
    }
}

#[test]
fn a_rebuild_keeps_a_functions_modules_handler_only_server_import() {
    rebuild_keeps_handler_only_imports("ip-fns-rebuild", &[]);
}

#[test]
fn a_rebuild_behind_a_granular_gate_keeps_a_handler_only_server_import() {
    rebuild_keeps_handler_only_imports(
        "ip-fns-rebuild-gate",
        &[("OJ_HMR_GATE", "1"), ("OJ_HMR_FULL_RELOAD", "false")],
    );
}

#[test]
fn a_rebuild_behind_a_full_reload_gate_keeps_a_handler_only_server_import() {
    rebuild_keeps_handler_only_imports(
        "ip-fns-rebuild-reload",
        &[("OJ_HMR_GATE", "1"), ("OJ_HMR_FULL_RELOAD", "true")],
    );
}

/// A file-routed app (the router generator writes `routeTree.gen.ts`), as
/// Start's own template is laid out: the root route imports a functions
/// module whose server function takes a middleware from a `*.server.ts`
/// module and reads a second one only inside its handler; both server modules
/// import `@tanstack/react-start/server`. Import protection is set to its
/// strict shape: errors, and a directory pattern in place of the default file
/// patterns (so `*.server.ts` is not denied by name, only what it imports).
fn file_routed_app(name: &str) -> Option<start_app::App> {
    let files: &[(&str, String)] = &[
        (
            "package.json",
            r#"{ "name": "file-routed", "private": true, "type": "module", "dependencies": { "@tanstack/react-start": "*", "@tanstack/react-router": "*", "react": "*", "react-dom": "*" } }"#.to_string(),
        ),
        (
            "tsconfig.json",
            r#"{ "compilerOptions": { "jsx": "react-jsx", "module": "ESNext", "moduleResolution": "Bundler", "target": "ES2022", "strict": true, "skipLibCheck": true } }"#.to_string(),
        ),
        (
            "vite.config.ts",
            r#"import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [
    tanstackStart({
      importProtection: {
        behavior: "error",
        client: { files: ["**/server/**"], specifiers: ["server-only"] },
      },
    }),
    react(),
  ],
});
"#
            .to_string(),
        ),
        (
            "src/router.tsx",
            r#"import { createRouter } from "@tanstack/react-router";
import { routeTree } from "./routeTree.gen";

export function getRouter() {
  return createRouter({ routeTree, scrollRestoration: true });
}
"#
            .to_string(),
        ),
        (
            "src/routes/__root.tsx",
            root_route(0),
        ),
        (
            "src/routes/index.tsx",
            r#"import { createFileRoute } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { readMethod } from "../lib/data.functions";

export const Route = createFileRoute("/")({ component: Home });

function Home() {
  const [state, setState] = useState("ssr");
  useEffect(() => setState("hydrated"), []);
  return (
    <main>
      <p id="hydrated">{state}</p>
      <button onClick={() => readMethod({ data: { who: "me" } })}>read</button>
    </main>
  );
}
"#
            .to_string(),
        ),
        ("src/lib/data.functions.ts", guarded_fns(0)),
        ("src/lib/account.functions.ts", account_fns(0)),
        ("src/lib/auth.server.ts", auth_server(0)),
        ("src/lib/session.server.ts", session_server(0)),
    ];
    start_app::app_from(name, files)
}

fn root_route(n: u32) -> String {
    format!(
        r#"import {{ createRootRoute, HeadContent, Outlet, Scripts }} from "@tanstack/react-router";
import {{ whoAmI }} from "../lib/account.functions";

// edit {n}
export const Route = createRootRoute({{
  beforeLoad: async () => ({{ who: await whoAmI() }}),
  component: RootComponent,
}});

function RootComponent() {{
  return (
    <html lang="en">
      <head>
        <HeadContent />
      </head>
      <body>
        <Outlet />
        <Scripts />
      </body>
    </html>
  );
}}
"#
    )
}

fn guarded_fns(n: u32) -> String {
    format!(
        r#"import {{ createServerFn }} from "@tanstack/react-start";
import {{ requireAuth }} from "./auth.server";
import {{ db }} from "./session.server";

// edit {n}
export const readMethod = createServerFn({{ method: "POST" }})
  .middleware([requireAuth])
  .inputValidator((input: {{ who: string }}) => input)
  .handler(async ({{ data, context }}) => {{
    return `${{data.who}}:${{context.user}}:${{db.method()}}`;
  }});
"#
    )
}

fn account_fns(n: u32) -> String {
    format!(
        r#"import {{ createServerFn }} from "@tanstack/react-start";
import {{ currentUser }} from "./session.server";

// edit {n}
export const whoAmI = createServerFn({{ method: "GET" }}).handler(async () => {{
  return currentUser();
}});
"#
    )
}

fn auth_server(n: u32) -> String {
    format!(
        r#"import {{ createMiddleware }} from "@tanstack/react-start";
import {{ getRequestHeader }} from "@tanstack/react-start/server";

// edit {n}
export const requireAuth = createMiddleware({{ type: "function" }}).server(({{ next }}) =>
  next({{ context: {{ user: getRequestHeader("x-user") ?? "nobody" }} }}),
);
"#
    )
}

fn session_server(n: u32) -> String {
    format!(
        r#"import {{ getRequest }} from "@tanstack/react-start/server";

// edit {n}
export const db = {{ method: () => getRequest()?.method ?? "session-server-secret" }};
export const currentUser = () => getRequest()?.headers.get("x-user") ?? "anonymous";
"#
    )
}

fn assert_no_denial(dev: &Server, when: &str) {
    let output = dev.output();
    assert!(
        !output.contains("[import-protection]") && !output.contains("client bundle failed"),
        "{when}: import protection denied a server import the client never uses\n{output}"
    );
}

/// Every edit of the chain (the functions module, the root route importing
/// it, a server-only module) rebuilds the client without a denial, with a
/// page connected (so the engine's hot path runs) and without one.
async fn file_routed_rebuilds(name: &str, env: &[(&str, &str)], with_page: bool) {
    let Some(app) = file_routed_app(name) else {
        return;
    };
    if with_page && browser::skip() {
        return;
    }
    let dev = Server::oj_dev_with(&app.0, env);
    let (status, _) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    assert_eq!(status, 200, "the client entry\n{}", dev.output());
    assert_no_denial(&dev, "the first bundle");
    let page = if with_page {
        let page = Page::open(&dev.url("/")).await;
        assert!(
            page.poll(
                r##"document.querySelector("#hydrated")?.textContent === "hydrated""##,
                Duration::from_secs(30),
            )
            .await,
            "the page did not hydrate: {:?}\n{}",
            page.errors(),
            dev.output()
        );
        Some(page)
    } else {
        None
    };
    type Edit = (&'static str, fn(u32) -> String);
    let edits: [Edit; 5] = [
        ("src/lib/data.functions.ts", guarded_fns),
        ("src/routes/__root.tsx", root_route),
        ("src/lib/auth.server.ts", auth_server),
        ("src/lib/session.server.ts", session_server),
        ("src/lib/account.functions.ts", account_fns),
    ];
    for (n, (rel, make)) in edits.iter().enumerate() {
        let n = n as u32 + 1;
        std::fs::write(app.0.join(rel), make(n)).unwrap();
        tokio::time::sleep(Duration::from_secs(4)).await;
        let (status, _) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
        assert_eq!(
            status,
            200,
            "the client entry after editing {rel}\n{}",
            dev.output()
        );
        assert_no_denial(&dev, &format!("after editing {rel}"));
    }
    if let Some(page) = page {
        page.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_routed_app_rebuilds_without_denying_handler_only_server_imports() {
    file_routed_rebuilds("plain", &[], false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_routed_page_stays_hot_without_denying_handler_only_server_imports() {
    file_routed_rebuilds("hot", &[], true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_routed_page_behind_a_granular_gate_rebuilds_without_denials() {
    file_routed_rebuilds(
        "gate",
        &[("OJ_HMR_GATE", "1"), ("OJ_HMR_FULL_RELOAD", "false")],
        true,
    )
    .await;
}

/// Server functions declared in the shapes Start's compiler accepts beyond
/// `export const name = createServerFn()`: a type-annotated `const` through
/// a renamed import, a `let` through a namespace import, a chain through a
/// variable holding the factory, and a chain through a builder another module
/// exports. Each handler loads a `*.server.ts` module with `await import()`,
/// so a handler left in the client is denied there.
const SHAPED_FNS: &str = r#"import { createServerFn as serverFn } from "@tanstack/react-start";
import * as start from "@tanstack/react-start";
import { shared } from "./shared.functions";

type Plan = () => Promise<string>;

export const plan: Plan = serverFn({ method: "POST" }).handler(async () => {
  const { gate } = await import("./ai-gate.server");
  return `plan-handler:${gate()}`;
});

export let audit = start.createServerFn({ method: "POST" }).handler(async () => {
  const { gate } = await import("./ai-gate.server");
  return `audit-handler:${gate()}`;
});

const base = serverFn({ method: "POST" });
export const summarize = base.handler(async () => {
  const { gate } = await import("./ai-gate.server");
  return `summarize-handler:${gate()}`;
});

export const digest = shared.handler(async () => {
  const { gate } = await import("./ai-gate.server");
  return `digest-handler:${gate()}`;
});
"#;

/// A builder another module exports: Start's compiler resolves `shared`
/// through the import to this declaration. No handler here, so this module
/// declares no server function of its own.
const SHARED_BUILDER: &str = r#"import { createServerFn } from "@tanstack/react-start";

export const shared = createServerFn({ method: "POST" });
"#;

const SHAPED_NAMES: [&str; 4] = ["plan", "audit", "summarize", "digest"];

/// The server-only module the handlers load, importing the server entry.
const GATE_SERVER: &str = r#"import { getRequestHeader } from "@tanstack/react-start/server";

export const gate = () => getRequestHeader("x-gate") ?? "ai-gate-secret";
"#;

fn shaped_fn_files() -> [(&'static str, String); 4] {
    [
        ("src/lib/ai-gate.server.ts", GATE_SERVER.to_string()),
        ("src/lib/shared.functions.ts", SHARED_BUILDER.to_string()),
        ("src/lib/plan.functions.ts", SHAPED_FNS.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { plan, audit, summarize, digest } from \"../lib/plan.functions\";",
                r#"const [result, setResult] = useState("");
  useEffect(() => {
    Promise.all([plan(), audit(), summarize(), digest()]).then(
      (r) => setResult(r.join("|")),
      (e) => setResult("error " + String(e)),
    );
  }, []);
  const extra = <p id="secret">{result}</p>;"#,
            ),
        ),
    ]
}

#[test]
fn server_fns_declared_in_other_shapes_keep_their_handlers_out_of_the_client() {
    let Some(app) = app_with("sf-shapes", &shaped_fn_files(), None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(ok, "the build failed:\n{text}");
    assert!(!text.contains("[import-protection]"), "{text}");
    assert!(
        !client_has(&app.0, "ai-gate-secret"),
        "the client holds the server module"
    );
    for name in SHAPED_NAMES {
        assert!(
            !client_has(&app.0, &format!("{name}-handler:")),
            "the client holds the handler of {name}"
        );
        assert!(
            client_has(
                &app.0,
                &oj_compiler::server_fns::server_fn_id("src/lib/plan.functions.ts", name)
            ),
            "the client does not call {name} by its id"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_a_page_calling_server_fns_declared_in_other_shapes() {
    let Some(app) = app_with("sf-shapes-dev", &shaped_fn_files(), None) else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    let (status, _) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    assert_eq!(status, 200, "the client entry\n{}", dev.output());
    assert!(
        !dev.output().contains("[import-protection]"),
        "import protection flagged a server-only import\n{}",
        dev.output()
    );
    // The server side registered each one under its id, with its handler.
    for name in SHAPED_NAMES {
        let id = oj_compiler::server_fns::server_fn_id("src/lib/plan.functions.ts", name);
        let (status, body) = dev.call(&id);
        assert!(
            status == 200 && body.contains(&format!("{name}-handler:ai-gate-secret")),
            "{name} answered {status} {body:?}\n{}",
            dev.output()
        );
    }
    if browser::skip() {
        return;
    }
    let page = Page::open(&dev.url("/about")).await;
    let hydrated = page
        .poll(
            r##"document.querySelector("#hydrated")?.textContent === "hydrated""##,
            Duration::from_secs(30),
        )
        .await;
    let answered = page
        .poll(
            r##"document.querySelector("#secret")?.textContent === "plan-handler:ai-gate-secret|audit-handler:ai-gate-secret|summarize-handler:ai-gate-secret|digest-handler:ai-gate-secret""##,
            Duration::from_secs(30),
        )
        .await;
    let (console, errors) = (page.console(), page.errors());
    let result: Option<String> = page
        .eval("document.querySelector('#secret')?.textContent ?? null")
        .await;
    page.close().await;
    assert!(
        hydrated,
        "the page did not hydrate: {errors:?} {console:?}\n{}",
        dev.output()
    );
    assert!(
        answered,
        "the page's calls answered {result:?}: {errors:?} {console:?}\n{}",
        dev.output()
    );
    assert!(
        !console.iter().any(|c| c.contains("[import-protection]")),
        "import protection flagged a server-only import: {console:?}"
    );
}

/// A request middleware (`createMiddleware()` with no options) whose server
/// half loads its server-only module with `await import()`, declared in a
/// `*.functions.ts` module beside a server function and listed by the app's
/// `createStart` (src/start.ts). Start's handleCreateMiddleware strips the
/// `.server(..)` link on the client, and the dynamic import with it.
const MONITOR_SERVER: &str = r#"import { getRequestHeader } from "@tanstack/react-start/server";

export const record = () => getRequestHeader("x-who") ?? "middleware-dynamic-secret";
"#;

const MONITOR_FNS: &str = r#"import { createMiddleware, createServerFn } from "@tanstack/react-start";

export const monitored = createMiddleware().server(async ({ next }) => {
  const { record } = await import("./monitor.server");
  record();
  return next();
});

export const ping = createServerFn({ method: "POST" }).handler(async () => "pong");
"#;

const START_ENTRY: &str = r#"import { createStart } from "@tanstack/react-start";
import { monitored } from "./lib/monitor.functions";

export const startInstance = createStart(() => ({
  requestMiddleware: [monitored],
}));
"#;

fn middleware_dynamic_files() -> [(&'static str, String); 4] {
    [
        ("src/lib/monitor.server.ts", MONITOR_SERVER.to_string()),
        ("src/lib/monitor.functions.ts", MONITOR_FNS.to_string()),
        ("src/start.ts", START_ENTRY.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { ping } from \"../lib/monitor.functions\";",
                "const extra = <button onClick={() => ping()}>ping</button>;",
            ),
        ),
    ]
}

/// A server function's handler calling a plain module (`anthropic.ts`) that
/// loads a server-only module with `await import()` inside a function body.
/// Only the handler uses the plain module, so Start's dead-code pass drops
/// its import on the client with the handler.
const AI_GATE_SERVER: &str = r#"import { getRequestHeader } from "@tanstack/react-start/server";

export const gate = () => getRequestHeader("x-gate") ?? "ai-gate-secret";
"#;

const ANTHROPIC_DYNAMIC: &str = r#"export async function askModel(question: string) {
  const { gate } = await import("./ai-gate.server");
  return `${gate()}:${question}`;
}
"#;

const PLAN_FNS: &str = r#"import { createServerFn } from "@tanstack/react-start";
import { askModel } from "./anthropic";

export const plan = createServerFn({ method: "POST" }).handler(async () => askModel("plan"));
"#;

/// The same, the other way round: the handler loads the plain module with
/// `await import()`, and that module imports the server-only one statically.
const ANTHROPIC_STATIC: &str = r#"import { gate } from "./ai-gate.server";

export async function askModel(question: string) {
  return `${gate()}:${question}`;
}
"#;

const PLAN_FNS_DYNAMIC: &str = r#"import { createServerFn } from "@tanstack/react-start";

export const plan = createServerFn({ method: "POST" }).handler(async () => {
  const { askModel } = await import("./anthropic");
  return askModel("plan");
});
"#;

fn plan_files(anthropic: &str, fns: &str) -> [(&'static str, String); 4] {
    [
        ("src/lib/ai-gate.server.ts", AI_GATE_SERVER.to_string()),
        ("src/lib/anthropic.ts", anthropic.to_string()),
        ("src/lib/plan.functions.ts", fns.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { plan } from \"../lib/plan.functions\";",
                "const extra = <button onClick={() => plan()}>plan</button>;",
            ),
        ),
    ]
}

/// `oj build` of the fixture with `files`: it passes, import protection says
/// nothing, and no client asset holds `secret`.
fn assert_builds_without_the_server_module(name: &str, files: &[(&str, String)], secret: &str) {
    let Some(app) = app_with(name, files, None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(ok, "the build failed:\n{text}");
    assert!(!text.contains("[import-protection]"), "{text}");
    assert!(
        !client_has(&app.0, secret),
        "the client holds the server module"
    );
}

/// `oj dev` of the fixture with `files`: the client entry bundles and import
/// protection says nothing; with Chrome, the page hydrates too.
async fn assert_dev_is_clean(name: &str, files: &[(&str, String)]) {
    let Some(app) = app_with(name, files, None) else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    let (status, _) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    assert_eq!(status, 200, "the client entry\n{}", dev.output());
    assert!(
        !dev.output().contains("[import-protection]"),
        "import protection flagged a server-only import\n{}",
        dev.output()
    );
    if browser::skip() {
        return;
    }
    let (hydrated, _, console, errors) = visit(&dev).await;
    assert!(
        hydrated,
        "the page did not hydrate: {errors:?} {console:?}\n{}",
        dev.output()
    );
    assert!(
        !console.iter().any(|c| c.contains("[import-protection]")),
        "import protection flagged a server-only import: {console:?}"
    );
}

#[test]
fn a_server_module_a_middleware_imports_dynamically_builds() {
    assert_builds_without_the_server_module(
        "ip-mw-dynamic",
        &middleware_dynamic_files(),
        "middleware-dynamic-secret",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_a_page_whose_middleware_imports_a_server_module_dynamically() {
    assert_dev_is_clean("ip-mw-dynamic-dev", &middleware_dynamic_files()).await;
}

#[test]
fn a_plain_module_only_a_handler_uses_takes_its_dynamic_server_import_out_of_the_client() {
    assert_builds_without_the_server_module(
        "ip-plain-dynamic",
        &plan_files(ANTHROPIC_DYNAMIC, PLAN_FNS),
        "ai-gate-secret",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_a_page_whose_handler_calls_a_plain_module_with_a_dynamic_server_import() {
    assert_dev_is_clean(
        "ip-plain-dynamic-dev",
        &plan_files(ANTHROPIC_DYNAMIC, PLAN_FNS),
    )
    .await;
}

#[test]
fn a_plain_module_a_handler_imports_dynamically_takes_its_server_import_out_of_the_client() {
    assert_builds_without_the_server_module(
        "ip-dynamic-plain",
        &plan_files(ANTHROPIC_STATIC, PLAN_FNS_DYNAMIC),
        "ai-gate-secret",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_a_page_whose_handler_imports_a_plain_module_dynamically() {
    assert_dev_is_clean(
        "ip-dynamic-plain-dev",
        &plan_files(ANTHROPIC_STATIC, PLAN_FNS_DYNAMIC),
    )
    .await;
}

/// A plain module the page itself uses, loading a server-only module with
/// `await import()` inside a function the page calls on a click: client code
/// that really does import the denied module. Vite's dev server mocks the
/// import (the plugin's `behavior.dev`, "mock") and the page hydrates; the
/// build denies it.
const LIVE_DYNAMIC: &str = r#"export async function askModel(question: string) {
  const { gate } = await import("./ai-gate.server");
  return `${gate()}:${question}`;
}
"#;

fn live_dynamic_files() -> [(&'static str, String); 3] {
    [
        ("src/lib/ai-gate.server.ts", AI_GATE_SERVER.to_string()),
        ("src/lib/anthropic.ts", LIVE_DYNAMIC.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { askModel } from \"../lib/anthropic\";",
                "const extra = <button onClick={() => askModel(\"q\")}>ask</button>;",
            ),
        ),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_mocks_a_dynamic_server_import_the_page_itself_makes() {
    let Some(app) = app_with("ip-live-dynamic-dev", &live_dynamic_files(), None) else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    let (status, _) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    assert_eq!(status, 200, "the client entry\n{}", dev.output());
    if browser::skip() {
        return;
    }
    let (hydrated, _, console, errors) = visit(&dev).await;
    assert!(
        hydrated,
        "the page did not hydrate: {errors:?} {console:?}\n{}",
        dev.output()
    );
}

#[test]
fn a_dynamic_server_import_the_page_itself_makes_fails_the_build() {
    let Some(app) = app_with("ip-live-dynamic", &live_dynamic_files(), None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(!ok, "the build succeeded:\n{text}");
    assert_denied(
        &text,
        &[
            "[import-protection] Import denied in client environment",
            "Denied by file pattern: **/*.server.*",
        ],
    );
}

/// The plain module's type imported without the `type` keyword and used in
/// a type position the client keeps (`export type Plans = Plan[]`): TypeScript
/// elides an import only types use, so the client never imports the module.
const ANTHROPIC_TYPED: &str = r#"export interface Plan {
  steps: string[];
}

export async function askModel(question: string): Promise<Plan> {
  const { gate } = await import("./ai-gate.server");
  return { steps: [gate(), question] };
}
"#;

const PLAN_FNS_TYPED: &str = r#"import { createServerFn } from "@tanstack/react-start";
import { askModel, Plan } from "./anthropic";

export type Plans = Plan[];

export const plan = createServerFn({ method: "POST" }).handler(async (): Promise<Plan> => askModel("plan"));
"#;

#[test]
fn a_type_imported_from_a_plain_module_without_the_type_keyword_builds() {
    assert_builds_without_the_server_module(
        "ip-typed-import",
        &plan_files(ANTHROPIC_TYPED, PLAN_FNS_TYPED),
        "ai-gate-secret",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_a_page_whose_functions_module_imports_a_type_without_the_keyword() {
    assert_dev_is_clean(
        "ip-typed-import-dev",
        &plan_files(ANTHROPIC_TYPED, PLAN_FNS_TYPED),
    )
    .await;
}

/// Waits until the output after `mark` names `file` (a rebuild or a hot
/// update for it), then a little longer for it to settle.
async fn settled_after_edit(dev: &Server, file: &str, mark: usize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !dev.output()[mark..].contains(file) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
}

/// The functions module edited while its page is open: the update the page
/// gets compiles the module as the first bundle did, so its handler's import
/// stays out of the client.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_to_a_functions_module_with_a_page_open_keeps_its_handler_import_out() {
    let Some(app) = app_with(
        "ip-fns-edit",
        &plan_files(ANTHROPIC_DYNAMIC, PLAN_FNS),
        None,
    ) else {
        return;
    };
    if browser::skip() {
        return;
    }
    let dev = Server::oj_dev(&app.0);
    let page = Page::open(&dev.url("/about")).await;
    let hydrated = page
        .poll(
            r##"document.querySelector("#hydrated")?.textContent === "hydrated""##,
            Duration::from_secs(30),
        )
        .await;
    assert!(
        hydrated,
        "the page did not hydrate: {:?}\n{}",
        page.errors(),
        dev.output()
    );
    let mark = dev.output().len();
    std::fs::write(
        app.0.join("src/lib/plan.functions.ts"),
        format!("// edited\n{PLAN_FNS}"),
    )
    .unwrap();
    settled_after_edit(&dev, "plan.functions.ts", mark).await;
    let (console, errors) = (page.console(), page.errors());
    page.close().await;
    let after = dev.output()[mark..].to_string();
    assert!(
        !after.contains("[import-protection]"),
        "import protection flagged the edited module's handler import\n{after}"
    );
    assert!(
        !console.iter().any(|c| c.contains("[import-protection]")),
        "the page saw an import-protection mock after the edit: {console:?} {errors:?}"
    );
    let (status, _) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    assert_eq!(
        status,
        200,
        "the client entry after the edit\n{}",
        dev.output()
    );
}

/// Middlewares made from the app's Start instance, whose `createMiddleware`
/// is `createStart`'s typed one: a request middleware in src/start.ts itself,
/// and a function middleware in a `*.functions.ts` module importing the
/// instance, each loading its server-only module with `await import()` in
/// its server half. Start's compiler resolves `startInstance.createMiddleware()`
/// through the binding to `createStart` and strips `.server(..)` on the
/// client like the factory's.
const START_WITH_INSTANCE_MIDDLEWARE: &str = r#"import { createStart } from "@tanstack/react-start";

export const startInstance = createStart(() => ({
  requestMiddleware: [logged],
}));

const logged = startInstance.createMiddleware().server(async ({ next }) => {
  const { record } = await import("./lib/monitor.server");
  record();
  return next();
});
"#;

const INSTANCE_MW_FNS: &str = r#"import { createServerFn } from "@tanstack/react-start";
import { startInstance } from "../start";

export const monitored = startInstance.createMiddleware({ type: "function" }).server(async ({ next }) => {
  const { record } = await import("./monitor.server");
  record();
  return next();
});

export const ping = createServerFn({ method: "POST" }).middleware([monitored]).handler(async () => "pong");
"#;

fn instance_middleware_files() -> [(&'static str, String); 4] {
    [
        ("src/lib/monitor.server.ts", MONITOR_SERVER.to_string()),
        ("src/lib/monitor.functions.ts", INSTANCE_MW_FNS.to_string()),
        ("src/start.ts", START_WITH_INSTANCE_MIDDLEWARE.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { ping } from \"../lib/monitor.functions\";",
                "const extra = <button onClick={() => ping()}>ping</button>;",
            ),
        ),
    ]
}

#[test]
fn a_middleware_from_the_start_instance_keeps_its_server_half_out_of_the_client() {
    assert_builds_without_the_server_module(
        "ip-instance-mw",
        &instance_middleware_files(),
        "middleware-dynamic-secret",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_a_page_whose_middleware_comes_from_the_start_instance() {
    assert_dev_is_clean("ip-instance-mw-dev", &instance_middleware_files()).await;
}

/// The same middlewares as a formatter and TypeScript leave them: the chain
/// broken before `.createMiddleware` (Prettier's layout for a long chain),
/// the instance kept in a variable, `createStart` re-exported by a module of
/// the app and its call under `satisfies`. Start's compiler resolves all of
/// them (`unwrapExpression`, `resolveBindingKind`, `findExportInModule`).
const START_KIT: &str = r#"export { createStart } from "@tanstack/react-start";
"#;

const START_WITH_FORMATTED_INSTANCE: &str = r#"import { createStart } from "./lib/kit";

export const startInstance = createStart(() => ({
  requestMiddleware: [logged],
})) satisfies object;

const logged = startInstance
  .createMiddleware()
  .server(async ({ next }) => {
    const { record } = await import("./lib/monitor.server");
    record();
    return next();
  });
"#;

const FORMATTED_INSTANCE_MW_FNS: &str = r#"import { createServerFn } from "@tanstack/react-start";
import { startInstance } from "../start";

const instance = startInstance;

export const monitored = instance!
  .createMiddleware({ type: "function" })
  .server(async ({ next }) => {
    const { record } = await import("./monitor.server");
    record();
    return next();
  });

export const ping = createServerFn({ method: "POST" }).middleware([monitored]).handler(async () => "pong");
"#;

#[test]
fn a_formatted_middleware_chain_on_the_start_instance_keeps_its_server_half_out_of_the_client() {
    let mut files = instance_middleware_files().to_vec();
    files[1].1 = FORMATTED_INSTANCE_MW_FNS.to_string();
    files[2].1 = START_WITH_FORMATTED_INSTANCE.to_string();
    files.push(("src/lib/kit.ts", START_KIT.to_string()));
    assert_builds_without_the_server_module(
        "ip-instance-mw-formatted",
        &files,
        "middleware-dynamic-secret",
    );
}

/// A `createStart` of the app's own is no Start instance, whatever else its
/// module imports: here TanStack's `createMiddleware`, re-exported by a
/// module of the app, beside it. Start's compiler resolves the binding to
/// the app's function (`resolveKnownImportKind` matches by the resolved
/// binding's identity), so the chain is left alone and its `.server(..)`
/// argument reaches the client.
const OWN_START: &str = r#"export const createStart = () => ({
  createMiddleware: () => ({ server: (run: () => string) => ({ run }) }),
});
"#;

const OWN_KIT: &str = r#"export { createMiddleware } from "@tanstack/react-start";
"#;

const OWN_INSTANCE: &str = r#"import { createStart } from "./own-start";
import { createMiddleware } from "./own-kit";

export const plain = createMiddleware();
export const startInstance = createStart();
"#;

const OWN_USER: &str = r#"import { startInstance } from "./own-instance";

export const own = startInstance.createMiddleware().server(() => "own-server-half-kept");
"#;

#[test]
fn a_create_start_of_the_apps_own_makes_no_start_instance() {
    let files = [
        ("src/lib/own-start.ts", OWN_START.to_string()),
        ("src/lib/own-kit.ts", OWN_KIT.to_string()),
        ("src/lib/own-instance.ts", OWN_INSTANCE.to_string()),
        ("src/lib/own.ts", OWN_USER.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { own } from \"../lib/own\";",
                "const extra = <p id=\"own\">{own.run()}</p>;",
            ),
        ),
    ];
    let Some(app) = app_with("ip-own-create-start", &files, None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(ok, "the build failed:\n{text}");
    assert!(
        client_has(&app.0, "own-server-half-kept"),
        "the chain on the app's own object lost its .server(..) link"
    );
}

/// A builder (`createServerFn().middleware([..])`, the shared "authed"
/// function of an app) exported by one module and finished with `.handler(..)`
/// in another, the import spelled as apps spell it: through the tsconfig
/// `paths` alias (`@app/lib/authed`), through the package.json `imports` map
/// (`#lib/authed`), and as the module's default export. Start's compiler
/// resolves each import with Vite's `this.resolve` and reads the module's
/// exports, `default` included (`resolveImportKind`, `findExportInModule`),
/// so the handler, and the `*.server.*` module only it uses, leave the
/// client. A namespace import of the aliased module names what it exports,
/// the factory it re-exports included (`kit.make(..)`, the compiler's
/// `resolveCalleeKind`). The builder module is one file and the fixture's
/// aliases both point at `src/lib`.
const AUTHED_BUILDER: &str = r#"import { createServerFn } from "@tanstack/react-start";

export { createServerFn as make } from "@tanstack/react-start";
export const authedFn = createServerFn({ method: "POST" });
export default authedFn;
"#;

const ALIASED_FNS: &str = r##"import { authedFn } from "@app/lib/authed";
import viaImports from "#lib/authed";
import * as kit from "@app/lib/authed";
import { check } from "./auth.server";

export const viaPaths = authedFn.handler(async () => `via-paths:${check()}`);
export const viaDefault = viaImports.handler(async () => `via-default:${check()}`);
export const viaKit = kit.make({ method: "POST" }).handler(async () => `via-kit:${check()}`);
export const viaMember = kit.authedFn.handler(async () => `via-member:${check()}`);
"##;

const AUTH_SERVER: &str = r#"import { getRequestHeader } from "@tanstack/react-start/server";

export const check = () => getRequestHeader("x-user") ?? "auth-server-secret";
"#;

/// Each function and the text only its handler holds.
const ALIASED_NAMES: [(&str, &str); 4] = [
    ("viaPaths", "via-paths:"),
    ("viaDefault", "via-default:"),
    ("viaKit", "via-kit:"),
    ("viaMember", "via-member:"),
];

fn aliased_builder_files() -> [(&'static str, String); 4] {
    [
        ("src/lib/auth.server.ts", AUTH_SERVER.to_string()),
        ("src/lib/authed.ts", AUTHED_BUILDER.to_string()),
        ("src/lib/aliased.functions.ts", ALIASED_FNS.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { viaPaths, viaDefault, viaKit, viaMember } from \"../lib/aliased.functions\";",
                r#"const [result, setResult] = useState("");
  useEffect(() => {
    Promise.all([viaPaths(), viaDefault(), viaKit(), viaMember()]).then(
      (r) => setResult(r.join("|")),
      (e) => setResult("error " + String(e)),
    );
  }, []);
  const extra = <p id="secret">{result}</p>;"#,
            ),
        ),
    ]
}

#[test]
fn a_builder_imported_through_an_alias_or_as_default_keeps_its_handler_out_of_the_client() {
    let Some(app) = app_with("sf-aliased-builder", &aliased_builder_files(), None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(ok, "the build failed:\n{text}");
    assert!(!text.contains("[import-protection]"), "{text}");
    assert!(
        !client_has(&app.0, "auth-server-secret"),
        "the client holds the server module"
    );
    for (name, handler_text) in ALIASED_NAMES {
        assert!(
            !client_has(&app.0, handler_text),
            "the client holds the handler of {name}"
        );
        assert!(
            client_has(
                &app.0,
                &oj_compiler::server_fns::server_fn_id("src/lib/aliased.functions.ts", name)
            ),
            "the client does not call {name} by its id"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_a_page_calling_server_fns_built_on_an_aliased_or_default_builder() {
    let Some(app) = app_with("sf-aliased-builder-dev", &aliased_builder_files(), None) else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    let (status, _) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    assert_eq!(status, 200, "the client entry\n{}", dev.output());
    assert!(
        !dev.output().contains("[import-protection]"),
        "import protection flagged a server-only import\n{}",
        dev.output()
    );
    // The server side registered each one under its id, with its handler.
    for (name, handler_text) in ALIASED_NAMES {
        let id = oj_compiler::server_fns::server_fn_id("src/lib/aliased.functions.ts", name);
        let (status, body) = dev.call(&id);
        assert!(
            status == 200 && body.contains(&format!("{handler_text}auth-server-secret")),
            "{name} answered {status} {body:?}\n{}",
            dev.output()
        );
    }
    if browser::skip() {
        return;
    }
    let page = Page::open(&dev.url("/about")).await;
    let hydrated = page
        .poll(
            r##"document.querySelector("#hydrated")?.textContent === "hydrated""##,
            Duration::from_secs(30),
        )
        .await;
    let answered = page
        .poll(
            r##"document.querySelector("#secret")?.textContent === "via-paths:auth-server-secret|via-default:auth-server-secret|via-kit:auth-server-secret|via-member:auth-server-secret""##,
            Duration::from_secs(30),
        )
        .await;
    let (console, errors) = (page.console(), page.errors());
    let result: Option<String> = page
        .eval("document.querySelector('#secret')?.textContent ?? null")
        .await;
    page.close().await;
    assert!(
        hydrated,
        "the page did not hydrate: {errors:?} {console:?}\n{}",
        dev.output()
    );
    assert!(
        answered,
        "the page's calls answered {result:?}: {errors:?} {console:?}\n{}",
        dev.output()
    );
    assert!(
        !console.iter().any(|c| c.contains("[import-protection]")),
        "import protection flagged a server-only import: {console:?}"
    );
}

/// A builder's module that is no source file under `src/` (a `.js` file of a
/// `shared/` directory), edited while `oj dev` runs. Start's compiler, on a
/// hot update, forgets the changed module and invalidates the modules
/// importing it (`hotUpdate` in start-compiler-plugin), so a `.handler(..)`
/// call in an importer becomes a server function once what it is called on
/// becomes a builder, and stops being one when it no longer is. Under oj the
/// server-fn resolver is regenerated for that edit, and the server's copy of
/// the importer compiled again: the function's id answers after the edit,
/// with no restart.
const LATE_FNS: &str = r#"import { gate } from "../../shared/gate";

export const late = gate.handler(async () => "late-answer");
"#;

const GATE_PLAIN: &str = "export const gate = { handler: (fn) => fn };\n";

const GATE_BUILDER: &str = r#"import { createServerFn } from "@tanstack/react-start";

export const gate = createServerFn({ method: "POST" });
"#;

#[tokio::test(flavor = "multi_thread")]
async fn dev_follows_an_edit_to_a_builder_module_outside_src() {
    let files = [
        ("shared/gate.js", GATE_PLAIN.to_string()),
        ("src/lib/late.functions.ts", LATE_FNS.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { late } from \"../lib/late.functions\";",
                r#"const [result, setResult] = useState("");
  useEffect(() => {
    Promise.resolve(late()).then(setResult, (e) => setResult("error " + String(e)));
  }, []);
  const extra = <p id="secret">{result}</p>;"#,
            ),
        ),
    ];
    let Some(app) = app_with("sf-late-builder-dev", &files, None) else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    let (status, _) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    assert_eq!(status, 200, "the client entry\n{}", dev.output());
    let id = oj_compiler::server_fns::server_fn_id("src/lib/late.functions.ts", "late");
    let (status, body) = dev.call(&id);
    assert_ne!(
        status,
        200,
        "no server function yet, answered {body:?}\n{}",
        dev.output()
    );

    let answers = |want: bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let (status, body) = dev.call(&id);
            let is = status == 200 && body.contains("late-answer");
            if is == want || std::time::Instant::now() > deadline {
                return (is, status, body);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    };
    std::fs::write(app.0.join("shared/gate.js"), GATE_BUILDER).unwrap();
    let (is, status, body) = answers(true);
    assert!(
        is,
        "after the module exports a builder, answered {status} {body:?}\n{}",
        dev.output()
    );
    std::fs::write(app.0.join("shared/gate.js"), GATE_PLAIN).unwrap();
    let (is, status, body) = answers(false);
    assert!(
        !is,
        "after the module exports no builder, answered {status} {body:?}\n{}",
        dev.output()
    );
}

/// A server function the root route calls from `beforeLoad` or `loader`, the
/// way a country check or a session read sits above every page, declared in
/// a `*.functions.ts` module that imports a `*.server.ts` module at its top
/// level and uses it only inside the handler. The server module reaches
/// `@tanstack/react-start/server` statically or with `await import()` inside
/// a function. Start's compiler drops the handler on the client and, with its
/// dead-code pass, the import only the handler used, so the client never
/// imports the server module and import protection has nothing to deny.
const BLOCKING_STATIC: &str = r#"import { getRequestHeader } from "@tanstack/react-start/server";

export type Country = string;

export const countryOf = async (): Promise<Country> => getRequestHeader("x-country") ?? "blocking-server-secret";

export default countryOf;
"#;

const BLOCKING_DYNAMIC: &str = r#"export type Country = string;

export async function countryOf(): Promise<Country> {
  const { getRequestHeader } = await import("@tanstack/react-start/server");
  return getRequestHeader("x-country") ?? "blocking-server-secret";
}

export default countryOf;
"#;

/// The functions module in the shapes an app writes it: a named import used
/// in the handler; the same with a plain helper the page renders with (so
/// the module stays in the client graph on its own account); a namespace
/// import; a default import; a type imported beside the value and used in an
/// exported type; the handler as a module-level function passed by name; and
/// a module-level helper loading the server module with `await import()`.
const COUNTRY_FNS: &str = r#"import { createServerFn } from "@tanstack/react-start";
import { countryOf } from "./blocking.server";

export const checkCountry = createServerFn({ method: "GET" }).handler(async () => {
  return { country: await countryOf() };
});
"#;

const COUNTRY_FNS_HELPER: &str = r#"import { createServerFn } from "@tanstack/react-start";
import { countryOf } from "./blocking.server";

export const checkCountry = createServerFn({ method: "GET" }).handler(async () => {
  return { country: await countryOf() };
});

export const countryLabel = (country: string) => `country:${country}`;
"#;

const COUNTRY_FNS_NAMESPACE: &str = r#"import { createServerFn } from "@tanstack/react-start";
import * as blocking from "./blocking.server";

export const checkCountry = createServerFn({ method: "GET" }).handler(async () => {
  return { country: await blocking.countryOf() };
});
"#;

const COUNTRY_FNS_DEFAULT: &str = r#"import { createServerFn } from "@tanstack/react-start";
import countryOf from "./blocking.server";

export const checkCountry = createServerFn({ method: "GET" }).handler(async () => {
  return { country: await countryOf() };
});
"#;

const COUNTRY_FNS_TYPED: &str = r#"import { createServerFn } from "@tanstack/react-start";
import { countryOf, Country } from "./blocking.server";

export type CountryCheck = { country: Country };

export const checkCountry = createServerFn({ method: "GET" }).handler(async (): Promise<CountryCheck> => {
  return { country: await countryOf() };
});
"#;

const COUNTRY_FNS_NAMED_HANDLER: &str = r#"import { createServerFn } from "@tanstack/react-start";
import { countryOf } from "./blocking.server";

async function checkCountryHandler() {
  return { country: await countryOf() };
}

export const checkCountry = createServerFn({ method: "GET" }).handler(checkCountryHandler);
"#;

const COUNTRY_FNS_LOADER_HELPER: &str = r#"import { createServerFn } from "@tanstack/react-start";

const loadBlocking = () => import("./blocking.server");

export const checkCountry = createServerFn({ method: "GET" }).handler(async () => {
  const { countryOf } = await loadBlocking();
  return { country: await countryOf() };
});
"#;

/// The fixture's root route calling `checkCountry` from `hook` (`beforeLoad`
/// or `loader`), with the answer rendered above every page. With `typed`,
/// the root is made with `createRootRouteWithContext`.
fn root_calling(hook: &str, typed: bool) -> String {
    let (option, read) = match hook {
        "beforeLoad" => (
            "beforeLoad: async () => ({ country: (await checkCountry()).country }),",
            "rootRoute.useRouteContext().country",
        ),
        "loader" => (
            "loader: async () => checkCountry(),",
            "rootRoute.useLoaderData().country",
        ),
        _ => unreachable!("{hook}"),
    };
    let (factory, call) = if typed {
        (
            "createRootRouteWithContext",
            "createRootRouteWithContext<{ who: string }>()",
        )
    } else {
        ("createRootRoute", "createRootRoute")
    };
    format!(
        r#"import {{ {factory}, HeadContent, Outlet, Scripts }} from "@tanstack/react-router";
import {{ checkCountry }} from "../lib/country.functions";

export const rootRoute = {call}({{
  {option}
  head: () => ({{ meta: [{{ title: "oj start fixture" }}] }}),
  component: RootComponent,
}});

function RootComponent() {{
  const country = {read};
  return (
    <html lang="en">
      <head>
        <HeadContent />
      </head>
      <body>
        <p id="country">{{country}}</p>
        <Outlet />
        <Scripts />
      </body>
    </html>
  );
}}
"#
    )
}

/// The chain's files: `server` as src/lib/blocking.server.ts, `fns` as
/// src/lib/country.functions.ts, the root route calling the server function
/// from `hook`, and the about page, rendering the functions module's helper
/// when `fns` has one.
fn root_server_fn_files(server: &str, fns: &str, hook: &str) -> [(&'static str, String); 4] {
    let about = if fns.contains("countryLabel") {
        about(
            "import { countryLabel } from \"../lib/country.functions\";",
            "const extra = <p id=\"label\">{countryLabel(\"se\")}</p>;",
        )
    } else {
        about("", "const extra = null;")
    };
    let typed = fns.contains("CountryCheck");
    [
        ("src/lib/blocking.server.ts", server.to_string()),
        ("src/lib/country.functions.ts", fns.to_string()),
        ("src/routes/__root.tsx", root_calling(hook, typed)),
        ("src/routes/about.tsx", about),
    ]
}

/// `oj build` of the fixture with `files`: it passes, import protection says
/// nothing, no client asset holds the server module, and the client keeps the
/// functions module's plain helper when it has one.
fn assert_root_server_fn_builds(name: &str, files: &[(&str, String)]) {
    let Some(app) = app_with(name, files, None) else {
        return;
    };
    let (ok, text) = build(&app.0);
    assert!(ok, "the build failed:\n{text}");
    assert!(!text.contains("[import-protection]"), "{text}");
    assert!(
        !client_has(&app.0, "blocking-server-secret"),
        "the client holds the server module"
    );
    if files.iter().any(|(_, body)| body.contains("countryLabel")) {
        assert!(
            client_has(&app.0, "country:"),
            "the client lost the functions module's plain export"
        );
    }
}

/// `oj dev` of the fixture with `files`, import protection set to error (so
/// a surviving import fails the bundle instead of being mocked away): the
/// client entry bundles, the server rendered the root's answer (so the server
/// function ran on the server, its server module included), and with Chrome
/// the page hydrates showing it.
async fn assert_root_server_fn_dev_is_clean(name: &str, files: &[(&str, String)]) {
    let Some(app) = app_with(
        name,
        files,
        Some("importProtection: { behavior: \"error\" }"),
    ) else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    let (status, _) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    assert_eq!(status, 200, "the client entry\n{}", dev.output());
    assert_no_denial(&dev, "the first bundle");
    let (status, html) = dev.request("GET", "/about", &[]);
    assert!(
        status == 200 && html.contains("blocking-server-secret"),
        "the server render lacks the root's answer ({status}):\n{html}\n{}",
        dev.output()
    );
    if browser::skip() {
        return;
    }
    let page = Page::open(&dev.url("/about")).await;
    let hydrated = page
        .poll(
            r##"document.querySelector("#hydrated")?.textContent === "hydrated""##,
            Duration::from_secs(30),
        )
        .await;
    let country: Option<String> = page
        .eval("document.querySelector('#country')?.textContent ?? null")
        .await;
    let label: Option<String> = page
        .eval("document.querySelector('#label')?.textContent ?? null")
        .await;
    let (console, errors) = (page.console(), page.errors());
    page.close().await;
    assert!(
        hydrated,
        "the page did not hydrate: {errors:?} {console:?}\n{}",
        dev.output()
    );
    assert_eq!(
        country.as_deref(),
        Some("blocking-server-secret"),
        "the hydrated page lost the root's answer: {errors:?} {console:?}"
    );
    if files.iter().any(|(_, body)| body.contains("countryLabel")) {
        assert_eq!(
            label.as_deref(),
            Some("country:se"),
            "the hydrated page lost the functions module's plain export: {errors:?}"
        );
    }
    assert!(
        !console.iter().any(|c| c.contains("[import-protection]")),
        "import protection flagged a handler-only server import: {console:?}"
    );
}

#[test]
fn a_root_before_load_server_fn_over_a_static_server_import_builds() {
    assert_root_server_fn_builds(
        "ip-root-static",
        &root_server_fn_files(BLOCKING_STATIC, COUNTRY_FNS, "beforeLoad"),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_a_root_before_load_server_fn_over_a_static_server_import() {
    assert_root_server_fn_dev_is_clean(
        "ip-root-static-dev",
        &root_server_fn_files(BLOCKING_STATIC, COUNTRY_FNS, "beforeLoad"),
    )
    .await;
}

#[test]
fn a_root_loader_server_fn_over_a_dynamic_server_import_builds() {
    assert_root_server_fn_builds(
        "ip-root-dynamic",
        &root_server_fn_files(BLOCKING_DYNAMIC, COUNTRY_FNS, "loader"),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_a_root_loader_server_fn_over_a_dynamic_server_import() {
    assert_root_server_fn_dev_is_clean(
        "ip-root-dynamic-dev",
        &root_server_fn_files(BLOCKING_DYNAMIC, COUNTRY_FNS, "loader"),
    )
    .await;
}

#[test]
fn a_functions_module_the_page_also_uses_keeps_its_handler_only_server_import_out() {
    assert_root_server_fn_builds(
        "ip-root-helper",
        &root_server_fn_files(BLOCKING_STATIC, COUNTRY_FNS_HELPER, "beforeLoad"),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_a_page_using_a_functions_module_with_a_handler_only_server_import() {
    assert_root_server_fn_dev_is_clean(
        "ip-root-helper-dev",
        &root_server_fn_files(BLOCKING_DYNAMIC, COUNTRY_FNS_HELPER, "loader"),
    )
    .await;
}

/// The other shapes of the functions module above, by name: each reaches the
/// server module through a binding Start's dead-code pass drops with the
/// handler (a namespace or default import, a value imported beside a type,
/// a module-level handler or loader only the handler used).
const OTHER_FNS_SHAPES: [(&str, &str); 5] = [
    ("namespace", COUNTRY_FNS_NAMESPACE),
    ("default", COUNTRY_FNS_DEFAULT),
    ("typed", COUNTRY_FNS_TYPED),
    ("named-handler", COUNTRY_FNS_NAMED_HANDLER),
    ("loader-helper", COUNTRY_FNS_LOADER_HELPER),
];

#[test]
fn every_shape_of_the_functions_module_keeps_its_handler_only_server_import_out_of_the_build() {
    for (shape, fns) in OTHER_FNS_SHAPES {
        assert_root_server_fn_builds(
            &format!("ip-root-{shape}"),
            &root_server_fn_files(BLOCKING_STATIC, fns, "beforeLoad"),
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_hydrates_every_shape_of_the_functions_module_with_a_handler_only_server_import() {
    for (shape, fns) in OTHER_FNS_SHAPES {
        assert_root_server_fn_dev_is_clean(
            &format!("ip-root-{shape}-dev"),
            &root_server_fn_files(BLOCKING_DYNAMIC, fns, "loader"),
        )
        .await;
    }
}

/// `importProtection.behavior: "error"`: a dev server oj checks the imports
/// of itself (`oj_server::import_protection`), with Start's plugin left out
/// of the plugin host.
const ERRORS: &str = "importProtection: { behavior: \"error\" }";

/// `importProtection.behavior: "mock"` (Start's default), checked by oj the
/// same way: a violation is warned about once and the import resolves to the
/// mock.
const MOCKS: &str = "importProtection: { behavior: \"mock\" }";

/// Start's import protection among the plugins the plugin host lists: the
/// name after the list's separator, not the `[plugin:…]` tag of a violation
/// message, which the stand-in prints as the package does.
const STARTS_PLUGIN: &str = " tanstack-start-core:import-protection";

/// The same behavior with an `onViolation` callback, which only Start's own
/// plugin can call: the plugin host runs it. The callback denies nothing.
const HOSTED: &str = "importProtection: { behavior: \"error\", onViolation: () => {} }";

fn server_only_use() -> [(&'static str, String); 2] {
    [
        ("src/server/secret.server.ts", SECRET.to_string()),
        (
            "src/routes/about.tsx",
            about(
                "import { secret } from \"../server/secret.server\";",
                USES_SECRET,
            ),
        ),
    ]
}

/// What a violation in `output` names: Start's message without its
/// locations (the hosted plugin maps them through a line map, column 1).
fn violation(output: &str) -> Vec<String> {
    let from = output
        .find("[import-protection] Import denied")
        .unwrap_or_else(|| panic!("no violation in:\n{output}"));
    output[from..]
        .lines()
        .map(str::trim)
        .take_while(|line| !line.starts_with("Code:"))
        .filter(|line| !line.is_empty() && !line.starts_with("Importer:"))
        .map(|line| {
            // A trace step: `1. src/a.tsx:3:27 (entry) (import "./b")`.
            match line.split_once(' ') {
                Some((n, rest)) if n.ends_with('.') && n.len() <= 3 => {
                    let (file, tail) = rest.split_once(' ').unwrap_or((rest, ""));
                    let file = file.split(':').next().unwrap_or(file);
                    format!("{n} {file} {tail}")
                }
                _ => line.to_string(),
            }
        })
        .collect()
}

/// The violation the dev server over `files` logs, natively and hosted.
fn dev_violations(name: &str, files: &[(&str, String)]) -> Option<(String, String)> {
    let said = |name: &str, options: &str| {
        let app = app_with(name, files, Some(options))?;
        let dev = Server::oj_dev(&app.0);
        // The client bundle is the boot's; the page asks for it either way.
        let _ = dev.request("GET", "/about", &[]);
        assert!(
            dev.logs("Suggestions:"),
            "no violation was logged:\n{}",
            dev.output()
        );
        Some(dev.output())
    };
    let native = said(name, ERRORS)?;
    let hosted = said(&format!("{name}-hosted"), HOSTED)?;
    let plugin = STARTS_PLUGIN;
    assert!(
        !native.contains(plugin),
        "the plugin host ran Start's import protection:\n{native}"
    );
    assert!(
        hosted.contains(plugin),
        "the hosted run left Start's import protection out:\n{hosted}"
    );
    Some((native, hosted))
}

#[test]
fn dev_denies_a_server_only_file_itself_as_starts_plugin_does() {
    let Some((native, hosted)) = dev_violations("ip-native-file", &server_only_use()) else {
        return;
    };
    assert_eq!(violation(&native), violation(&hosted), "{native}\n{hosted}");
    assert_denied(
        &native,
        &[
            "[import-protection] Import denied in client environment",
            "Denied by file pattern: **/*.server.*",
            "Import: \"../server/secret.server\"",
            "Resolved: src/server/secret.server.ts",
            "(import \"../server/secret.server\")",
            // The code around the use.
            "{secret()}",
        ],
    );
}

#[test]
fn dev_denies_a_server_only_marked_module_itself_as_starts_plugin_does() {
    let files = [
        (
            "src/lib/secret.ts",
            format!("import \"@tanstack/react-start/server-only\";\n{SECRET}"),
        ),
        (
            "src/routes/about.tsx",
            about("import { secret } from \"../lib/secret\";", USES_SECRET),
        ),
    ];
    let Some((native, hosted)) = dev_violations("ip-native-marker", &files) else {
        return;
    };
    assert_eq!(violation(&native), violation(&hosted), "{native}\n{hosted}");
    assert_denied(
        &native,
        &[
            "Denied by marker: module is restricted to the opposite environment",
            "Import: \"@tanstack/react-start/server-only\"",
        ],
    );
}

#[test]
fn dev_denies_the_start_server_entry_itself_as_starts_plugin_does() {
    let files = [(
        "src/routes/about.tsx",
        about(
            "import { getRequest } from \"@tanstack/react-start/server\";",
            "const extra = <p>{String(getRequest)}</p>;",
        ),
    )];
    let Some((native, hosted)) = dev_violations("ip-native-specifier", &files) else {
        return;
    };
    assert_eq!(violation(&native), violation(&hosted), "{native}\n{hosted}");
    assert_denied(
        &native,
        &["Denied by specifier pattern: @tanstack/react-start/server"],
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_checking_imports_itself_passes_a_handler_only_server_import() {
    let Some(app) = app_with("ip-native-handler", &handler_only_files(), Some(ERRORS)) else {
        return;
    };
    if browser::skip() {
        return;
    }
    let dev = Server::oj_dev(&app.0);
    let (hydrated, _, console, errors) = visit(&dev).await;
    assert!(
        hydrated,
        "the page did not hydrate: {errors:?} {console:?}\n{}",
        dev.output()
    );
    assert!(
        !dev.output()
            .contains(" tanstack-start-core:import-protection"),
        "the plugin host ran Start's import protection:\n{}",
        dev.output()
    );
    assert!(
        !dev.output().contains("[import-protection]"),
        "a handler-only import was flagged:\n{}",
        dev.output()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dev_checking_imports_itself_serves_the_page_once_the_import_is_gone() {
    let clean = about("", "const extra = null;");
    let Some(app) = app_with("ip-native-recover", &server_only_use(), Some(ERRORS)) else {
        return;
    };
    if browser::skip() {
        return;
    }
    let dev = Server::oj_dev(&app.0);
    let _ = dev.request("GET", "/about", &[]);
    assert!(
        dev.logs("Denied by file pattern: **/*.server.*"),
        "the import was not denied:\n{}",
        dev.output()
    );
    assert!(
        !dev.output().contains(STARTS_PLUGIN),
        "the plugin host ran Start's import protection:\n{}",
        dev.output()
    );
    std::fs::write(app.0.join("src/routes/about.tsx"), clean).unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (hydrated, _, _, errors) = visit(&dev).await;
    assert!(
        hydrated,
        "the page did not hydrate once the import was gone: {errors:?}\n{}",
        dev.output()
    );
}

/// The about route rendering a `*.client.*` file's export, which `import`
/// names: denied to the server render.
fn client_only_use(import: &str) -> [(&'static str, String); 2] {
    [
        (
            "src/lib/widget.client.ts",
            "export const widget = () => \"client-widget\";\n".to_string(),
        ),
        (
            "src/routes/about.tsx",
            about(
                &format!("import {{ widget }} from \"{import}\";"),
                "const extra = <p id=\"widget\">{String(widget)}</p>;",
            ),
        ),
    ]
}

#[test]
fn dev_denies_a_client_only_file_the_server_render_reaches_through_an_alias() {
    let files = client_only_use("@app/lib/widget.client");
    let Some((native, hosted)) = dev_violations("ip-native-server-alias", &files) else {
        return;
    };
    for output in [&native, &hosted] {
        assert_denied(
            output,
            &[
                "[import-protection] Import denied in server environment",
                "Denied by file pattern: **/*.client.*",
                "src/lib/widget.client.ts",
            ],
        );
    }
}

/// Vite's ssr import analysis resolves a relative import through the plugin
/// container as it does a bare one, so Start's `pre` resolveId hook sees it:
/// under `"error"` the hook throws and the render fails with the violation
/// (`vite dev` on the same app prints it and streams the error boundary);
/// under `"mock"` it warns once and the render runs on the mock.
#[test]
fn dev_denies_a_client_only_file_the_server_render_imports_by_a_relative_path() {
    let files = client_only_use("../lib/widget.client");
    let Some(app) = app_with("ip-native-server-relative", &files, Some(ERRORS)) else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    let (_, body) = dev.request("GET", "/about", &[]);
    assert!(
        !dev.output().contains(STARTS_PLUGIN),
        "the plugin host ran Start's import protection:\n{}",
        dev.output()
    );
    assert_denied(
        &dev.output(),
        &[
            "[import-protection] Import denied in server environment",
            "Denied by file pattern: **/*.client.*",
            "Import: \"../lib/widget.client\"",
            "src/lib/widget.client.ts",
        ],
    );
    assert!(
        !body.contains("[import-protection mock]"),
        "the render ran on the mock where the import is denied:\n{body}"
    );
}

#[test]
fn dev_mocks_a_client_only_file_the_server_render_imports_by_a_relative_path() {
    let files = client_only_use("../lib/widget.client");
    let Some(app) = app_with("ip-native-server-relative-mock", &files, Some(MOCKS)) else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    let (status, body) = dev.request("GET", "/about", &[]);
    assert!(
        !dev.output().contains(STARTS_PLUGIN),
        "the plugin host ran Start's import protection:\n{}",
        dev.output()
    );
    assert_eq!(status, 200, "{body}\n{}", dev.output());
    assert!(
        body.contains("[import-protection mock]"),
        "the server render used the file itself:\n{body}"
    );
    assert_denied(
        &dev.output(),
        &[
            "[import-protection] Import denied in server environment",
            "Denied by file pattern: **/*.client.*",
        ],
    );
}

/// oj's own plugin host: its ssr resolution runs the `pre` resolveId hooks
/// for a bare or queried specifier only, so Start's plugin on the host does
/// not see a relative import, and the file loads as its self-denial mock.
/// That is the host's gap, not what Vite does with the package (see
/// `dev_denies_a_client_only_file_the_server_render_imports_by_a_relative_path`).
#[test]
fn dev_on_the_plugin_host_mocks_a_client_only_file_imported_by_a_relative_path() {
    let files = client_only_use("../lib/widget.client");
    let Some(app) = app_with("ip-native-server-relative-hosted", &files, Some(HOSTED)) else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    let (status, body) = dev.request("GET", "/about", &[]);
    assert!(
        dev.output().contains(STARTS_PLUGIN),
        "the hosted run left Start's import protection out:\n{}",
        dev.output()
    );
    assert_eq!(status, 200, "{body}\n{}", dev.output());
    assert!(
        body.contains("[import-protection mock]"),
        "the server render used the file itself:\n{body}"
    );
    assert!(
        !dev.output().contains("Import denied in server environment"),
        "the relative import was denied:\n{}",
        dev.output()
    );
}

#[test]
fn dev_leaves_import_protection_to_starts_plugin_where_a_worker_renders_the_documents() {
    let Some(cf) = cloudflare_app("ip-native-worker") else {
        return;
    };
    let root = &cf.app.0;
    write_app(
        root,
        &client_only_use("@app/lib/widget.client"),
        Some(ERRORS),
    );
    std::fs::write(
        root.join("wrangler.jsonc"),
        r#"{"name":"oj-start-fixture","main":"@tanstack/react-start/server-entry","compatibility_date":"2025-09-01","compatibility_flags":["nodejs_compat"]}"#,
    )
    .unwrap();
    let config = std::fs::read_to_string(root.join("vite.config.ts")).unwrap();
    let with = config
        .replacen(
            "import { defineConfig } from \"vite\";",
            "import { defineConfig } from \"vite\";\nimport { cloudflare } from \"@cloudflare/vite-plugin\";",
            1,
        )
        .replacen(
            "    tanstackStart(",
            "    cloudflare({ viteEnvironment: { name: \"ssr\" } }),\n    tanstackStart(",
            1,
        );
    assert!(with.contains("cloudflare("), "{config}");
    std::fs::write(root.join("vite.config.ts"), with).unwrap();
    let dev = Server::oj_dev_with(
        root,
        &[
            ("WRANGLER_SEND_METRICS", "false"),
            ("CI", "1"),
            ("NO_COLOR", "1"),
        ],
    );
    let _ = dev.request("GET", "/about", &[]);
    assert!(
        dev.logs("a custom dev environment is declared"),
        "no runner environment:\n{}",
        dev.output()
    );
    assert!(
        dev.output()
            .contains(" tanstack-start-core:import-protection"),
        "the plugin host left Start's import protection out:\n{}",
        dev.output()
    );
    // The worker's own render of the route, which only Start's plugin sees.
    assert!(
        (0..12).any(|_| dev.logs("Denied by file pattern: **/*.client.*")),
        "the import was not denied:\n{}",
        dev.output()
    );
    assert_denied(
        &dev.output(),
        &["[import-protection] Import denied in server environment"],
    );
}
