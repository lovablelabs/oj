// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A TanStack Start app's `resolve.alias`ed import, next to tsconfig `paths`,
//! renders the module Vite's dev server renders, on the server and once the
//! page hydrates. Vite takes the first alias entry that matches, in the order
//! the config wrote them, ahead of tsconfig `paths`: the Supabase client
//! import an app points at its own backend goes there, not to the generated
//! client `@` would give it, nor to the declaration file the `paths` name.
//! oj's server render took `@` (aliases sorted) or the `paths` first.
//!
//! The browser half skips without Chrome, unless `OJ_REQUIRE_BROWSER` is set.

#[path = "../../oj_server/tests/dev/browser.rs"]
#[allow(dead_code)]
mod browser;
#[allow(dead_code)]
mod start_app;

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use browser::Page;
use start_app::{app, free_port, Server};

const ROOT: &str = r#"import { createRootRoute, HeadContent, Outlet, Scripts } from "@tanstack/react-router";

export const Route = createRootRoute({
  component: () => (
    <html lang="en">
      <head>
        <HeadContent />
      </head>
      <body>
        <Outlet />
        <Scripts />
      </body>
    </html>
  ),
});
"#;

const INDEX: &str = r#"import { createFileRoute } from "@tanstack/react-router";
import { who } from "@/integrations/supabase/client";

export const Route = createFileRoute("/")({
  component: () => <p id="who">{who}</p>,
});
"#;

const ROUTER: &str = r#"import { createRouter } from "@tanstack/react-router";
import { routeTree } from "./routeTree.gen";

export function getRouter() {
  return createRouter({ routeTree });
}
"#;

const TSCONFIG: &str = r#"{ "compilerOptions": { "jsx": "react-jsx", "module": "ESNext", "moduleResolution": "Bundler", "target": "ES2022", "strict": true, "skipLibCheck": true, "baseUrl": ".",
  "paths": { "@/integrations/supabase/client": ["./src/types/existingSupabaseClient.d.ts"], "@/*": ["./src/*"] } } }
"#;

/// Each config: its name, its `resolve.alias`, and what the page renders.
const CONFIGS: &[(&str, &str, &str)] = &[
    (
        "specific-first",
        r#"{ "@/integrations/supabase/client": src("appBackend.ts"), "@": src("") }"#,
        "app-backend",
    ),
    (
        "at-first",
        r#"{ "@": src(""), "@/integrations/supabase/client": src("appBackend.ts") }"#,
        "generated-client",
    ),
];

fn config(alias: &str) -> String {
    format!(
        r#"import path from "node:path";
import {{ tanstackStart }} from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import {{ defineConfig }} from "vite";

const src = (p: string) => path.resolve(__dirname, "src", p);

export default defineConfig({{
  resolve: {{ alias: {alias} }},
  plugins: [tanstackStart(), react()],
}});
"#
    )
}

/// The Start fixture with one page importing the client, and one config per
/// alias order.
fn alias_app(name: &str) -> Option<start_app::App> {
    let app = app(name)?;
    let root = &app.0;
    let routes = root.join("src/routes");
    std::fs::remove_dir_all(&routes).unwrap();
    std::fs::create_dir_all(&routes).unwrap();
    std::fs::write(routes.join("__root.tsx"), ROOT).unwrap();
    std::fs::write(routes.join("index.tsx"), INDEX).unwrap();
    std::fs::write(root.join("src/routeTree.ts"), "export {};\n").unwrap();
    std::fs::write(root.join("src/router.tsx"), ROUTER).unwrap();
    for (file, body) in [
        (
            "src/integrations/supabase/client.ts",
            "export const who = \"generated-client\";\n",
        ),
        ("src/appBackend.ts", "export const who = \"app-backend\";\n"),
        (
            "src/types/existingSupabaseClient.d.ts",
            "export declare const supabase: unknown;\n",
        ),
        ("tsconfig.json", TSCONFIG),
    ] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    for (name, alias, _) in CONFIGS {
        std::fs::write(root.join(format!("vite.{name}.config.ts")), config(alias)).unwrap();
    }
    Some(app)
}

/// Vite's dev server on `root` with `config`, once it answers.
struct ViteDev {
    child: Child,
    port: u16,
}

impl ViteDev {
    fn start(root: &Path, config: &str) -> ViteDev {
        let port = free_port();
        let child = Command::new("node")
            .arg(root.join("node_modules/vite/bin/vite.js"))
            .args(["dev", "--host", "127.0.0.1", "--strictPort", "--port"])
            .arg(port.to_string())
            .args(["--config", config])
            .current_dir(root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "vite dev never listened");
            std::thread::sleep(Duration::from_millis(100));
        }
        ViteDev { child, port }
    }

    fn get(&self, path: &str) -> String {
        let out = Command::new("curl")
            .args(["-s", "-m", "60"])
            .arg(format!("http://127.0.0.1:{}{path}", self.port))
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

impl Drop for ViteDev {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What the server rendered into `#who`.
fn server_who(html: &str) -> Option<String> {
    let (_, rest) = html.split_once("<p id=\"who\">")?;
    Some(rest.split_once("</p>")?.0.to_string())
}

/// What `#who` shows once the page hydrated, and the page's errors.
async fn hydrated_who(base: &str) -> (String, Vec<String>) {
    let page = Page::open(&format!("{base}/")).await;
    let hydrated = r#"document.getElementById("who") && self.__TSR_ROUTER__ && document.readyState === "complete""#;
    assert!(
        page.poll(hydrated, Duration::from_secs(60)).await,
        "the page never hydrated: {:?}",
        page.errors()
    );
    // Late hydration errors surface after the first paint.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let who: String = page
        .eval(r#"document.getElementById("who").textContent"#)
        .await;
    let errors = page.errors();
    page.close().await;
    (who, errors)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_aliased_import_renders_the_module_vite_renders() {
    let Some(app) = alias_app("alias-order") else {
        return;
    };
    let root = &app.0;
    for (name, _, want) in CONFIGS {
        let config = format!("vite.{name}.config.ts");
        let vite = ViteDev::start(root, &config);
        let theirs = server_who(&vite.get("/"));
        drop(vite);
        assert_eq!(
            theirs.as_deref(),
            Some(*want),
            "vite dev, {name}: the test's premise"
        );

        let _ = std::fs::remove_dir_all(root.join(".oj-cache"));
        let dev = Server::oj_dev_with_args(root, &["--config", &config], &[]);
        let (status, html) = dev.request("GET", "/", &[]);
        assert_eq!(
            (status, server_who(&html)),
            (200, theirs.clone()),
            "oj dev vs vite dev, {name}: the server render\n{}",
            dev.output()
        );
        if !browser::skip() {
            let (who, errors) = hydrated_who(&dev.url("")).await;
            assert_eq!(who, *want, "oj dev, {name}: the hydrated page");
            assert_eq!(errors, Vec::<String>::new(), "oj dev, {name}: page errors");
        }
    }
}

const CLSX_INDEX: &str = r#"import { createFileRoute } from "@tanstack/react-router";
import clsx from "clsx";

export const Route = createFileRoute("/")({
  component: () => <p id="who">{clsx("pkg")}</p>,
});
"#;

// With neither vite-tsconfig-paths nor `resolve.tsconfigPaths`, Vite's dev
// server applies no tsconfig `paths`: a `paths` key named like an installed
// package leaves the package, on the server and once the page hydrates. oj's
// client bundle went through rolldown's resolver, which applies `paths`
// natively ahead of packages, so it took the shim.
#[tokio::test(flavor = "multi_thread")]
async fn a_paths_key_named_like_a_package_leaves_the_package_without_the_plugin() {
    let Some(app) = alias_app("paths-neither") else {
        return;
    };
    let root = &app.0;
    std::fs::write(root.join("src/routes/index.tsx"), CLSX_INDEX).unwrap();
    std::fs::write(
        root.join("src/clsx-shim.ts"),
        "export default function clsx(_: string) { return \"shim\"; }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tsconfig.json"),
        r#"{ "compilerOptions": { "jsx": "react-jsx", "module": "ESNext", "moduleResolution": "Bundler", "target": "ES2022", "strict": true, "skipLibCheck": true, "paths": { "clsx": ["./src/clsx-shim.ts"] } } }"#,
    )
    .unwrap();
    std::fs::write(root.join("vite.neither.config.ts"), config("{}")).unwrap();
    let config = "vite.neither.config.ts";
    let vite = ViteDev::start(root, config);
    let theirs = server_who(&vite.get("/"));
    drop(vite);
    assert_eq!(
        theirs.as_deref(),
        Some("pkg"),
        "vite dev: the test's premise"
    );

    let _ = std::fs::remove_dir_all(root.join(".oj-cache"));
    let dev = Server::oj_dev_with_args(root, &["--config", config], &[]);
    let (status, html) = dev.request("GET", "/", &[]);
    assert_eq!(
        (status, server_who(&html)),
        (200, theirs),
        "oj dev vs vite dev: the server render\n{}",
        dev.output()
    );
    if !browser::skip() {
        let (who, errors) = hydrated_who(&dev.url("")).await;
        assert_eq!(who, "pkg", "oj dev: the hydrated page");
        assert_eq!(errors, Vec::<String>::new(), "oj dev: page errors");
    }
}

const PLUGIN_INDEX: &str = r#"import { createFileRoute } from "@tanstack/react-router";
import { x } from "@/x";

export const Route = createFileRoute("/")({
  component: () => <p id="who">{x}</p>,
});
"#;

// With vite-tsconfig-paths, `@/*` goes before an exact `@/x` key: the server
// render and the hydrated page take `src/x.ts`. oj's client bundle went
// through rolldown's resolver, which takes the exact key first, so the page
// hydrated with `src/a.ts`.
/// The alias app with vite-tsconfig-paths listed ahead of `tanstackStart`
/// (given `start_options`), an exact `@/x` key beside `@/*`, and a page
/// importing `@/x`; None when the plugin is not installed in the fixture.
fn paths_plugin_app(name: &str, start_options: &str) -> Option<start_app::App> {
    let app = alias_app(name)?;
    let root = &app.0;
    if !root.join("node_modules/vite-tsconfig-paths").exists() {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "vite-tsconfig-paths is not installed in the fixture"
        );
        return None;
    }
    std::fs::write(root.join("src/routes/index.tsx"), PLUGIN_INDEX).unwrap();
    std::fs::write(root.join("src/a.ts"), "export const x = \"exact-key\";\n").unwrap();
    std::fs::write(root.join("src/x.ts"), "export const x = \"star\";\n").unwrap();
    std::fs::write(
        root.join("tsconfig.json"),
        r#"{ "compilerOptions": { "jsx": "react-jsx", "module": "ESNext", "moduleResolution": "Bundler", "target": "ES2022", "strict": true, "skipLibCheck": true, "paths": { "@/x": ["./src/a.ts"], "@/*": ["./src/*"] } } }"#,
    )
    .unwrap();
    std::fs::write(
        root.join("vite.plugin.config.ts"),
        format!(
            r#"import {{ tanstackStart }} from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import tsConfigPaths from "vite-tsconfig-paths";
import {{ defineConfig }} from "vite";

export default defineConfig({{
  plugins: [tsConfigPaths(), tanstackStart({start_options}), react()],
}});
"#
        ),
    )
    .unwrap();
    Some(app)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_client_takes_the_plugins_paths_order_like_the_server() {
    let Some(app) = paths_plugin_app("paths-plugin", "") else {
        return;
    };
    let root = &app.0;
    let config = "vite.plugin.config.ts";
    let vite = ViteDev::start(root, config);
    let theirs = server_who(&vite.get("/"));
    drop(vite);
    assert_eq!(
        theirs.as_deref(),
        Some("star"),
        "vite dev: the test's premise"
    );

    let _ = std::fs::remove_dir_all(root.join(".oj-cache"));
    let dev = Server::oj_dev_with_args(root, &["--config", config], &[]);
    let (status, html) = dev.request("GET", "/", &[]);
    assert_eq!(
        (status, server_who(&html)),
        (200, theirs),
        "oj dev vs vite dev: the server render\n{}",
        dev.output()
    );
    if !browser::skip() {
        let (who, errors) = hydrated_who(&dev.url("")).await;
        assert_eq!(who, "star", "oj dev: the hydrated page");
        assert_eq!(errors, Vec::<String>::new(), "oj dev: page errors");
    }
}

// The same app with the hardened import protection boots with no plugin
// host (the Rust reader reads the config, vite-tsconfig-paths listed): oj
// stands in for the plugin, in its order, for the server render and the
// client bundle. The premise is the test above's: `vite dev` renders "star".
#[tokio::test(flavor = "multi_thread")]
async fn the_plugins_paths_order_holds_with_no_plugin_host() {
    let Some(app) = paths_plugin_app(
        "paths-plugin-no-host",
        "{ importProtection: { behavior: \"error\" } }",
    ) else {
        return;
    };
    let root = &app.0;
    let config = "vite.plugin.config.ts";
    let _ = std::fs::remove_dir_all(root.join(".oj-cache"));
    let dev = Server::oj_dev_with_args(root, &["--config", config], &[]);
    let (status, html) = dev.request("GET", "/", &[]);
    assert_eq!(
        (status, server_who(&html).as_deref()),
        (200, Some("star")),
        "oj dev on no host: the server render\n{}",
        dev.output()
    );
    assert!(
        dev.logs("(none active; served natively)"),
        "a plugin host ran:\n{}",
        dev.output()
    );
    if !browser::skip() {
        let (who, errors) = hydrated_who(&dev.url("")).await;
        assert_eq!(who, "star", "oj dev on no host: the hydrated page");
        assert_eq!(
            errors,
            Vec::<String>::new(),
            "oj dev on no host: page errors"
        );
    }
}

// Vite's reloadOnTsconfigChange: a `tsconfig.json` edit invalidates every
// environment's module graph, so a module whose file did not change
// resolves its imports again under the new `paths`. The server render and
// the client bundle follow a new `@/*` target with the importer untouched.
#[tokio::test(flavor = "multi_thread")]
async fn a_tsconfig_paths_edit_reaches_the_render_without_touching_the_importer() {
    let Some(app) = paths_plugin_app(
        "paths-plugin-tsconfig-edit",
        "{ importProtection: { behavior: \"error\" } }",
    ) else {
        return;
    };
    let root = &app.0;
    std::fs::create_dir_all(root.join("src/alt")).unwrap();
    std::fs::write(
        root.join("src/alt/x.ts"),
        "export const x = \"alt-star\";\n",
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(root.join(".oj-cache"));
    let dev = Server::oj_dev_with_args(root, &["--config", "vite.plugin.config.ts"], &[]);
    let (status, html) = dev.request("GET", "/", &[]);
    assert_eq!(
        (status, server_who(&html).as_deref()),
        (200, Some("star")),
        "the server render before the edit\n{}",
        dev.output()
    );
    std::fs::write(
        root.join("tsconfig.json"),
        concat!(
            r#"{ "compilerOptions": { "jsx": "react-jsx", "module": "ESNext", "#,
            r#""moduleResolution": "Bundler", "target": "ES2022", "strict": true, "#,
            r#""skipLibCheck": true, "#,
            r#""paths": { "@/x": ["./src/a.ts"], "@/*": ["./src/alt/*"] } } }"#
        ),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut who = None;
    while Instant::now() < deadline {
        let (_, html) = dev.request("GET", "/", &[]);
        who = server_who(&html);
        if who.as_deref() == Some("alt-star") {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(
        who.as_deref(),
        Some("alt-star"),
        "the server render after the tsconfig edit, importer untouched\n{}",
        dev.output()
    );
    if !browser::skip() {
        let (who, errors) = hydrated_who(&dev.url("")).await;
        assert_eq!(who, "alt-star", "the hydrated page after the tsconfig edit");
        assert_eq!(
            errors,
            Vec::<String>::new(),
            "page errors after the tsconfig edit"
        );
    }
}

/// The watcher events a plugin's listener heard, `event file-name` per line,
/// for the files named `note*`.
fn heard(log: &Path) -> Vec<String> {
    let mut lines: Vec<String> = std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

// A plugin listening on the dev server watcher hears each change once, as
// under Vite's chokidar (the specific event, then "all").
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_watcher_listener_hears_start_dev_changes_as_in_vite() {
    let Some(app) = alias_app("watcher-listener") else {
        return;
    };
    let root = &app.0;
    let log = root.join("heard.log");
    std::fs::write(
        root.join("vite.listen.config.ts"),
        format!(
            r#"import fs from "node:fs";
import path from "node:path";
import {{ tanstackStart }} from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import {{ defineConfig }} from "vite";

const src = (p: string) => path.resolve(__dirname, "src", p);
const listen = {{
  name: "listen",
  configureServer(server) {{
    fs.appendFileSync({log:?}, "configureServer\n");
    const note = (event, file) => {{
      if (path.basename(file).startsWith("note")) fs.appendFileSync({log:?}, `${{event}} ${{path.basename(file)}}\n`);
    }};
    server.watcher.on("change", (file) => note("change", file));
    server.watcher.on("add", (file) => note("add", file));
    server.watcher.on("all", (event, file) => note(`all:${{event}}`, file));
  }},
}};

export default defineConfig({{
  resolve: {{ alias: {{ "@": src("") }} }},
  plugins: [listen, tanstackStart(), react()],
}});
"#
        ),
    )
    .unwrap();
    std::fs::write(root.join("src/note.txt"), "one\n").unwrap();
    let config = "vite.listen.config.ts";
    let edit = || {
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(root.join("src/note.txt"), "two\n").unwrap();
        std::fs::write(root.join("src/note-new.txt"), "new\n").unwrap();
    };
    let want = [
        "add note-new.txt",
        "all:add note-new.txt",
        "all:change note.txt",
        "change note.txt",
        "configureServer",
    ];
    let wait = || {
        let deadline = Instant::now() + Duration::from_secs(20);
        while heard(&log).len() < want.len() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        std::thread::sleep(Duration::from_millis(1000));
        heard(&log)
    };

    let vite = ViteDev::start(root, config);
    vite.get("/");
    edit();
    let theirs = wait();
    drop(vite);
    assert_eq!(theirs, want, "vite dev: the test's premise");

    let _ = std::fs::remove_file(&log);
    let _ = std::fs::remove_file(root.join("src/note-new.txt"));
    std::fs::write(root.join("src/note.txt"), "one\n").unwrap();
    let _ = std::fs::remove_dir_all(root.join(".oj-cache"));
    let dev = Server::oj_dev_with_args(root, &["--config", config], &[]);
    let (status, _) = dev.request("GET", "/", &[]);
    assert_eq!(status, 200, "oj dev\n{}", dev.output());
    edit();
    assert_eq!(wait(), theirs, "oj dev vs vite dev\n{}", dev.output());
}
