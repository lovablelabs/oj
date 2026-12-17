// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A worker's bindings reach a render from workerd under
//! @cloudflare/vite-plugin: `vars` from wrangler.jsonc, from the plugin's
//! `config` callback and from `.dev.vars`; a `services` binding to an
//! auxiliary worker of the same config; an `assets` binding with no
//! directory (the dev server's files); `nodejs_compat` with
//! `node:async_hooks` imported at run time; `cloudflare:workers` imported
//! statically and by a specifier Vite cannot see; the worker's own fetch of
//! its origin for a file under `public/`, which the plugin routes through
//! the dev server's middlewares. The server function
//! reading them is rewritten for the runner by oj's native transform, so a
//! builtin or external import it left in the wrong shape fails the render.
//! An edit to the server function keeps the bindings, and an edit to
//! `.dev.vars` or to the wrangler config, which the plugin answers with a
//! dev server restart, reaches the next render.

#[allow(dead_code)]
mod start_app;

use std::path::Path;
use std::time::{Duration, Instant};

use start_app::{cloudflare_app, cloudflare_config, worker_render, worker_safe_index, Server};

const WRANGLER: &str = r#"{
  "name": "oj-bindings-fixture",
  "main": "@tanstack/react-start/server-entry",
  "compatibility_date": "2025-09-01",
  "compatibility_flags": ["nodejs_compat"],
  "vars": { "EDITION": "wrangler-var" },
  "services": [{ "binding": "RESOLVER", "service": "resolver" }],
  "assets": { "binding": "ASSETS" }
}
"#;

const RESOLVER_WRANGLER: &str = r#"{
  "name": "resolver",
  "main": "./index.ts",
  "compatibility_date": "2025-09-01"
}
"#;

const RESOLVER: &str = r#"export default {
  fetch(request: Request): Response {
    return new Response("resolver-answer:" + new URL(request.url).pathname);
  },
};
"#;

/// The plugin's options: the auxiliary worker, a `config` callback adding a
/// var as a product app does, no inspector and no persisted state (the
/// tests run at once).
const PLUGIN_OPTIONS: &str = r#"cloudflare({
      viteEnvironment: { name: "ssr" },
      inspectorPort: false,
      persistState: false,
      auxiliaryWorkers: [{ configPath: "./resolver/wrangler.jsonc" }],
      config: () => ({ vars: { FROM_CALLBACK: "callback-var" } }),
    })"#;

fn server_fn(stamp: &str) -> String {
    format!(
        r#"import {{ createServerFn }} from "@tanstack/react-start";
import {{ getRequest }} from "@tanstack/react-start/server";
import {{ env }} from "cloudflare:workers";

type Fetcher = {{ fetch(input: string | URL): Promise<Response> }};
type Bindings = Record<string, string> & {{ RESOLVER: Fetcher; ASSETS: Fetcher }};

// The builtin by a specifier Vite does not see, as an app reads the env
// without binding its client bundle to the worker.
const dynamicImport = (specifier: string) => import(/* @vite-ignore */ specifier);

export const readBindings = createServerFn({{ method: "GET" }}).handler(async () => {{
  const bindings = env as unknown as Bindings;
  const dynamic = (await dynamicImport("cloudflare:workers")) as {{ env: Bindings }};
  const {{ AsyncLocalStorage }} = await import("node:async_hooks");
  const store = new AsyncLocalStorage<string>();
  const als = store.run("als-ok", () => store.getStore());
  const resolver = await (await bindings.RESOLVER.fetch("http://resolver/ping")).text();
  // The dev asset worker serves HTML alone; a fetch of the worker's own
  // origin goes through the dev server's middlewares to its files.
  const asset = await bindings.ASSETS.fetch(new URL("/binding-asset.html", "http://assets.local/"));
  const own = await fetch(new URL("/binding-asset.txt", getRequest().url));
  return {{
    edition: String(bindings.EDITION),
    callback: String(bindings.FROM_CALLBACK),
    devSecret: String(bindings.DEV_SECRET),
    dynamicEdition: String(dynamic.env.EDITION),
    als: String(als),
    resolver,
    asset: `${{asset.status}} ${{(await asset.text()).trim()}}`,
    own: `${{own.status}} ${{(await own.text()).trim()}}`,
    stamp: "{stamp}",
    // The browser's origin, as under Vite: not a loopback of oj's.
    origin: new URL(getRequest().url).origin,
  }};
}});
"#
    )
}

const ROUTE: &str = r#"import { createRoute } from "@tanstack/react-router";

import { rootRoute } from "./__root";
import { readBindings } from "../server/bindings";

export const bindingsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/bindings",
  loader: () => readBindings(),
  component: Bindings,
});

function Bindings() {
  const bindings = bindingsRoute.useLoaderData();
  return (
    <main>
      <h1 className="fixture-heading">bindings-page-marker</h1>
      <ul>
        {Object.entries(bindings).map(([key, value]) => (
          <li key={key}>{`${key}=${value}`}</li>
        ))}
      </ul>
    </main>
  );
}
"#;

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn prepare(root: &Path) {
    worker_safe_index(root);
    cloudflare_config(root, "oj-bindings-fixture");
    write(root, "wrangler.jsonc", WRANGLER);
    write(root, "resolver/wrangler.jsonc", RESOLVER_WRANGLER);
    write(root, "resolver/index.ts", RESOLVER);
    write(root, ".dev.vars", "DEV_SECRET=from-dev-vars\n");
    write(root, "public/binding-asset.txt", "asset-from-public\n");
    write(
        root,
        "public/binding-asset.html",
        "asset-html-from-public\n",
    );
    // Extensionless, a document-shaped url: oj asks the middlewares first.
    write(root, "public/rewritten", "public-not-the-worker\n");
    write(root, "src/server/bindings.ts", &server_fn("bindings-v1"));
    write(root, "src/routes/bindings.tsx", ROUTE);

    let config = std::fs::read_to_string(root.join("vite.config.ts")).unwrap();
    let edited = config.replacen(
        "cloudflare({ viteEnvironment: { name: \"ssr\" }, inspectorPort: false })",
        PLUGIN_OPTIONS,
        1,
    );
    assert_ne!(
        edited, config,
        "cloudflare_config changed its plugin call; update this test"
    );
    // A configureServer middleware rewriting a public file's url to a route.
    let edited = edited.replacen(
        "    cloudflare({",
        concat!(
            "    {\n",
            "      name: \"oj-test-rewrite\",\n",
            "      configureServer(server) {\n",
            "        server.middlewares.use((req, _res, next) => {\n",
            "          if (req.url === \"/rewritten\") req.url = \"/bindings\";\n",
            "          next();\n",
            "        });\n",
            "      },\n",
            "    },\n",
            "    cloudflare({",
        ),
        1,
    );
    assert!(
        edited.contains("oj-test-rewrite"),
        "the plugin call changed shape"
    );
    std::fs::write(root.join("vite.config.ts"), edited).unwrap();

    let tree = std::fs::read_to_string(root.join("src/routeTree.ts")).unwrap();
    let edited = tree
        .replacen(
            "import { indexRoute } from \"./routes/index\";",
            "import { indexRoute } from \"./routes/index\";\nimport { bindingsRoute } from \"./routes/bindings\";",
            1,
        )
        .replacen("addChildren([indexRoute, ", "addChildren([indexRoute, bindingsRoute, ", 1);
    assert!(
        edited.matches("bindingsRoute").count() == 2,
        "the fixture's routeTree.ts changed shape; update this test"
    );
    std::fs::write(root.join("src/routeTree.ts"), edited).unwrap();
}

fn boot(root: &Path) -> Server {
    Server::oj_dev_with(
        root,
        &[
            ("WRANGLER_SEND_METRICS", "false"),
            ("CI", "1"),
            ("NO_COLOR", "1"),
            ("DEBUG", "oj:boot"),
        ],
    )
}

/// The document came from the worker, and the server function's modules
/// went through the native rewrite.
fn assert_worker_render(body: &str, log: &str) {
    assert!(
        !log.contains("configureServer(vite-plugin-cloudflare:dev) skipped"),
        "the Cloudflare plugin's configureServer was skipped, so nothing rendered from workerd:\n{log}"
    );
    assert!(
        body.contains("data-oj-hmr=\"page\""),
        "the document was not the worker's (oj's engine rendered it):\n{body}\n{log}"
    );
    assert!(
        log.contains("runner transform: native rewrite (ssr)"),
        "the ssr environment kept Vite's ssrTransform:\n{log}"
    );
    assert!(
        !log.contains("the module runner transform of") && !log.contains("Parse failure:"),
        "a module failed the native rewrite:\n{log}"
    );
}

const BOUND: &[&str] = &[
    "edition=wrangler-var",
    "callback=callback-var",
    "devSecret=from-dev-vars",
    "dynamicEdition=wrangler-var",
    "als=als-ok",
    "resolver=resolver-answer:/ping",
    "asset=200 asset-html-from-public",
    "own=200 asset-from-public",
];

fn settles(wait: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    cond()
}

#[test]
fn every_binding_reaches_a_worker_render_and_survives_an_edit() {
    let Some(cf) = cloudflare_app("bindings") else {
        return;
    };
    let root = cf.app.0.clone();
    prepare(&root);
    let server = boot(&root);

    let (status, body) = worker_render(&server, "/bindings", Duration::from_secs(120));
    let log = server.output();
    assert_eq!(status, 200, "the worker render failed:\n{body}\n{log}");
    assert_worker_render(&body, &log);
    for needle in BOUND {
        assert!(
            body.contains(needle),
            "{needle} missing from the render:\n{body}\n{log}"
        );
    }
    assert!(body.contains("stamp=bindings-v1"), "{body}");
    assert!(
        body.contains(&format!("origin=http://127.0.0.1:{}<", server.port)),
        "the worker saw another origin than the browser's (port {}):\n{body}",
        server.port
    );
    // A browser's request for a file under `public/`: Vite's public
    // middleware serves it ahead of the plugin's catch-all into the worker.
    let (status, body) = server.request("GET", "/binding-asset.txt", &[]);
    assert_eq!(
        (status, body.trim()),
        (200, "asset-from-public"),
        "the public file went to the worker:\n{}",
        server.output()
    );
    // A public file's url a configureServer middleware rewrites away: Vite's
    // public middleware passes a url that names no file of its own, so the
    // worker answers (its 404 of the original url, which the plugin's
    // catch-all restores), and oj never serves the file.
    let (status, body) = server.request("GET", "/rewritten", &[]);
    assert!(
        body.contains("data-oj-hmr=\"page\"") && !body.contains("public-not-the-worker"),
        "the rewritten url was not the worker's answer ({status}):\n{body}"
    );
    // A client's own public-hit mark changes nothing: the worker renders.
    let (status, body) = server.request("GET", "/bindings", &[("x-oj-public-hit", "1".into())]);
    assert!(
        status == 200 && body.contains("data-oj-hmr=\"page\""),
        "a client's mark cut the walk short ({status}):\n{body}"
    );

    // An edit to the server function: the next render carries it, with the
    // bindings still bound.
    write(&root, "src/server/bindings.ts", &server_fn("bindings-v2"));
    assert!(
        settles(Duration::from_secs(30), || {
            let (status, body) = server.request("GET", "/bindings", &[]);
            status == 200
                && body.contains("stamp=bindings-v2")
                && body.contains("data-oj-hmr=\"page\"")
                && BOUND.iter().all(|n| body.contains(n))
        }),
        "the edit never reached the worker render with its bindings:\n{}\n{}",
        server.request("GET", "/bindings", &[]).1,
        server.output()
    );
}

/// The plugin restarts the dev server when `.dev.vars` or the wrangler
/// config changes; the next render reads the new values.
#[test]
fn an_edit_to_dev_vars_or_the_wrangler_config_reaches_the_next_render() {
    let Some(cf) = cloudflare_app("bindings-restart") else {
        return;
    };
    let root = cf.app.0.clone();
    prepare(&root);
    let server = boot(&root);
    let (status, body) = worker_render(&server, "/bindings", Duration::from_secs(120));
    assert_eq!(
        status,
        200,
        "the worker render failed:\n{body}\n{}",
        server.output()
    );
    assert!(body.contains("devSecret=from-dev-vars"), "{body}");

    write(&root, ".dev.vars", "DEV_SECRET=from-dev-vars-2\n");
    assert!(
        settles(Duration::from_secs(90), || {
            let (status, body) = server.request("GET", "/bindings", &[]);
            status == 200 && body.contains("devSecret=from-dev-vars-2")
        }),
        "the .dev.vars edit never reached the render:\n{}\n{}",
        server.request("GET", "/bindings", &[]).1,
        server.output()
    );

    write(
        &root,
        "wrangler.jsonc",
        &WRANGLER.replace("wrangler-var", "wrangler-var-2"),
    );
    assert!(
        settles(Duration::from_secs(90), || {
            let (status, body) = server.request("GET", "/bindings", &[]);
            status == 200
                && body.contains("edition=wrangler-var-2")
                && body.contains("devSecret=from-dev-vars-2")
                && body.contains("resolver=resolver-answer:/ping")
        }),
        "the wrangler.jsonc edit never reached the render:\n{}\n{}",
        server.request("GET", "/bindings", &[]).1,
        server.output()
    );
}
