// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The two code splitter options only Start's own splitter runs:
//! `codeSplittingOptions.splitBehavior`, a function of the route id that
//! picks a route's groupings, and `compilerPlugins`, hooks router-plugin
//! calls on the Babel AST of each route compile (how its framework
//! integrations add their pieces). Neither is data oj's splitter can read,
//! so a config setting either keeps Start's splitter trio and its router
//! generator on the plugin host, per environment, as under Vite, and oj's
//! splitter stands aside: the dev server and the build say so, the host
//! lists the plugins, the function's groupings decide which chunk a route's
//! loader lands in, and what the compiler plugin adds to a route reaches
//! the rendered page. The app is the Start fixture (see `start_app`) moved
//! to file-based routing, with the options in its config. Skips without the
//! fixture's install unless `OJ_REQUIRE_FIXTURES` is set.

#[allow(dead_code)]
mod start_app;

use std::path::Path;
use std::process::Command;

use start_app::{app, Server};

const ROOT: &str = r#"import { createRootRoute, HeadContent, Outlet, Scripts } from "@tanstack/react-router";

export const Route = createRootRoute({
  head: () => ({ meta: [{ title: "splitter options" }] }),
  component: RootComponent,
});

function RootComponent() {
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
}
"#;

const INDEX: &str = r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/")({
  component: () => <p id="home">home page</p>,
});
"#;

/// A route page: its loader's data and the `staticData.mark` the compiler
/// plugin adds to the route's options.
fn route(id: &str, loader_data: &str) -> String {
    format!(
        r#"import {{ createFileRoute }} from "@tanstack/react-router";

export const Route = createFileRoute("/{id}")({{
  loader: () => "{loader_data}",
  component: Page,
}});

function Page() {{
  const data = Route.useLoaderData();
  const mark = (Route.options.staticData as {{ mark?: string }} | undefined)?.mark ?? "no-mark";
  return <p id="{id}">{{`${{data}} ${{mark}}`}}</p>;
}}
"#
    )
}

const ROUTER: &str = r#"import { createRouter } from "@tanstack/react-router";
import { routeTree } from "./routeTree.gen";

export function getRouter() {
  return createRouter({ routeTree });
}
"#;

/// The fixture's `tanstackStart(...)` call, and what takes its place: the
/// same server entry, a `splitBehavior` grouping the `/grouped` route's
/// loader with its component (the others keep the default), and a compiler
/// plugin as router-plugin's framework integrations write them, adding
/// `staticData: { mark }` to every route's options on the Babel AST the
/// reference compile hands it (plain nodes, as @babel/types builds them).
const FIXTURE_START: &str = r#"tanstackStart({ server: { entry: "ssr-entry" } }),"#;
const START_WITH_OPTIONS: &str = r#"tanstackStart({
      server: { entry: "ssr-entry" },
      router: {
        codeSplittingOptions: {
          splitBehavior: ({ routeId }: { routeId: string }) =>
            routeId === "/grouped" ? [["component", "loader"]] : undefined,
          compilerPlugins: [markRouteOptions()],
        },
      },
    }),"#;
const MARK_PLUGIN: &str = r#"
function markRouteOptions() {
  const id = (name: string) => ({ type: "Identifier", name });
  const prop = (name: string, value: unknown) => ({
    type: "ObjectProperty", key: id(name), value, computed: false, shorthand: false,
  });
  return {
    name: "fixture-mark-route-options",
    onRouteOptions({ routeOptions }: { routeOptions: { properties: unknown[] } }) {
      routeOptions.properties.push(
        prop("staticData", {
          type: "ObjectExpression",
          properties: [prop("mark", { type: "StringLiteral", value: "compiler-plugin-mark" })],
        }),
      );
      return { modified: true };
    },
  };
}

export default defineConfig({"#;

fn options_app(name: &str) -> Option<start_app::App> {
    let app = app(name)?;
    let root = &app.0;
    let routes = root.join("src/routes");
    std::fs::remove_dir_all(&routes).unwrap();
    std::fs::create_dir_all(&routes).unwrap();
    std::fs::write(routes.join("__root.tsx"), ROOT).unwrap();
    std::fs::write(routes.join("index.tsx"), INDEX).unwrap();
    std::fs::write(
        routes.join("grouped.tsx"),
        route("grouped", "loader-in-the-split-module"),
    )
    .unwrap();
    std::fs::write(
        routes.join("plain.tsx"),
        route("plain", "loader-kept-with-the-route"),
    )
    .unwrap();
    std::fs::write(root.join("src/routeTree.ts"), "export {};\n").unwrap();
    std::fs::write(root.join("src/router.tsx"), ROUTER).unwrap();
    let config_file = root.join("vite.config.ts");
    let config = std::fs::read_to_string(&config_file).unwrap();
    assert!(
        config.contains(FIXTURE_START) && config.contains("\nexport default defineConfig({"),
        "the fixture's config changed shape:\n{config}"
    );
    std::fs::write(
        &config_file,
        config
            .replace(FIXTURE_START, START_WITH_OPTIONS)
            .replace("\nexport default defineConfig({", MARK_PLUGIN),
    )
    .unwrap();
    Some(app)
}

/// The line the dev server and the build print when the options keep the
/// splitting on the host.
const NOTE: &str =
    "codeSplittingOptions.splitBehavior and codeSplittingOptions.compilerPlugins set: \
                    the routes are split by Start's own code splitter on the plugin host";

/// The files under `dir` (recursively) whose text holds `needle`.
fn files_holding(dir: &Path, needle: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            out.extend(files_holding(&path, needle));
        } else if std::fs::read_to_string(&path).is_ok_and(|s| s.contains(needle)) {
            out.push(path.file_name().unwrap().to_string_lossy().into_owned());
        }
    }
    out
}

/// Both route pages render their loader's data and the compiler plugin's
/// mark: the host's splitter, with the plugin, compiled the routes on the
/// server as under Vite.
fn assert_pages_render(server: &Server) {
    for (path, text) in [
        (
            "/grouped",
            "loader-in-the-split-module compiler-plugin-mark",
        ),
        ("/plain", "loader-kept-with-the-route compiler-plugin-mark"),
    ] {
        let (status, body) = server.request("GET", path, &[]);
        assert!(
            status == 200 && body.contains(text),
            "{path} answered {status} without {text:?}: {body:?}\n{}",
            server.output()
        );
    }
}

#[test]
fn the_dev_server_runs_starts_splitter_on_the_host_for_the_options_only_it_runs() {
    let Some(app) = options_app("splitter-options-dev") else {
        return;
    };
    let dev = Server::oj_dev(&app.0);
    assert_pages_render(&dev);
    let out = dev.output();
    assert!(
        out.contains(NOTE),
        "the note is not in the boot's output:\n{out}"
    );
    // The host lists the splitter trio and the generator among its plugins.
    for plugin in [
        "tanstack:router-generator[pre]",
        "tanstack-router:code-splitter:compile-reference-file[pre]",
        "tanstack-router:code-splitter:compile-virtual-file[pre]",
        "tanstack-router:code-splitter:compile-shared-file[pre]",
    ] {
        assert!(out.contains(plugin), "{plugin} is not hosted:\n{out}");
    }
    // The containers that leave the framework's plugins out (the ssr one,
    // the client bundle's) keep the four and still drop the client route
    // tree plugin, which stays oj's own. (The dev server's own container
    // lists every plugin, as under Vite.)
    let leave_out: Vec<&str> = out
        .lines()
        .filter(|l| {
            l.contains("plugin(s) active for serve:") && !l.contains("tanstack-start-core:config")
        })
        .collect();
    assert!(
        !leave_out.is_empty(),
        "no leave-out container listed its plugins:\n{out}"
    );
    for line in leave_out {
        assert!(
            line.contains("tanstack:router-generator[pre]")
                && line.contains("tanstack-router:code-splitter:compile-shared-file[pre]")
                && !line.contains("tanstack-start:route-tree-client-plugin"),
            "{line}"
        );
    }
    // The host loads the Start plugin package, hooks and all: a stand-in
    // (plugins by name, no hooks) would list the splitters and split nothing.
    assert!(
        !out.contains("plugin host stands in for the Start plugin package"),
        "the host stood in for the package:\n{out}"
    );
}

#[test]
fn the_build_splits_by_the_functions_groupings_and_runs_the_compiler_plugin() {
    let Some(app) = options_app("splitter-options-build") else {
        return;
    };
    let root = &app.0;
    let _ = std::fs::remove_dir_all(root.join(".oj-cache"));
    let out = Command::new(env!("CARGO_BIN_EXE_oj"))
        .arg("build")
        .arg(root)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "oj build failed:\n{}\n{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        stderr.contains(NOTE),
        "the note is not in the build's output:\n{stderr}"
    );
    // `splitBehavior` grouped the /grouped route's loader with its
    // component, so it lands in the route's own chunk (named after the
    // route file, as Vite's build names it) on the client and the server;
    // the /plain route's loader stays with the route tree.
    for (dir, side) in [("dist/client", "client"), ("dist/chunks", "server")] {
        let grouped = files_holding(&root.join(dir), "loader-in-the-split-module");
        assert!(
            grouped.len() == 1 && grouped[0].starts_with("grouped-"),
            "the {side}'s grouped loader: {grouped:?}"
        );
        let plain = files_holding(&root.join(dir), "loader-kept-with-the-route");
        assert!(
            plain.len() == 1 && !plain[0].starts_with("plain-"),
            "the {side}'s plain loader: {plain:?}"
        );
        assert!(
            !files_holding(&root.join(dir), "compiler-plugin-mark").is_empty(),
            "the compiler plugin's mark is nowhere in the {side} build"
        );
    }
    let served = Server::node_server(root);
    assert_pages_render(&served);
}
