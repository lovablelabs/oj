// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A TanStack Start app on the config package (e2e/fixtures/start-config-package,
//! its config read in Rust) boots `oj dev` with no plugin host at all: every
//! plugin the config lists is work the dev server does itself, so no JS
//! engine runs beside the server render's. The page renders, the `@` alias
//! and Fast Refresh are the bundle's own, Start's import protection is the
//! dev server's, and a sandbox's Supabase values reach the server modules as
//! the ssr environment's define. Skips without the fixture's install unless
//! `OJ_REQUIRE_FIXTURES` is set.

#[allow(dead_code)]
mod start_app;

use std::path::Path;

use start_app::{config_package_app, Server};

/// The index route rendering `body` inside `#fixture-home`, with `head`
/// (imports, a loader) above the component.
fn index_route(root: &Path, head: &str, loader: &str, body: &str) {
    std::fs::write(
        root.join("src/routes/index.tsx"),
        format!(
            "import {{ createFileRoute }} from \"@tanstack/react-router\";\n{head}\n\
             export const Route = createFileRoute(\"/\")({{\n  {loader}component: Index,\n}});\n\n\
             function Index() {{\n  {body}\n}}\n"
        ),
    )
    .unwrap();
}

/// The boot's output says the config was read in Rust and no host started.
fn assert_no_host(server: &Server) {
    let out = server.output();
    assert!(
        out.contains("vite-extract static (no engine)"),
        "the config was not read in Rust:\n{out}"
    );
    assert!(
        out.contains("(plugins) none active in vite.config; served natively"),
        "a plugin was left to a host:\n{out}"
    );
    // A host lists its plugins by name, enforce and environment.
    for host in [
        "plugin host stands in for the Start plugin package",
        "tanstack-start-core::server-fn:client [pre]",
        "@tanstack/devtools:config [pre]",
    ] {
        assert!(!out.contains(host), "a host ran ({host:?}):\n{out}");
    }
}

/// The client entry's URL on the page (its modulepreload).
fn client_entry(html: &str) -> &str {
    html.split("<link rel=\"modulepreload\" href=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("the client entry preloaded on the page:\n{html}"))
}

#[test]
fn the_config_package_app_boots_with_no_plugin_host() {
    let Some(root) = config_package_app("no-host") else {
        return;
    };
    std::fs::create_dir_all(root.join("src/lib")).unwrap();
    std::fs::write(
        root.join("src/lib/greeting.ts"),
        "export const greeting = \"hello through the alias\";\n",
    )
    .unwrap();
    index_route(
        &root,
        "import { greeting } from \"@/lib/greeting\";",
        "",
        "return <main id=\"fixture-home\">{greeting}</main>;",
    );
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    assert!(
        html.contains("hello through the alias"),
        "the page rendered through the config's alias:\n{html}"
    );
    assert_no_host(&server);
    // Start's dev styles are the dev-server plugin's middleware's to serve,
    // which no host runs: the render links none.
    assert!(
        !html.contains("@tanstack-start/styles.css"),
        "the page links Start's dev styles, which nothing serves on no host:\n{html}"
    );
    // The client's entry: bundled on no host, with Fast Refresh (the
    // config's plugin-react) wired by the bundle itself: the runtime's
    // preamble, and the root route's registrations.
    let script = client_entry(&html);
    let (status, entry) = server.request("GET", script, &[]);
    assert_eq!(status, 200, "{script}\n{}", server.output());
    for refresh in ["injectIntoGlobalHook(window)", "$RefreshReg$"] {
        assert!(
            entry.contains(refresh),
            "{refresh} is not in the client entry {script}:\n{}",
            &entry[..entry.len().min(3000)]
        );
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// The config package lists vite-tsconfig-paths over the root tsconfig; with
/// no host to run it, the dev server stands in for it. A `paths` key the
/// package's `@` alias does not cover (the fixture's `~/*`) resolves in the
/// server render and the client bundle alike, and both judge the importer
/// file as the plugin does: under an `include` of `.tsx` files alone, the
/// `.tsx` route still maps (the render resolved from the route's directory,
/// where a `.ts` file stood in for the importer).
#[test]
fn tsconfig_paths_resolve_with_no_host_as_the_plugin_resolves_them() {
    let Some(root) = config_package_app("no-host-paths") else {
        return;
    };
    std::fs::create_dir_all(root.join("src/lib")).unwrap();
    std::fs::write(
        root.join("src/lib/tilde.ts"),
        "export const tilde = \"hello through tsconfig paths\";\n",
    )
    .unwrap();
    // An asset import through the mapping keeps its query, as the plugin
    // re-attaches it: `?raw` reaches the bundle's asset step on both sides.
    std::fs::write(
        root.join("src/lib/note.txt"),
        "raw text through tsconfig paths",
    )
    .unwrap();
    index_route(
        &root,
        "import { tilde } from \"~/lib/tilde\";\nimport note from \"~/lib/note.txt?raw\";",
        "",
        "return <main id=\"fixture-home\">{tilde} {note}</main>;",
    );
    let tsconfig = std::fs::read_to_string(root.join("tsconfig.json")).unwrap();
    assert!(
        tsconfig.contains("\"~/*\""),
        "the fixture's tsconfig maps ~/*"
    );
    let check = |name: &str| {
        let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
        let (status, html) = server.request("GET", "/", &[]);
        assert_eq!(status, 200, "{name}: {html}\n{}", server.output());
        assert!(
            html.contains("hello through tsconfig paths"),
            "{name}: the server render resolved ~/lib/tilde:\n{html}\n{}",
            server.output()
        );
        assert!(
            html.contains("raw text through tsconfig paths"),
            "{name}: the server render kept the ?raw query on ~/lib/note.txt:\n{html}\n{}",
            server.output()
        );
        assert_no_host(&server);
        let bundle = served_client_bundle(&server);
        assert!(
            bundle.contains("hello through tsconfig paths"),
            "{name}: the client bundle resolved ~/lib/tilde ({} bytes)",
            bundle.len()
        );
        assert!(
            bundle.contains("raw text through tsconfig paths"),
            "{name}: the client bundle kept the ?raw query on ~/lib/note.txt ({} bytes)",
            bundle.len()
        );
    };
    check("the fixture's include");
    // The `.tsx` route is the importer, not a `.ts` file in its directory.
    let include_tsx = tsconfig.replace(
        "\"src/**/*.ts\",\n    \"src/**/*.tsx\",",
        "\"src/**/*.tsx\",",
    );
    assert_ne!(
        include_tsx, tsconfig,
        "the fixture's include lists .ts and .tsx files"
    );
    std::fs::write(root.join("tsconfig.json"), include_tsx).unwrap();
    check("an include of .tsx files alone");
    let _ = std::fs::remove_dir_all(&root);
}

/// A stylesheet's `url()` through a `paths` key stays as written under the
/// stand-in: the plugin maps nothing for a `.css` importer, and Vite serves
/// the url as the sheet has it. And a config tsconfck cannot parse (the
/// package's one project, `./tsconfig.json`, with an `extends` of a missing
/// file) is dropped as the plugin drops it: a line on the output in the
/// plugin's words names the file and the cause, and the app still boots and
/// renders on its package and relative imports, where Vite's own resolver
/// would fail every import on the file.
#[test]
fn a_config_the_stand_in_drops_is_named_and_a_sheet_url_stays_as_written() {
    let Some(root) = config_package_app("no-host-paths-dropped") else {
        return;
    };
    std::fs::create_dir_all(root.join("src/lib")).unwrap();
    std::fs::write(
        root.join("src/lib/tilde.ts"),
        "export const tilde = \"hello through tsconfig paths\";\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib/bg.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let styles = std::fs::read_to_string(root.join("src/styles.css")).unwrap();
    std::fs::write(
        root.join("src/styles.css"),
        format!("{styles}\n.tilde {{\n  background-image: url(~/lib/bg.png);\n}}\n"),
    )
    .unwrap();
    index_route(
        &root,
        "import { tilde } from \"~/lib/tilde\";",
        "",
        "return <main id=\"fixture-home\" className=\"tilde\">{tilde}</main>;",
    );
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    assert!(
        html.contains("hello through tsconfig paths"),
        "the valid tsconfig still maps ~/lib/tilde:\n{html}\n{}",
        server.output()
    );
    assert_no_host(&server);
    let dropped = |out: &str| -> Vec<String> {
        out.lines()
            .filter(|line| line.contains("[tsconfig-paths] An error occurred while parsing \""))
            .map(str::to_string)
            .collect()
    };
    assert!(
        dropped(&server.output()).is_empty(),
        "a valid tsconfig: no line\n{}",
        server.output()
    );
    let href = html
        .split("<link rel=\"stylesheet\" href=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("the app stylesheet linked on the page:\n{html}"));
    let (status, css) = server.request("GET", href, &[]);
    assert_eq!(status, 200, "{href}: {css}\n{}", server.output());
    assert!(
        css.contains("~/lib/bg.png") && !css.contains("/src/lib/bg.png"),
        "the sheet's url(~/lib/bg.png) stays as written ({href}):\n{css}"
    );
    drop(server);

    // The one project's `extends` names a missing file: dropped and named,
    // and the app's other imports still resolve.
    let tsconfig = std::fs::read_to_string(root.join("tsconfig.json")).unwrap();
    std::fs::write(
        root.join("tsconfig.json"),
        tsconfig.replacen('{', "{\n  \"extends\": \"./missing.json\",", 1),
    )
    .unwrap();
    index_route(
        &root,
        "import { useState } from \"react\";\nimport { plain } from \"../plain\";",
        "",
        "const [n] = useState(1);\n  return <main id=\"fixture-home\">{plain} {n}</main>;",
    );
    std::fs::write(
        root.join("src/plain.ts"),
        "export const plain = \"hello on the dropped tsconfig\";\n",
    )
    .unwrap();
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    // React's text boundaries (`<!-- -->`) sit between the two values.
    assert!(
        html.replace("<!-- -->", "")
            .contains("hello on the dropped tsconfig 1"),
        "the package and relative imports resolve with the tsconfig dropped:\n{html}\n{}",
        server.output()
    );
    let lines = dropped(&server.output());
    assert!(
        !lines.is_empty(),
        "the dropped tsconfig is named on the output:\n{}",
        server.output()
    );
    for line in &lines {
        assert!(
            line.contains("/tsconfig.json\"") && line.contains("missing.json"),
            "the line names the file and the cause: {line}"
        );
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn start_import_protection_is_the_dev_servers_own_with_no_host() {
    let Some(root) = config_package_app("no-host-protection") else {
        return;
    };
    // The config package denies `**/server/**` to the client under
    // `behavior: "error"`: the route file is in the client bundle, whose
    // build fails with Start's report (the page still renders on the
    // server, where the import is allowed, and carries the error overlay).
    std::fs::create_dir_all(root.join("src/server")).unwrap();
    std::fs::write(
        root.join("src/server/secret.ts"),
        "export const secret = \"server-side value\";\n",
    )
    .unwrap();
    index_route(
        &root,
        "import { secret } from \"@/server/secret\";",
        "",
        "return <main id=\"fixture-home\">{secret}</main>;",
    );
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    assert!(
        html.contains("server-side value"),
        "the server render:\n{html}"
    );
    assert_no_host(&server);
    for needle in [
        "[import-protection] Import denied in client environment",
        "Denied by file pattern: **/server/**",
        "Importer: src/routes/index.tsx:",
        "Import: \"@/server/secret\"",
        "Resolved: src/server/secret.ts",
    ] {
        assert!(
            server.logs(needle),
            "the server's output lacks {needle:?}\n{}",
            server.output()
        );
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_relative_import_of_a_file_denied_to_the_server_fails_the_render_under_error() {
    let Some(root) = config_package_app("no-host-server-denial") else {
        return;
    };
    // Start denies `**/*.client.*` to the server. Vite's ssr import analysis
    // resolves a relative import through the plugin container as it does a
    // bare one, so Start's `pre` resolveId hook sees it; under the package's
    // `behavior: "error"` the hook throws and the render fails with the
    // violation. The native check answers the same.
    std::fs::create_dir_all(root.join("src/lib")).unwrap();
    std::fs::write(
        root.join("src/lib/widget.client.ts"),
        "export const widget = () => \"browser widget\";\n",
    )
    .unwrap();
    index_route(
        &root,
        "import { widget } from \"../lib/widget.client\";",
        "",
        "return <main id=\"fixture-home\">{String(widget)}</main>;",
    );
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let (_, html) = server.request("GET", "/", &[]);
    assert!(!html.contains("browser widget"), "{html}");
    assert!(!html.contains("[import-protection mock]"), "{html}");
    assert_no_host(&server);
    for needle in [
        "[import-protection] Import denied in server environment",
        "Denied by file pattern: **/*.client.*",
        "Import: \"../lib/widget.client\"",
        "Resolved: src/lib/widget.client.ts",
    ] {
        assert!(
            server.logs(needle),
            "the server's output lacks {needle:?}\n{}",
            server.output()
        );
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_sandbox_serves_its_supabase_values_to_server_modules_with_no_host() {
    let Some(root) = config_package_app("no-host-sandbox") else {
        return;
    };
    // The browser's value, from the env files; the sandbox's, from the env.
    std::fs::write(
        root.join(".env.local"),
        "VITE_SUPABASE_URL=https://client.supabase.test\n",
    )
    .unwrap();
    index_route(
        &root,
        "",
        "loader: () => ({\n    dot: import.meta.env.VITE_SUPABASE_URL,\n    bracket: import.meta.env[\"VITE_SUPABASE_URL\"],\n  }),\n  ",
        "const { dot, bracket } = Route.useLoaderData();\n  return <main id=\"fixture-home\">{dot} | {bracket}</main>;",
    );
    let server = Server::oj_dev_with(
        &root,
        &[
            ("DEBUG", "oj:boot"),
            ("LOVABLE_SANDBOX", "1"),
            ("LOVABLE_DEV_SERVER_BRIDGE", "native"),
            ("SUPABASE_URL", "https://server.supabase.test"),
        ],
    );
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    let main = html
        .split("id=\"fixture-home\"")
        .nth(1)
        .and_then(|rest| rest.split("</main>").next())
        .unwrap_or_else(|| panic!("the route rendered:\n{html}"))
        .replace("<!-- -->", "");
    assert!(
        main.ends_with(">https://server.supabase.test | https://server.supabase.test"),
        "the loader read the sandbox's value both ways:\n{main}\n{html}"
    );
    assert!(
        !html.contains("client.supabase.test"),
        "the browser's value reached the server render:\n{html}"
    );
    assert_no_host(&server);
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// A plain `tanstackStart()` config on the same install: the Rust reader
/// reads it too, so no engine evaluates the config, and the dev server boots
/// with no plugin host under either import protection behavior: hardened as
/// the package hardens it (`behavior: "error"`), or Start's default
/// (`"mock"`), under which a denied import is warned about and mocked.
#[test]
fn a_plain_tanstack_start_config_boots_on_the_rust_reader() {
    let Some(root) = config_package_app("no-host-plain") else {
        return;
    };
    std::fs::create_dir_all(root.join("src/lib")).unwrap();
    std::fs::write(
        root.join("src/lib/greeting.ts"),
        "export const greeting = \"hello through the alias\";\n",
    )
    .unwrap();
    index_route(
        &root,
        "import { greeting } from \"@/lib/greeting\";",
        "",
        "return <main id=\"fixture-home\">{greeting}</main>;",
    );
    let config = |start: &str| {
        std::fs::write(
            root.join("vite.config.ts"),
            format!(
                "import path from \"node:path\";\n\
                 import {{ tanstackStart }} from \"@tanstack/react-start/plugin/vite\";\n\
                 import react from \"@vitejs/plugin-react\";\n\
                 import {{ defineConfig }} from \"vite\";\n\n\
                 export default defineConfig({{\n  \
                 plugins: [tanstackStart({start}), react()],\n  \
                 resolve: {{ alias: {{ \"@\": path.resolve(__dirname, \"./src\") }} }},\n}});\n"
            ),
        )
        .unwrap();
    };
    config("{ importProtection: { behavior: \"error\", client: { files: [\"**/server/**\"] } } }");
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    assert!(
        html.contains("hello through the alias"),
        "the alias of the config:\n{html}"
    );
    assert_no_host(&server);
    drop(server);

    // Start's default: a denied import in a route is warned about once, as
    // Start's plugin warns, and the page renders with the mock in its place.
    // A module marked server-only, imported through the alias: the client's
    // mock exports the names the route takes from it, as written.
    config("");
    std::fs::write(
        root.join("src/lib/secret.server.ts"),
        "export const token = \"s3cret\";\nexport const readToken = () => token;\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib/db.ts"),
        "import \"@tanstack/react-start/server-only\";\nexport const db = () => \"db\";\n",
    )
    .unwrap();
    index_route(
        &root,
        "import { greeting } from \"@/lib/greeting\";\nimport { token, readToken } from \"../lib/secret.server\";\nimport { db } from \"@/lib/db\";\nimport { getRequestHeaders } from \"@tanstack/react-start/server\";\nimport * as server from \"@tanstack/react-start/server\";",
        "",
        "return <main id=\"fixture-home\">{greeting} <span id=\"fixture-probe\">{token} {readToken()} {db()} {typeof getRequestHeaders} {typeof server.getRequestHeader}</span></main>;",
    );
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    assert!(html.contains("hello through the alias"), "{html}");
    // The server render imports all three as it may.
    assert!(
        html.replace("<!-- -->", "")
            .contains("<span id=\"fixture-probe\">s3cret s3cret db function function</span>"),
        "{html}"
    );
    assert_no_host(&server);
    let out = server.output();
    let warning =
        "warning: \n[import-protection] Import denied in client environment\n\n  Denied by ";
    // One warning for the file, one for the specifier, and the marked
    // module's: the client bundle builds beside the first render, so it
    // reaches `db.ts` before or after the server reads its marker. After,
    // the route's import is the violation; before, the file's own marker
    // import is, and Start's retro-marker pass adds the route's.
    let warned = out.matches(warning).count();
    assert!(
        warned == 3 || warned == 4,
        "{warned} warnings for the file, the specifier and the marker:\n{out}"
    );
    assert!(
        out.contains("  Denied by file pattern: **/*.server.*\n  Importer: src/routes/index.tsx:"),
        "{out}"
    );
    assert!(
        out.contains("  Denied by specifier pattern: @tanstack/react-start/server\n  Importer: src/routes/index.tsx:"),
        "{out}"
    );
    assert!(
        out.contains("  Denied by marker: module is restricted to the opposite environment\n  Importer: src/routes/index.tsx:"),
        "{out}"
    );
    assert!(out.contains("\n  Import: \"@/lib/db\"\n"), "{out}");
    assert!(
        out.contains("\n  Plugin: tanstack-start-core:import-protection\n"),
        "{out}"
    );
    // The route edited once the marker is known on both sides: the client's
    // rebuild resolves its import of the marked module to the mock edge,
    // which exports the names the route takes from it as written (`db`
    // through the alias), and the bundle builds.
    let bundled = || out_count(&server, "oj: client bundled");
    let builds = bundled();
    let route = root.join("src/routes/index.tsx");
    let source = std::fs::read_to_string(&route).unwrap();
    std::fs::write(&route, format!("{source}// edited\n")).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while bundled() == builds {
        assert!(
            std::time::Instant::now() < deadline,
            "the edit was not taken:\n{}",
            server.output()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // The client bundle carries the mocks: the file's own exports, and the
    // names the route takes from the specifier and the marked module.
    let bundle = served_client_bundle(&server);
    // A name the route takes from a mock is bound off the mock's default,
    // however the bundle spells the module (a chunk, or a patch a hot bundle
    // serves lazily).
    let bound = |name: &str| {
        bundle.lines().any(|line| {
            line.trim_start().starts_with(&format!("const {name} = "))
                && line.trim_end().ends_with(&format!(".{name};"))
        })
    };
    for name in [
        "token",
        "readToken",
        "db",
        "getRequestHeader",
        "getRequestHeaders",
    ] {
        assert!(
            bound(name),
            "{name} is not bound off a mock in the client bundle ({} bytes):\n{}",
            bundle.len(),
            server.output()
        );
    }
    // The runtime that reports a use of either, with the import it is for.
    for needle in [
        "function __createMock(name)",
        "\"specifier\": \"src/lib/secret.server.ts\"",
        "\"specifier\": \"@tanstack/react-start/server\"",
    ] {
        assert!(
            bundle.contains(needle),
            "{needle:?} is not in the client bundle ({} bytes)",
            bundle.len()
        );
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// Under Start's default `"mock"`, with no host: a denied file two routes
/// import (its mock runtime hoisted into a chunk of its own, named short
/// enough to write), a barrel that `export *`s it, a module marked
/// server-only (its mock in the first bundle, not the second), and one
/// marked client-only (its mock in the server render). Every page renders
/// and the client bundle is served.
#[test]
fn under_mock_shared_mocks_barrels_and_marked_modules_bundle_and_render_with_no_host() {
    let Some(root) = config_package_app("no-host-mock-shapes") else {
        return;
    };
    std::fs::write(
        root.join("vite.config.ts"),
        "import { tanstackStart } from \"@tanstack/react-start/plugin/vite\";\n\
         import react from \"@vitejs/plugin-react\";\n\
         import { defineConfig } from \"vite\";\n\n\
         export default defineConfig({\n  plugins: [tanstackStart(), react()],\n});\n",
    )
    .unwrap();
    let lib = root.join("src/lib");
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::write(
        lib.join("db.server.ts"),
        "export const db = { name: \"db-server-file\" };\nexport function query() {\n  return \"q\";\n}\n",
    )
    .unwrap();
    std::fs::write(lib.join("db-barrel.ts"), "export * from \"./db.server\";\n").unwrap();
    std::fs::write(
        lib.join("marked-server.ts"),
        "import \"@tanstack/react-start/server-only\";\nexport const marked = \"marked-server-value\";\n",
    )
    .unwrap();
    std::fs::write(
        lib.join("widget.ts"),
        "import \"@tanstack/react-start/client-only\";\nexport const widget = \"widget-client-value\";\n",
    )
    .unwrap();
    index_route(
        &root,
        "import { db } from \"../lib/db.server\";\nimport { query } from \"../lib/db-barrel\";\nimport { widget } from \"../lib/widget\";",
        "",
        "return <main id=\"fixture-home\">{db.name} {query()} {String(widget)}</main>;",
    );
    std::fs::write(
        root.join("src/routes/other.tsx"),
        "import { createFileRoute } from \"@tanstack/react-router\";\n\
         import { db, query } from \"../lib/db.server\";\n\
         import { marked } from \"../lib/marked-server\";\n\n\
         export const Route = createFileRoute(\"/other\")({\n  component: Other,\n});\n\n\
         function Other() {\n  return <main id=\"fixture-other\">{db.name} {query()} {marked}</main>;\n}\n",
    )
    .unwrap();
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    let text = html.replace("<!-- -->", "");
    // The server reads the denied files and the barrel as written; the
    // client-only module is its mock there.
    assert!(
        text.contains("<main id=\"fixture-home\">db-server-file q [import-protection mock]</main>"),
        "{html}"
    );
    let (status, html) = server.request("GET", "/other", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    assert!(
        html.replace("<!-- -->", "")
            .contains("<main id=\"fixture-other\">db-server-file q marked-server-value</main>"),
        "{html}"
    );
    assert_no_host(&server);
    let out = server.output();
    assert!(
        !out.contains("client bundle failed"),
        "the client bundle failed:\n{out}"
    );
    // The bundle of the boot, not a rebuild: the marked module is mocked in
    // the first one that reads it.
    assert_eq!(out_count(&server, "oj: client bundled"), 1, "{out}");
    let bundle = served_client_bundle(&server);
    assert!(
        !bundle.contains("marked-server-value") && !bundle.contains("db-server-file"),
        "server code reached the client bundle ({} bytes):\n{out}",
        bundle.len()
    );
    assert!(bundle.contains("widget-client-value"), "{out}");
    let bound = |name: &str| {
        bundle.lines().any(|line| {
            line.trim_start().starts_with(&format!("const {name} = "))
                && line.trim_end().ends_with(&format!(".{name};"))
        })
    };
    for name in ["db", "query", "marked"] {
        assert!(bound(name), "{name} is not bound off a mock:\n{out}");
    }
    // The runtime both routes share, written as a chunk of its own under a
    // short name (`client-chunks.json` lists the bundle's files).
    let index = root.join(".oj-cache/v1/start/client-chunks.json");
    let index = std::fs::read_to_string(&index).unwrap_or_else(|e| panic!("{index:?}: {e}"));
    let files: Vec<String> = serde_json::from_str::<serde_json::Value>(&index).unwrap()["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["name"].as_str().map(str::to_string))
        .collect();
    assert!(
        files
            .iter()
            .any(|name| name.starts_with("import-protection-")),
        "no import-protection chunk among {files:?}:\n{out}"
    );
    assert!(
        files.iter().all(|name| name.len() < 255),
        "a chunk name past the file system's limit: {files:?}"
    );
    // Each marked module is warned about once on the side it is denied to:
    // by its own marker import where that side read the file ahead of the
    // other (and Start's retro-marker pass names the importer that reached
    // it), else by the importer's import, resolved to the mock edge.
    let marker =
        "  Denied by marker: module is restricted to the opposite environment\n  Importer: ";
    let warned = |side: &str, file: &str| {
        let env = format!("[import-protection] Import denied in {side} environment");
        out.contains(&env)
            && (out.contains(&format!("{marker}{file}:1:9\n"))
                || out.contains(&format!("\n  Resolved: {file}\n")))
    };
    assert!(warned("client", "src/lib/marked-server.ts"), "{out}");
    assert!(warned("server", "src/lib/widget.ts"), "{out}");
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// How many times the server's output has `needle`.
fn out_count(dev: &Server, needle: &str) -> usize {
    dev.output().matches(needle).count()
}

/// The client bundle the dev server serves: the entry and every chunk it
/// names, and the modules behind its `import()`s (a hot bundle asks the dev
/// server for those by proxy id).
fn served_client_bundle(dev: &Server) -> String {
    let (status, entry) = dev.request("GET", "/@oj-start/client-entry.js", &[]);
    assert_eq!(status, 200, "the client entry\n{}", dev.output());
    let mut text = entry.clone();
    let mut seen = std::collections::HashSet::new();
    let mut queue = vec![entry];
    while let Some(code) = queue.pop() {
        for chunk in code
            .split(['"', '\''])
            .filter_map(|s| s.strip_prefix("./").or_else(|| s.strip_prefix("../")))
            .filter(|s| s.ends_with(".js"))
        {
            if seen.insert(chunk.to_string()) {
                let (_, code) = dev.request("GET", &format!("/@oj-start/{chunk}"), &[]);
                text.push_str(&code);
                queue.push(code);
            }
        }
        for proxy in lazy_proxies(&code) {
            if seen.insert(proxy.clone()) {
                let path = format!(
                    "/@oj-start/hmr/lazy?id={}&clientId=test",
                    percent_encode(&proxy)
                );
                let (status, code) = dev.request("GET", &path, &[]);
                assert_eq!(status, 200, "the module behind {proxy}\n{}", dev.output());
                text.push_str(&code);
                queue.push(code);
            }
        }
    }
    text
}

/// The proxy ids of the `import()`s in `code`, as a hot bundle renders them:
/// `requestLazy("<module>", "<proxy id>")`.
fn lazy_proxies(code: &str) -> Vec<String> {
    code.split("requestLazy(")
        .skip(1)
        .filter_map(|call| {
            let args = call.split_once(')')?.0;
            let (_, proxy) = args.split_once(", ")?;
            let end = proxy.rfind('"')?;
            serde_json::from_str::<String>(&proxy[..=end]).ok()
        })
        .collect()
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
