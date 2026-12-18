// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The server environment @cloudflare/vite-plugin creates renders through
//! Vite's module runner in workerd. The plugin host rewrites that
//! environment's modules for the runner itself (oj_compiler::ssr, through the
//! ctx RPC) in place of Vite's `ssrTransform`, so a render of `/` from
//! workerd runs on the native rewrite's output: a module it left unrewritten
//! would fail the runner on its `import` statements. The runner workerd runs
//! is the plugin's copy with its cache revalidation off until a hot update
//! (plugin-host.mjs `patchModuleRunner`), and a hot update still reaches it.

#[allow(dead_code)]
mod start_app;

use std::path::Path;
use std::time::{Duration, Instant};

use start_app::{
    about_route_with_virtual_import, cloudflare_app, cloudflare_config, filtered_plugins_config,
    worker_render, worker_safe_index, Server,
};

/// The fixture as a Cloudflare app: the plugin rendering a plain `/` from
/// workerd.
fn prepare(root: &Path) {
    worker_safe_index(root);
    cloudflare_config(root, "oj-start-fixture");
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

/// The document came from the worker: oj marks a document the plugin
/// middleware answered (the Cloudflare plugin's, dispatching to workerd) for
/// the page's own HMR, and a render oj's engine made instead carries no mark.
/// A plugin whose `configureServer` threw is skipped in Start mode, and then
/// no middleware answers: that line names the usual cause.
fn assert_worker_served(body: &str, log: &str) {
    assert!(
        !log.contains("configureServer(vite-plugin-cloudflare:dev) skipped"),
        "the Cloudflare plugin's configureServer was skipped, so nothing rendered from workerd:\n{log}"
    );
    assert!(
        body.contains("data-oj-hmr=\"page\""),
        "the document was not the worker's (oj's engine rendered it):\n{body}\n{log}"
    );
}

#[test]
fn a_worker_render_runs_on_the_native_runner_transform() {
    let Some(cf) = cloudflare_app("native-runner") else {
        return;
    };
    let root = cf.app.0.clone();
    prepare(&root);
    let server = boot(&root);

    let (status, body) = worker_render(&server, "/", Duration::from_secs(60));
    let log = server.output();
    assert_eq!(status, 200, "the worker render failed:\n{body}\n{log}");
    assert_worker_served(&body, &log);
    assert!(
        body.contains("fixture-heading"),
        "the worker rendered something else:\n{body}"
    );
    assert!(
        log.contains("runner transform: native rewrite (ssr)"),
        "the ssr environment kept Vite's ssrTransform:\n{log}"
    );
    assert!(
        !log.contains("the module runner transform of"),
        "a module failed the native rewrite:\n{log}"
    );
    assert!(
        !log.contains("Parse failure:"),
        "Vite's own ssrTransform ran on a module:\n{log}"
    );

    // A second route: modules the first render did not reach go through the
    // same rewrite, and the runner keeps evaluating.
    let (status, body) = server.request("GET", "/about", &[]);
    assert_eq!(
        status,
        200,
        "the second worker render failed:\n{}",
        server.output()
    );
    assert_worker_served(&body, &server.output());
    assert!(body.contains("about-page-marker"), "{body}");
    assert!(
        log.contains("runner revalidation: off until a hot update"),
        "the runner workerd runs was not the patched one:\n{log}"
    );
    assert!(
        log.contains("runner static imports: prefetched"),
        "the runner's static-import prefetch did not apply:\n{log}"
    );

    // With the runner no longer asking the server about modules it holds, an
    // edit still reaches the next render: the hot update's payload advances
    // the runner's generation and invalidates the module.
    let about = root.join("src/routes/about.tsx");
    let source = std::fs::read_to_string(&about).unwrap();
    std::fs::write(
        &about,
        source.replace("about-page-marker", "about-page-edited"),
    )
    .unwrap();
    assert!(
        settles(Duration::from_secs(30), || {
            let (status, body) = server.request("GET", "/about", &[]);
            status == 200
                && body.contains("about-page-edited")
                && body.contains("data-oj-hmr=\"page\"")
        }),
        "the edit never reached the worker render:\n{}",
        server.output()
    );
}

/// A plugin's own `invalidateModule` sends the runner no payload: the
/// server dropped the module's transform result, so Vite's runner, asking on
/// every import, picked the new module up on the next render. The runner oj
/// hands over asks only across a generation, so the host advances it from
/// the invalidation itself. (An edit a plugin's `hotUpdate` filters out of the
/// update is the same path, but Start's import-protection hook puts the
/// changed file back, so an edit is no quiet invalidation under Start.)
#[test]
fn a_plugins_own_invalidation_still_reaches_the_worker() {
    let Some(cf) = cloudflare_app("native-runner-quiet") else {
        return;
    };
    let root = cf.app.0.clone();
    prepare(&root);
    // `virtual:quiet` reads a counter; GET /__quiet bumps it and invalidates
    // the module in the ssr environment, with no file event and no payload.
    let plugin = concat!(
        "    {\n",
        "      name: \"oj-test-quiet\",\n",
        "      resolveId(id) { if (id === \"virtual:quiet\") return \"\\0virtual:quiet\"; },\n",
        "      load(id) { if (id === \"\\0virtual:quiet\") return \"export const quiet = 'quiet-v\" + (globalThis.__quietState ??= 1) + \"'\"; },\n",
        "      configureServer(server) {\n",
        "        server.middlewares.use(\"/__quiet\", (_req, res) => {\n",
        "          globalThis.__quietState = (globalThis.__quietState ?? 1) + 1;\n",
        "          const graph = server.environments.ssr.moduleGraph;\n",
        "          const mod = graph.getModuleById(\"\\0virtual:quiet\");\n",
        "          if (mod) graph.invalidateModule(mod);\n",
        "          res.end(mod ? \"invalidated\" : \"no module\");\n",
        "        });\n",
        "      },\n",
        "    },\n",
        "    cloudflare(",
    );
    let config = std::fs::read_to_string(root.join("vite.config.ts")).unwrap();
    let edited = config.replacen("    cloudflare(", plugin, 1);
    assert_ne!(
        edited, config,
        "the prepared vite.config.ts changed shape; update this test"
    );
    std::fs::write(root.join("vite.config.ts"), edited).unwrap();
    let about = root.join("src/routes/about.tsx");
    let source = std::fs::read_to_string(&about).unwrap();
    let edited = source
        .replacen(
            "import { rootRoute } from \"./__root\";",
            "import { rootRoute } from \"./__root\";\nimport { quiet } from \"virtual:quiet\";",
            1,
        )
        .replacen(
            "<h1 className=\"fixture-heading\">about-page-marker</h1>",
            "<h1 className=\"fixture-heading\">about-page-marker</h1>\n      <p data-testid=\"quiet\">{quiet}</p>",
            1,
        );
    assert_ne!(
        edited, source,
        "the fixture's about.tsx changed shape; update this test"
    );
    std::fs::write(&about, edited).unwrap();
    let server = boot(&root);

    let (status, body) = worker_render(&server, "/about", Duration::from_secs(60));
    assert_eq!(
        status,
        200,
        "the worker render failed:\n{body}\n{}",
        server.output()
    );
    assert_worker_served(&body, &server.output());
    assert!(body.contains("quiet-v1"), "{body}");
    assert!(
        server
            .output()
            .contains("runner revalidation: off until a hot update"),
        "the runner workerd runs was not the patched one:\n{}",
        server.output()
    );

    let (status, body) = server.request("GET", "/__quiet", &[]);
    assert_eq!(
        (status, body.as_str()),
        (200, "invalidated"),
        "{}",
        server.output()
    );
    let (status, body) = server.request("GET", "/about", &[]);
    assert_eq!(status, 200, "{}", server.output());
    assert_worker_served(&body, &server.output());
    assert!(
        body.contains("quiet-v2"),
        "the invalidated module's new code did not reach the worker render:\n{body}\n{}",
        server.output()
    );
}

/// Whether `cond` holds within `wait`.
fn settles(wait: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + wait;
    while !cond() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    true
}

/// A plain `.js` module written without semicolons reaches the rewrite as it
/// is (Vite's oxc pass takes no `.js`), so the `;` the rewrite adds after a
/// directive and inside a function body is what keeps `'use strict'` and
/// `const x = 1` from calling the rewritten `(0, ns.shout)()` on the line
/// after them. Rendered through workerd, where the module's `.ts` neighbours
/// come re-printed with semicolons and cannot show it.
#[test]
fn a_semicolon_less_js_module_renders_from_the_worker() {
    let Some(cf) = cloudflare_app("native-runner-semis") else {
        return;
    };
    let root = cf.app.0.clone();
    prepare(&root);
    std::fs::write(
        root.join("src/lib/semis.js"),
        "'use strict'\nimport { shout } from './format'\nshout('top')\nexport function semiLess() {\n  const x = 1\n  shout('body')\n  return `semis:${x}:${shout('ok')}`\n}\n",
    )
    .unwrap();
    let about = root.join("src/routes/about.tsx");
    let source = std::fs::read_to_string(&about).unwrap();
    let edited = source
        .replacen(
            "import { rootRoute } from \"./__root\";",
            "import { rootRoute } from \"./__root\";\nimport { semiLess } from \"../lib/semis.js\";",
            1,
        )
        .replacen(
            "<h1 className=\"fixture-heading\">about-page-marker</h1>",
            "<h1 className=\"fixture-heading\">about-page-marker</h1>\n      <p data-testid=\"semis\">{semiLess()}</p>",
            1,
        );
    assert_ne!(
        edited, source,
        "the fixture's about.tsx changed shape; update this test"
    );
    std::fs::write(&about, edited).unwrap();
    let server = boot(&root);

    let (status, body) = worker_render(&server, "/about", Duration::from_secs(60));
    let log = server.output();
    assert_eq!(status, 200, "the worker render failed:\n{body}\n{log}");
    assert_worker_served(&body, &log);
    assert!(
        log.contains("runner transform: native rewrite (ssr)"),
        "the ssr environment kept Vite's ssrTransform:\n{log}"
    );
    assert!(
        body.contains("semis:1:OK!"),
        "the semicolon-less module's function did not run as written:\n{body}\n{log}"
    );
    assert!(
        !log.contains("the module runner transform of"),
        "a module failed the native rewrite:\n{log}"
    );
}

/// A file-routed app's routes split in oj's splitter for the worker: the
/// host's three `tanstack-router:code-splitter:*` plugins stand aside for
/// the environments the app's Vite runs there (plugin-host.mjs
/// `runnerRouteSplit`), as they do on oj's own pipeline. The map route's
/// component imports a browser-only library (it reads `window` as it
/// loads) under `ssr: false`: split, the library stays out of the worker's
/// module graph and every page renders; unsplit, the route tree's import of
/// the route evaluates it and every page answers 500.
#[test]
fn a_file_routed_apps_routes_split_in_ojs_splitter_for_the_worker() {
    let Some(cf) = cloudflare_app("native-split") else {
        return;
    };
    let root = cf.app.0.clone();
    prepare(&root);
    let routes = root.join("src/routes");
    std::fs::remove_dir_all(&routes).unwrap();
    std::fs::create_dir_all(&routes).unwrap();
    std::fs::write(
        routes.join("__root.tsx"),
        concat!(
            "import { createRootRoute, HeadContent, Outlet, Scripts } from \"@tanstack/react-router\";\n",
            "\n",
            "export const Route = createRootRoute({\n",
            "  head: () => ({ meta: [{ title: \"split routes\" }] }),\n",
            "  component: RootComponent,\n",
            "});\n",
            "\n",
            "function RootComponent() {\n",
            "  return (\n",
            "    <html lang=\"en\">\n",
            "      <head>\n",
            "        <HeadContent />\n",
            "      </head>\n",
            "      <body>\n",
            "        <Outlet />\n",
            "        <Scripts />\n",
            "      </body>\n",
            "    </html>\n",
            "  );\n",
            "}\n",
        ),
    )
    .unwrap();
    std::fs::write(
        routes.join("index.tsx"),
        concat!(
            "import { createFileRoute } from \"@tanstack/react-router\";\n",
            "\n",
            "export const Route = createFileRoute(\"/\")({\n",
            "  component: Home,\n",
            "});\n",
            "\n",
            "function Home() {\n",
            "  return <h1 className=\"fixture-heading\">split-home-marker</h1>;\n",
            "}\n",
        ),
    )
    .unwrap();
    std::fs::write(
        routes.join("map.tsx"),
        concat!(
            "import { createFileRoute } from \"@tanstack/react-router\";\n",
            "import { mapLabel } from \"../lib/browser-map\";\n",
            "\n",
            "export const Route = createFileRoute(\"/map\")({\n",
            "  ssr: false,\n",
            "  component: MapPage,\n",
            "});\n",
            "\n",
            "function MapPage() {\n",
            "  return <p id=\"map\">{mapLabel()}</p>;\n",
            "}\n",
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib/browser-map.ts"),
        "const agent = window.navigator.userAgent;\n\nexport const mapLabel = () => (agent ? \"browser-map-loaded\" : \"no agent\");\n",
    )
    .unwrap();
    std::fs::write(root.join("src/routeTree.ts"), "export {};\n").unwrap();
    std::fs::write(
        root.join("src/router.tsx"),
        concat!(
            "import { createRouter } from \"@tanstack/react-router\";\n",
            "import { routeTree } from \"./routeTree.gen\";\n",
            "\n",
            "export function getRouter() {\n",
            "  return createRouter({ routeTree });\n",
            "}\n",
        ),
    )
    .unwrap();
    let server = boot(&root);

    let (status, body) = worker_render(&server, "/", Duration::from_secs(60));
    let log = server.output();
    assert_eq!(status, 200, "the worker render failed:\n{body}\n{log}");
    assert_worker_served(&body, &log);
    assert!(body.contains("split-home-marker"), "{body}");
    assert!(
        log.contains("runner route splitter: native"),
        "the host kept the package's splitter plugins for the runner environments:\n{log}"
    );
    assert!(
        !log.contains("the module runner transform of"),
        "a module failed the native rewrite:\n{log}"
    );

    // The map page: its route renders without its component on the server,
    // and the browser-only library never loads there.
    let (status, body) = server.request("GET", "/map", &[]);
    let log = server.output();
    assert_eq!(status, 200, "the map render failed:\n{body}\n{log}");
    assert_worker_served(&body, &log);
    assert!(!body.contains("browser-map-loaded"), "{body}");
    assert!(
        !log.contains("window is not defined"),
        "the browser-only library loaded in the worker:\n{log}"
    );
}

/// Start's import protection for the worker's environment is oj's own
/// port (plugin-host.mjs `runnerImportProtection`, the `importProtection`
/// ctx RPC), in place of the package's two plugins: a route that imports a
/// `*.client.*` file is served the mock under Start's default `"mock"`
/// behavior, with the package's warning, and the file never evaluates in
/// the worker.
#[test]
fn a_file_routed_apps_server_imports_are_checked_by_ojs_import_protection() {
    let Some(cf) = cloudflare_app("native-import-check") else {
        return;
    };
    let root = cf.app.0.clone();
    prepare(&root);
    let routes = root.join("src/routes");
    std::fs::remove_dir_all(&routes).unwrap();
    std::fs::create_dir_all(&routes).unwrap();
    std::fs::write(
        routes.join("__root.tsx"),
        concat!(
            "import { createRootRoute, HeadContent, Outlet, Scripts } from \"@tanstack/react-router\";\n",
            "\n",
            "export const Route = createRootRoute({\n",
            "  head: () => ({ meta: [{ title: \"checked imports\" }] }),\n",
            "  component: RootComponent,\n",
            "});\n",
            "\n",
            "function RootComponent() {\n",
            "  return (\n",
            "    <html lang=\"en\">\n",
            "      <head>\n",
            "        <HeadContent />\n",
            "      </head>\n",
            "      <body>\n",
            "        <Outlet />\n",
            "        <Scripts />\n",
            "      </body>\n",
            "    </html>\n",
            "  );\n",
            "}\n",
        ),
    )
    .unwrap();
    std::fs::write(
        routes.join("index.tsx"),
        concat!(
            "import { createFileRoute } from \"@tanstack/react-router\";\n",
            "import { secretLabel } from \"../lib/secret.client\";\n",
            "\n",
            "export const Route = createFileRoute(\"/\")({\n",
            "  component: Home,\n",
            "});\n",
            "\n",
            "function Home() {\n",
            "  return (\n",
            "    <button type=\"button\" onClick={() => alert(secretLabel())}>\n",
            "      import-check-home\n",
            "    </button>\n",
            "  );\n",
            "}\n",
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib/secret.client.ts"),
        concat!(
            "console.log(\"secret-client-evaluated\");\n",
            "\n",
            "export const secretLabel = () => \"browser-only secret\";\n",
        ),
    )
    .unwrap();
    std::fs::write(root.join("src/routeTree.ts"), "export {};\n").unwrap();
    std::fs::write(
        root.join("src/router.tsx"),
        concat!(
            "import { createRouter } from \"@tanstack/react-router\";\n",
            "import { routeTree } from \"./routeTree.gen\";\n",
            "\n",
            "export function getRouter() {\n",
            "  return createRouter({ routeTree });\n",
            "}\n",
        ),
    )
    .unwrap();
    let server = boot(&root);

    let (status, body) = worker_render(&server, "/", Duration::from_secs(60));
    let log = server.output();
    assert_eq!(status, 200, "the worker render failed:\n{body}\n{log}");
    assert_worker_served(&body, &log);
    assert!(body.contains("import-check-home"), "{body}");
    assert!(
        log.contains("runner import protection: native"),
        "the host kept the package's import protection plugins for the runner environments:\n{log}"
    );
    // The violation, as the package's plugin warns about it, and the mock in
    // place of the file.
    assert!(
        log.contains("[import-protection] Import denied in server environment"),
        "no violation was reported:\n{log}"
    );
    assert!(
        log.contains("Denied by file pattern: **/*.client.*"),
        "{log}"
    );
    assert!(log.contains("Importer: src/routes/index.tsx"), "{log}");
    assert!(
        !log.contains("secret-client-evaluated"),
        "the denied file evaluated in the worker:\n{log}"
    );
}

/// A server function call as a browser makes it (a same-origin fetch, with
/// the `Sec-Fetch-Site` a browser sends and Start's CSRF middleware reads
/// ahead of the `Origin`, which the worker compares with the URL it sees
/// behind the proxy), retried while the ssr environment's optimizer reloads
/// over a dependency the call's provider module discovered (see
/// [`worker_render`]).
fn first_call(server: &Server, id: &str) -> (u16, String) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (status, body) = server.request(
            "POST",
            &format!("/_serverFn/{id}"),
            &[
                ("Origin", server.url("")),
                ("Sec-Fetch-Site", "same-origin".into()),
                ("x-tsr-serverFn", "true".into()),
            ],
        );
        if status != 500 || Instant::now() > deadline {
            return (status, body);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The worker's modules compile Start's functions through oj's passes in
/// place of the package's compiler: a route's loader calls a server function
/// (the ssr caller stub, through Start's dev resolver, into the provider
/// module), reads an isomorphic and a server-only function on the server's
/// side, and renders a `<ClientOnly>` whose children never evaluate in the
/// worker; a call by Start's dev id, as the browser makes it, is validated
/// by oj's answer and runs. The provider module imports a `*.client.*` file
/// for a handler: Start's compiler reads the module ahead of its transform
/// (the lookup query), whose imports are not checked, and the provider's own
/// transform resolves the import for real, so import protection reports it
/// and the file never evaluates in the worker.
#[test]
fn a_file_routed_apps_start_functions_compile_through_ojs_passes() {
    let Some(cf) = cloudflare_app("native-start-compile") else {
        return;
    };
    let root = cf.app.0.clone();
    prepare(&root);
    let routes = root.join("src/routes");
    std::fs::remove_dir_all(&routes).unwrap();
    std::fs::create_dir_all(&routes).unwrap();
    std::fs::write(
        routes.join("__root.tsx"),
        concat!(
            "import { createRootRoute, HeadContent, Outlet, Scripts } from \"@tanstack/react-router\";\n",
            "\n",
            "export const Route = createRootRoute({\n",
            "  head: () => ({ meta: [{ title: \"compiled functions\" }] }),\n",
            "  component: RootComponent,\n",
            "});\n",
            "\n",
            "function RootComponent() {\n",
            "  return (\n",
            "    <html lang=\"en\">\n",
            "      <head>\n",
            "        <HeadContent />\n",
            "      </head>\n",
            "      <body>\n",
            "        <Outlet />\n",
            "        <Scripts />\n",
            "      </body>\n",
            "    </html>\n",
            "  );\n",
            "}\n",
        ),
    )
    .unwrap();
    std::fs::write(
        routes.join("index.tsx"),
        concat!(
            "import { ClientOnly, createFileRoute } from \"@tanstack/react-router\";\n",
            "import { getCount } from \"../lib/count.functions\";\n",
            "import { Heavy } from \"../lib/heavy\";\n",
            "import { serverSecret, whichSide } from \"../lib/sides\";\n",
            "\n",
            "export const Route = createFileRoute(\"/\")({\n",
            "  loader: async () => ({ count: await getCount(), side: whichSide(), secret: serverSecret() }),\n",
            "  component: Home,\n",
            "});\n",
            "\n",
            "function Home() {\n",
            "  const { count, side, secret } = Route.useLoaderData();\n",
            "  return (\n",
            "    <main>\n",
            "      <p id=\"count\">{count}</p>\n",
            "      <p id=\"side\">{side}</p>\n",
            "      <p id=\"secret\">{secret}</p>\n",
            "      <ClientOnly fallback={<p>fallback-shown</p>}>\n",
            "        <Heavy />\n",
            "      </ClientOnly>\n",
            "    </main>\n",
            "  );\n",
            "}\n",
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib/count.functions.ts"),
        concat!(
            "import { createServerFn } from \"@tanstack/react-start\";\n",
            "\n",
            "import { browserLabel } from \"./label.client\";\n",
            "import { stamp } from \"./stamp\";\n",
            "\n",
            "let calls = 0;\n",
            "\n",
            "export const getCount = createServerFn({ method: \"GET\" }).handler(async () => {\n",
            "  calls += 1;\n",
            "  return `count-${calls}-${stamp()}`;\n",
            "});\n",
            "\n",
            "export const echo = createServerFn({ method: \"POST\" }).handler(async () => {\n",
            "  if (calls < 0) browserLabel();\n",
            "  return \"echo-called\";\n",
            "});\n",
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib/stamp.ts"),
        "export const stamp = () => \"stamped\";\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib/label.client.ts"),
        concat!(
            "console.log(\"label-client-evaluated\");\n",
            "\n",
            "export const browserLabel = () => \"browser label\";\n",
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib/sides.ts"),
        concat!(
            "import { createIsomorphicFn, createServerOnlyFn } from \"@tanstack/react-start\";\n",
            "\n",
            "export const whichSide = createIsomorphicFn()\n",
            "  .server(() => \"side-server\")\n",
            "  .client(() => \"side-client\");\n",
            "\n",
            "export const serverSecret = createServerOnlyFn(() => \"secret-from-server\");\n",
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib/heavy.tsx"),
        concat!(
            "console.log(\"heavy-evaluated\");\n",
            "\n",
            "export const Heavy = () => <b>heavy</b>;\n",
        ),
    )
    .unwrap();
    std::fs::write(root.join("src/routeTree.ts"), "export {};\n").unwrap();
    std::fs::write(
        root.join("src/router.tsx"),
        concat!(
            "import { createRouter } from \"@tanstack/react-router\";\n",
            "import { routeTree } from \"./routeTree.gen\";\n",
            "\n",
            "export function getRouter() {\n",
            "  return createRouter({ routeTree });\n",
            "}\n",
        ),
    )
    .unwrap();
    let server = boot(&root);

    let (status, body) = worker_render(&server, "/", Duration::from_secs(60));
    let log = server.output();
    assert_eq!(status, 200, "the worker render failed:\n{body}\n{log}");
    assert_worker_served(&body, &log);
    assert!(
        log.contains("runner start compiler: native"),
        "the host kept the package's compiler for the runner environments:\n{log}"
    );
    // The count is whatever the loader reached: the optimizer's reload
    // render ([`worker_render`]) may have called the function before.
    assert!(
        body.contains("<p id=\"count\">count-") && body.contains("-stamped</p>"),
        "the loader's call:\n{body}\n{log}"
    );
    assert!(
        body.contains("side-server") && !body.contains("side-client"),
        "the isomorphic function's side:\n{body}"
    );
    assert!(body.contains("secret-from-server"), "{body}");
    assert!(body.contains("fallback-shown"), "{body}");
    assert!(
        !log.contains("heavy-evaluated"),
        "the <ClientOnly> children evaluated in the worker:\n{log}"
    );
    // The call a browser makes, under the id Start's own compiler gives the
    // function: the dev resolver validates it and imports the provider.
    let id = oj_compiler::server_fns::vite_dev_server_fn_id("src/lib/count.functions.ts", "echo");
    let (status, body) = first_call(&server, &id);
    assert!(
        status == 200 && body.contains("echo-called"),
        "the server function answered {status} {body:?}\n{}",
        server.output()
    );
    assert!(
        !server.output().contains("Invalid server function ID"),
        "{}",
        server.output()
    );
    // The provider's import of the browser-only file: reported from the
    // provider's own transform (the lookup copy's imports are not checked),
    // and the mock in its place.
    let log = server.output();
    assert!(
        log.contains("[import-protection] Import denied in server environment")
            && log.contains("Importer: src/lib/count.functions.ts"),
        "the provider's denied import went unreported:\n{log}"
    );
    assert!(
        !log.contains("label-client-evaluated"),
        "the denied file evaluated in the worker:\n{log}"
    );
}

/// When every plugin of the worker's environment filters its hooks, the
/// host answers the runner's module fetches itself (oj_server::runner_fetch,
/// through the `runnerFetch` RPCs): the file is read, compiled and rewritten
/// for the runner in Rust, with the plugin container asked only for the bare
/// specifiers. A render of `/` runs on those modules, a second route's
/// modules come the same way, and an edit still reaches the next render.
/// The fixture's own config keeps the path off: its probe plugins hook every
/// module, so Vite's `fetchModule` keeps answering there.
#[test]
fn a_worker_render_fetches_its_modules_from_the_native_path() {
    let Some(cf) = cloudflare_app("native-fetch") else {
        return;
    };
    let root = cf.app.0.clone();
    prepare(&root);
    filtered_plugins_config(&root);
    about_route_with_virtual_import(&root);
    let server = boot(&root);

    let (status, body) = worker_render(&server, "/", Duration::from_secs(60));
    let log = server.output();
    assert_eq!(status, 200, "the worker render failed:\n{body}\n{log}");
    assert_worker_served(&body, &log);
    assert!(body.contains("index-page-marker"), "{body}");
    assert!(
        log.contains("runner fetch: native (ssr)"),
        "the ssr environment's fetches stayed Vite's:\n{log}"
    );
    assert!(
        log.contains("runner fetch: native modules (ssr)"),
        "no module of the render came from the native fetch:\n{log}"
    );
    assert!(
        !log.contains("the module runner transform of"),
        "a module failed the native rewrite:\n{log}"
    );
    assert!(
        !log.contains("Parse failure:"),
        "Vite's own ssrTransform ran on a module:\n{log}"
    );

    let (status, body) = server.request("GET", "/about", &[]);
    assert_eq!(
        status,
        200,
        "the second worker render failed:\n{}",
        server.output()
    );
    assert_worker_served(&body, &server.output());
    assert!(body.contains("about-page-marker"), "{body}");
    // The loader's `import("virtual:fixture-probe")` went through the
    // plugin, by the url the native path wrote for it.
    assert!(
        body.contains("virtual-probe-marker"),
        "the dynamic import of the virtual module did not load:\n{body}\n{}",
        server.output()
    );
    // import.meta.env carries the value the config wrote into process.env
    // while it loaded, for a module compiled before the plugin host reported
    // its env.
    assert!(
        body.contains("from-config-env"),
        "the config's env write did not reach import.meta.env:\n{body}"
    );
    // The `.txt` import resolved `external: true` by the Cloudflare plugin
    // is a module of the environment, as Vite's import analysis has it.
    assert!(
        body.contains("text-module-marker"),
        "the text module did not load:\n{body}\n{}",
        server.output()
    );
    // The server function the route calls: Start's compile ran over the
    // module on the native path (the fixture's plugin core is one the dev
    // server compiles for).
    assert!(
        body.contains("server-fn-marker"),
        "the server function's answer did not render:\n{body}\n{}",
        server.output()
    );
    // An asset import with a query: resolved by the native path to the url
    // the asset pipeline then answers (a small SVG inlines).
    assert!(
        body.contains("class=\"fixture-logo\" src=\"/src/logo.svg\"")
            || body.contains("class=\"fixture-logo\" src=\"data:image/svg+xml"),
        "the ?url import did not resolve to the asset's url:\n{body}\n{}",
        server.output()
    );
    // The pages' own modules came from the native path (the phase line
    // names the first modules that take Vite's, and why: the fixture's
    // resolve-error.tsx does, for the import it cannot resolve).
    for route in ["/src/routes/about.tsx", "/src/routes/__root.tsx"] {
        assert!(
            !server
                .output()
                .contains(&format!("runner fetch: Vite's path for {route}")),
            "{route} took Vite's path:\n{}",
            server.output()
        );
    }

    let about = root.join("src/routes/about.tsx");
    let source = std::fs::read_to_string(&about).unwrap();
    std::fs::write(
        &about,
        source.replace("about-page-marker", "about-page-edited"),
    )
    .unwrap();
    assert!(
        settles(Duration::from_secs(30), || {
            let (status, body) = server.request("GET", "/about", &[]);
            status == 200
                && body.contains("about-page-edited")
                && body.contains("data-oj-hmr=\"page\"")
        }),
        "the edit never reached the worker render:\n{}",
        server.output()
    );
}

/// The fixture's stock config: a plugin with an unfiltered `load` hooks
/// every module, so the native fetch stays off for the environment and says
/// why, and the render is Vite's `fetchModule`'s.
#[test]
fn an_unfiltered_plugin_keeps_the_runner_fetches_vites() {
    let Some(cf) = cloudflare_app("native-fetch-off") else {
        return;
    };
    let root = cf.app.0.clone();
    prepare(&root);
    let server = boot(&root);

    let (status, body) = worker_render(&server, "/", Duration::from_secs(60));
    let log = server.output();
    assert_eq!(status, 200, "the worker render failed:\n{body}\n{log}");
    assert_worker_served(&body, &log);
    assert!(
        log.contains("runner fetch: Vite's (ssr:"),
        "the native fetch did not report staying off:\n{log}"
    );
    assert!(
        !log.contains("runner fetch: native modules"),
        "a module came from the native fetch under an unfiltered plugin:\n{log}"
    );
}
