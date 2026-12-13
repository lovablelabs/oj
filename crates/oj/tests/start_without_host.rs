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
        out.contains("plugins: vite.config (none active; served natively)"),
        "a plugin was left to a host:\n{out}"
    );
    // A host lists its plugins by name, enforce and environment.
    for host in [
        "plugin host stands in for the Start plugin package",
        "tanstack-start-core::server-fn:client[pre]",
        "@tanstack/devtools:config[pre]",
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
        "Importer: src/routes/index.tsx",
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
/// reads it too, so no engine evaluates the config. With Start's import
/// protection hardened as the package hardens it (`behavior: "error"`) the
/// dev server boots with no plugin host; under Start's default (`"mock"`,
/// a behavior only Start's plugin has) the host loads Start's plugin
/// package for its import protection, as before.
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

    config("");
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    assert!(html.contains("hello through the alias"), "{html}");
    let out = server.output();
    assert!(
        out.contains("vite-extract static (no engine)"),
        "the config was not read in Rust:\n{out}"
    );
    assert!(
        out.contains("tanstack-start-core:import-protection[pre]"),
        "the host runs Start's import protection under \"mock\":\n{out}"
    );
    assert!(
        !out.contains("none active; served natively"),
        "a host is needed under \"mock\":\n{out}"
    );
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}
