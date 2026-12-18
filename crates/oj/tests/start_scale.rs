// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A TanStack Start app the size of a large product (hundreds of file
//! routes, a graph of about a thousand of its own modules), generated here,
//! booted by `oj dev`, rendered, edited and booted again. The fixture apps
//! have a handful of routes, so a cost that grows with the route count, or
//! a round trip paid once per module, passed them unseen.
//!
//! Two things are checked. What must hold whatever the build: the generated
//! route tree names every route, the server renders the home page, a deep
//! route, a dynamic one, a route behind a server function, one rendered
//! `data-only` and one not rendered at all; an edit to a route and one to a
//! component many routes share reach the next render; a second boot from
//! another shell session (other `TERM`, other agent pid) reads its config
//! from the cache, though the config spawned a child and so copied the whole
//! environment into its key; the server's memory stays in bounds. And the budgets:
//! how long the boot, the renders, the edits and the warm boot take, held
//! only by a release build (`cfg!(debug_assertions)` off), which is what CI
//! runs on main and what nightly runs; a debug build prints the numbers and
//! holds none. Every run prints its measurements as `[scale] <name> <ms>`
//! lines, the record to read a trend from.
//!
//! The second test is the same app on Cloudflare's Vite plugin, rendered by
//! Vite's module runner in workerd: the render's modules are fetched one
//! serial round trip at a time from the host's JavaScript thread, so this
//! is where a per-module cost shows first; its warm boot skips the server
//! dependency pre-seed as well.
//!
//! The fixture's `node_modules` must be installed (`npm ci --prefix
//! e2e/fixtures/start-app`, and `e2e/fixtures/cloudflare-deps` for the
//! worker test); without them the tests skip, unless `OJ_REQUIRE_FIXTURES`
//! is set.

#[allow(dead_code)]
mod start_app;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use start_app::{
    app, cloudflare_app, cloudflare_config, filtered_plugins_config, worker_render, Server, WAIT,
};

/// Leaf routes, `ROUTES_PER_SECTION` under each section layout.
const ROUTES: usize = 600;
const ROUTES_PER_SECTION: usize = 20;
/// Components the routes share, three per route; libraries behind them,
/// two per component, each a link in a chain.
const COMPONENTS: usize = 300;
const LIBS: usize = 40;

/// Wall-clock budgets, milliseconds, held by a release build. Wide: CI's
/// runners are shared and a budget that trips on a slow day teaches
/// nothing; a regression of the kind these guard against is a multiple, not
/// a fraction. Read the `[scale]` lines of a green run before tightening
/// one.
const BUDGET_COLD_SERVE_MS: u128 = 60_000;
const BUDGET_FIRST_RENDER_MS: u128 = 15_000;
const BUDGET_ROUTE_RENDER_MS: u128 = 10_000;
const BUDGET_EDIT_MS: u128 = 10_000;
const BUDGET_WARM_SERVE_MS: u128 = 20_000;
const BUDGET_WORKER_FIRST_RENDER_MS: u128 = 45_000;
const BUDGET_WORKER_ROUTE_RENDER_MS: u128 = 15_000;
/// Resident memory after the renders and the edits, kilobytes; held by
/// every build.
const BUDGET_RSS_KB: u64 = 2_500_000;

fn section(i: usize) -> usize {
    i / ROUTES_PER_SECTION
}

/// The route's URL: `/section<s>/item-<i>`, under its section's layout.
fn route_path(i: usize) -> String {
    format!("/section{}/item-{i}", section(i))
}

fn route_file(i: usize) -> String {
    format!("src/routes/section{}/item-{i}.tsx", section(i))
}

/// What a route's component renders: the marker the renders look for.
fn route_marker(i: usize) -> String {
    format!("route-{i}-marker")
}

/// The three components a route renders.
fn components_of(i: usize) -> [usize; 3] {
    [
        i % COMPONENTS,
        (i * 3 + 1) % COMPONENTS,
        (i * 5 + 2) % COMPONENTS,
    ]
}

fn component_imports(i: usize) -> String {
    let mut out = String::new();
    for c in components_of(i) {
        writeln!(
            out,
            "import {{ C{c} }} from \"../../scale/components/C{c}\";"
        )
        .unwrap();
    }
    out
}

fn component_uses(i: usize) -> String {
    components_of(i)
        .iter()
        .map(|c| format!("      <C{c} n={{{i}}} />\n"))
        .collect()
}

/// A leaf route. Every tenth takes a shape a product app has: a route not
/// rendered on the server, one rendered `data-only`, one whose loader is a
/// server function, one with `head()`.
fn route_source(i: usize) -> String {
    let path = route_path(i);
    let marker = route_marker(i);
    let imports = component_imports(i);
    let uses = component_uses(i);
    let next = route_path((i + 1) % ROUTES);
    match i % 10 {
        1 => format!(
            r#"import {{ createFileRoute }} from "@tanstack/react-router";
{imports}
export const Route = createFileRoute("{path}")({{
  ssr: false,
  component: Page,
}});

function Page() {{
  return (
    <main>
      <h1 className="fixture-heading" id="route-marker">{marker}</h1>
{uses}    </main>
  );
}}
"#
        ),
        2 => format!(
            r#"import {{ createFileRoute }} from "@tanstack/react-router";
{imports}
export const Route = createFileRoute("{path}")({{
  ssr: "data-only",
  loader: () => ({{ label: "data-{i}" }}),
  component: Page,
}});

function Page() {{
  const {{ label }} = Route.useLoaderData();
  return (
    <main>
      <h1 className="fixture-heading" id="route-marker">{marker} {{label}}</h1>
{uses}    </main>
  );
}}
"#
        ),
        3 => format!(
            r#"import {{ createFileRoute }} from "@tanstack/react-router";
import {{ getF{i} }} from "../../scale/fns/f{i}.functions";
{imports}
export const Route = createFileRoute("{path}")({{
  loader: () => getF{i}(),
  component: Page,
}});

function Page() {{
  const {{ value }} = Route.useLoaderData();
  return (
    <main>
      <h1 className="fixture-heading" id="route-marker">{marker} {{value}}</h1>
{uses}    </main>
  );
}}
"#
        ),
        4 => format!(
            r#"import {{ createFileRoute, Link }} from "@tanstack/react-router";
{imports}
export const Route = createFileRoute("{path}")({{
  head: () => ({{ meta: [{{ title: "item {i}" }}] }}),
  component: Page,
}});

function Page() {{
  return (
    <main>
      <h1 className="fixture-heading" id="route-marker">{marker}</h1>
{uses}      <Link to="{next}">next</Link>
    </main>
  );
}}
"#
        ),
        _ => format!(
            r#"import {{ createFileRoute, Link }} from "@tanstack/react-router";
{imports}
export const Route = createFileRoute("{path}")({{
  component: Page,
}});

function Page() {{
  return (
    <main>
      <h1 className="fixture-heading" id="route-marker">{marker}</h1>
{uses}      <Link to="{next}">next</Link>
    </main>
  );
}}
"#
        ),
    }
}

fn server_fn_source(i: usize) -> String {
    format!(
        r#"import {{ createServerFn }} from "@tanstack/react-start";

export const getF{i} = createServerFn({{ method: "GET" }}).handler(async () => ({{
  value: "fn-{i}",
}}));
"#
    )
}

fn component_source(i: usize) -> String {
    let a = i % LIBS;
    let b = (i * 7 + 3) % LIBS;
    format!(
        r#"import {{ l{a} }} from "../lib/l{a}";
import {{ l{b} }} from "../lib/l{b}";
import {{ Card }} from "../ui";

export function C{i}({{ n }}: {{ n: number }}) {{
  return <Card title="c{i}">{{l{a}(n) + l{b}(n)}}</Card>;
}}
"#
    )
}

fn lib_source(i: usize) -> String {
    if i == 0 {
        return "export function l0(n: number): number {\n  return n;\n}\n".to_string();
    }
    let p = i - 1;
    format!(
        "import {{ l{p} }} from \"./l{p}\";\n\nexport function l{i}(n: number): number {{\n  return l{p}(n) + {i};\n}}\n"
    )
}

const UI: &str = r#"import clsx from "clsx";
import type { ReactNode } from "react";

export function Card({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className={clsx("card", title)}>
      <h2>{title}</h2>
      <p>{children}</p>
    </section>
  );
}
"#;

const ROOT: &str = r#"import { createRootRoute, HeadContent, Outlet, Scripts } from "@tanstack/react-router";
import "../../styles/app.css";

export const Route = createRootRoute({
  head: () => ({ meta: [{ title: "scale fixture" }] }),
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

fn index_source() -> String {
    let links: String = (0..10)
        .map(|k| {
            let i = k * (ROUTES / 10);
            format!("      <Link to=\"{}\">item {i}</Link>\n", route_path(i))
        })
        .collect();
    format!(
        r#"import {{ createFileRoute, Link }} from "@tanstack/react-router";

export const Route = createFileRoute("/")({{
  component: Home,
}});

function Home() {{
  return (
    <main>
      <h1 className="fixture-heading" id="home">scale-home {ROUTES}</h1>
{links}    </main>
  );
}}
"#
    )
}

fn layout_source(s: usize) -> String {
    format!(
        r#"import {{ createFileRoute, Outlet }} from "@tanstack/react-router";

export const Route = createFileRoute("/section{s}")({{
  component: () => (
    <section>
      <p className="layout">section-{s}</p>
      <Outlet />
    </section>
  ),
}});
"#
    )
}

/// `src/routes/detail.$kind.$id.tsx`: a dot-form file with two dynamic
/// segments, read by the loader.
const DETAIL: &str = r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/detail/$kind/$id")({
  loader: ({ params }) => params,
  component: Detail,
});

function Detail() {
  const { kind, id } = Route.useLoaderData();
  return <p id="detail">{`detail-${kind}-${id}`}</p>;
}
"#;

const ROUTER: &str = r#"import { createRouter } from "@tanstack/react-router";
import { routeTree } from "./routeTree.gen";

export function getRouter() {
  return createRouter({ routeTree, defaultPreload: "intent" });
}
"#;

/// The fixture app made the large file-routed app: its routes replaced by
/// the generated ones, its router reading the generated tree, its config
/// spawning a process at load (as a config that asks git for the commit
/// does), which is what makes the config cache key read the environment as
/// a whole.
fn generate(root: &Path) {
    let routes = root.join("src/routes");
    std::fs::remove_dir_all(&routes).unwrap();
    let mut files: Vec<(PathBuf, String)> = vec![
        (routes.join("__root.tsx"), ROOT.to_string()),
        (routes.join("index.tsx"), index_source()),
        (routes.join("detail.$kind.$id.tsx"), DETAIL.to_string()),
        (root.join("src/routeTree.ts"), "export {};\n".to_string()),
        (root.join("src/router.tsx"), ROUTER.to_string()),
        (root.join("src/scale/ui.tsx"), UI.to_string()),
    ];
    for s in 0..ROUTES.div_ceil(ROUTES_PER_SECTION) {
        files.push((
            routes.join(format!("section{s}/route.tsx")),
            layout_source(s),
        ));
    }
    for i in 0..ROUTES {
        files.push((root.join(route_file(i)), route_source(i)));
        if i % 10 == 3 {
            files.push((
                root.join(format!("src/scale/fns/f{i}.functions.ts")),
                server_fn_source(i),
            ));
        }
    }
    for c in 0..COMPONENTS {
        files.push((
            root.join(format!("src/scale/components/C{c}.tsx")),
            component_source(c),
        ));
    }
    for l in 0..LIBS {
        files.push((root.join(format!("src/scale/lib/l{l}.ts")), lib_source(l)));
    }
    for (path, body) in files {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    let config = root.join("vite.config.ts");
    let source = std::fs::read_to_string(&config).unwrap();
    assert!(
        source.contains("import { defineConfig } from \"vite\";"),
        "the fixture's vite.config.ts changed shape; update this test\n{source}"
    );
    let source = source.replacen(
        "import { defineConfig } from \"vite\";",
        "import { defineConfig } from \"vite\";\nimport { execFileSync } from \"node:child_process\";\nexecFileSync(\"git\", [\"--version\"]);",
        1,
    );
    std::fs::write(config, source).unwrap();
}

/// Milliseconds since the epoch, for the `[oj-phase]` lines' stamps.
fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

/// The stamp of the `[oj-phase]` line labelled `label`.
fn phase_at(output: &str, label: &str) -> Option<u128> {
    output.lines().find_map(|line| {
        let rest = line.strip_prefix("[oj-phase] ")?;
        let (ms, name) = rest.split_once(' ')?;
        (name == label).then(|| ms.parse().ok()).flatten()
    })
}

/// [`phase_at`] on the server's output, waited for: the phase lines come
/// on stderr and the banner the boot is waited on comes on stdout, read by
/// two threads, so the line can land a moment after the banner. The test
/// asks for the phase lines, so a missing one is a failure, not a fallback.
fn phase(dev: &Server, label: &str) -> u128 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(ms) = phase_at(&dev.output(), label) {
            return ms;
        }
        assert!(
            Instant::now() < deadline,
            "no `[oj-phase] <ms> {label}` line in the server's output\n{}",
            dev.output()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The measurements of one run, printed as `[scale] <name> <ms>` and
/// checked against the budgets by a release build.
struct Measures(Vec<(&'static str, u128, u128)>);

impl Measures {
    fn take(&mut self, name: &'static str, ms: u128, budget: u128) {
        eprintln!("[scale] {name} {ms}");
        self.0.push((name, ms, budget));
    }

    fn hold(&self) {
        if cfg!(debug_assertions) {
            eprintln!("[scale] debug build: the budgets are not applied");
            return;
        }
        let over: Vec<String> = self
            .0
            .iter()
            .filter(|(_, ms, budget)| ms > budget)
            .map(|(name, ms, budget)| format!("{name}: {ms} ms, budget {budget} ms"))
            .collect();
        assert!(over.is_empty(), "over budget:\n{}", over.join("\n"));
    }
}

/// The server's resident memory, kilobytes: `/proc` where there is one,
/// `ps` elsewhere. None when neither answers.
fn rss_kb(pid: u32) -> Option<u64> {
    if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
        return status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse().ok());
    }
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Requests `path` until a 200 whose body `ok` accepts, the time that took.
fn until_renders(
    dev: &Server,
    path: &str,
    wait: Duration,
    ok: impl Fn(&str) -> bool,
) -> Option<u128> {
    let start = Instant::now();
    let deadline = start + wait;
    loop {
        let (status, body) = dev.request("GET", path, &[]);
        if status == 200 && ok(&body) {
            return Some(start.elapsed().as_millis());
        }
        if Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A render the test asserts on: `path` answers 200 with `needle`.
fn renders(dev: &Server, path: &str, needle: &str) -> u128 {
    let start = Instant::now();
    let (status, body) = dev.request("GET", path, &[]);
    assert!(
        status == 200 && body.contains(needle),
        "GET {path}: {status}, no {needle:?} in the render\n{}\n{}",
        body.chars().take(2000).collect::<String>(),
        dev.output()
    );
    start.elapsed().as_millis()
}

/// The generated route tree names every route.
fn assert_route_tree(root: &Path) {
    let tree = std::fs::read_to_string(root.join("src/routeTree.gen.ts")).unwrap();
    let missing: Vec<String> = (0..ROUTES)
        .map(route_path)
        .chain(["/detail/$kind/$id".to_string()])
        .filter(|path| !tree.contains(&format!("'{path}'")))
        .collect();
    assert!(
        missing.is_empty(),
        "{} routes are missing from routeTree.gen.ts, {:?} first",
        missing.len(),
        missing.first()
    );
}

/// The renders every shape of route must give, and what they must not.
fn assert_renders(dev: &Server, m: &mut Measures, budget: u128) {
    let ms = renders(dev, &route_path(ROUTES - 5), &route_marker(ROUTES - 5));
    m.take("route render (deep)", ms, budget);
    let ms = renders(dev, "/detail/book/42", "detail-book-42");
    m.take("route render (dynamic)", ms, budget);
    let ms = renders(dev, &route_path(13), "fn-13");
    m.take("route render (server fn loader)", ms, budget);
    // The loader's value reaches the document in the dehydrated data; the
    // component's markup does not.
    let ms = renders(dev, &route_path(12), "data-12");
    m.take("route render (data-only)", ms, budget);
    let (status, body) = dev.request("GET", &route_path(11), &[]);
    assert!(
        status == 200 && !body.contains(&route_marker(11)),
        "GET {}: {status}; an `ssr: false` route rendered on the server\n{}",
        route_path(11),
        dev.output()
    );
    // The layout wraps its routes.
    let (_, body) = dev.request("GET", &route_path(0), &[]);
    assert!(
        body.contains("section-0") && body.contains(&route_marker(0)),
        "the section layout did not wrap its route:\n{body}"
    );
}

/// Route 7's marker once the test has edited the file.
fn edited_marker() -> String {
    "route-7-edited".to_string()
}

/// Edits route 7's marker in place.
fn edit_route(root: &Path) {
    let file = root.join(route_file(7));
    let source = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, source.replace(&route_marker(7), &edited_marker())).unwrap();
}

/// Edits a leaf route, then the `Card` every component renders (so every
/// route imports, through its components), and waits for each to reach the
/// render.
fn assert_edits(dev: &Server, root: &Path, m: &mut Measures) {
    edit_route(root);
    let ms = until_renders(dev, &route_path(7), WAIT, |body| {
        body.contains(&edited_marker())
    })
    .unwrap_or_else(|| panic!("the route edit never rendered\n{}", dev.output()));
    m.take("edit to render (route)", ms, BUDGET_EDIT_MS);

    let file = root.join("src/scale/ui.tsx");
    let source = std::fs::read_to_string(&file).unwrap();
    std::fs::write(
        &file,
        source.replace(
            r#"clsx("card", title)"#,
            r#"clsx("card", "card-edited", title)"#,
        ),
    )
    .unwrap();
    let ms = until_renders(dev, &route_path(0), WAIT, |body| {
        body.contains("card-edited")
    })
    .unwrap_or_else(|| panic!("the Card edit never rendered\n{}", dev.output()));
    m.take(
        "edit to render (module under every route)",
        ms,
        BUDGET_EDIT_MS,
    );
}

/// The server process alone (workerd is a child of its own).
fn assert_memory(dev: &Server) {
    let kb = rss_kb(dev.pid())
        .expect("the server's resident memory could not be read (no /proc, no ps)");
    eprintln!("[scale] rss kb {kb}");
    assert!(
        kb < BUDGET_RSS_KB,
        "the server holds {kb} kB after the renders and the edits (budget {BUDGET_RSS_KB})"
    );
}

/// A warm boot on the first boot's port (the cached config extraction is
/// keyed by it), from another shell session: it reads the config from the
/// cache. The extraction key holds every variable of the environment, since
/// the config spawned a child without an environment of its own (what a
/// config asking git for the commit does), less the shell session's; the
/// terminal's name and a coding agent's pid differ between the two boots.
fn warm_boot(
    root: &Path,
    port: u16,
    env: &[(&str, &str)],
    m: &mut Measures,
    name: &'static str,
) -> Server {
    let started = epoch_ms();
    let warm = Server::oj_dev_port(root, port, &[], env);
    let serving = phase(&warm, "serving");
    m.take(name, serving - started, BUDGET_WARM_SERVE_MS);
    assert_eq!(
        warm.port,
        port,
        "the warm boot moved to another port, so its extraction key is another\n{}",
        warm.output()
    );
    let out = warm.output();
    assert!(
        out.contains("vite-extract cache hit"),
        "the second boot, from another shell session, evaluated the config again:\n{out}"
    );
    warm
}

/// The first boot's shell session and the second's.
const SESSION_A: &[(&str, &str)] = &[
    ("DEBUG", "oj:boot"),
    ("TERM", "xterm-256color"),
    ("CLAUDE_PID", "1001"),
];
const SESSION_B: &[(&str, &str)] = &[
    ("DEBUG", "oj:boot"),
    ("TERM", "screen"),
    ("CLAUDE_PID", "2002"),
];

#[test]
fn a_product_sized_start_app_boots_renders_takes_edits_and_boots_warm() {
    let Some(app) = app("scale") else {
        return;
    };
    let root = app.0.clone();
    generate(&root);
    let mut m = Measures(Vec::new());

    let started = epoch_ms();
    let dev = Server::oj_dev_with(&root, SESSION_A);
    let port = dev.port;
    let serving = phase(&dev, "serving");
    m.take(
        "cold boot to serving",
        serving - started,
        BUDGET_COLD_SERVE_MS,
    );
    let tree = phase(&dev, "route tree ready") - phase(&dev, "start_dev begin");
    m.take("route tree generated", tree, BUDGET_COLD_SERVE_MS);

    let ms = renders(&dev, "/", &format!("scale-home {ROUTES}"));
    m.take("first render of /", ms, BUDGET_FIRST_RENDER_MS);
    assert_route_tree(&root);
    assert_renders(&dev, &mut m, BUDGET_ROUTE_RENDER_MS);
    assert_edits(&dev, &root, &mut m);
    assert_memory(&dev);
    drop(dev);

    let warm = warm_boot(&root, port, SESSION_B, &mut m, "warm boot to serving");
    let ms = renders(&warm, "/", &format!("scale-home {ROUTES}"));
    m.take("warm first render of /", ms, BUDGET_FIRST_RENDER_MS);
    let ms = renders(&warm, &route_path(7), &edited_marker());
    m.take("warm route render", ms, BUDGET_ROUTE_RENDER_MS);
    m.hold();
}

/// The document came from the worker: oj marks a document the plugin's
/// middleware answered (dispatching to workerd) for the page's own HMR.
const PAGE_MARK: &str = "data-oj-hmr=\"page\"";

/// A render from workerd the test asserts on, the time it took: the first
/// one after a boot waits out the ssr environment's dependency discovery
/// (see [`worker_render`]).
fn worker_renders(dev: &Server, path: &str, needle: &str) -> u128 {
    let start = Instant::now();
    let (status, body) = worker_render(dev, path, Duration::from_secs(120));
    assert!(
        status == 200 && body.contains(needle),
        "GET {path} from workerd: {status}, no {needle:?}\n{}\n{}",
        body.chars().take(2000).collect::<String>(),
        dev.output()
    );
    assert!(
        body.contains(PAGE_MARK),
        "the document was not the worker's (oj's engine rendered it):\n{}",
        dev.output()
    );
    start.elapsed().as_millis()
}

const WORKER: &[(&str, &str)] = &[
    ("WRANGLER_SEND_METRICS", "false"),
    ("CI", "1"),
    ("NO_COLOR", "1"),
];

fn worker_session(
    session: &'static [(&'static str, &'static str)],
) -> Vec<(&'static str, &'static str)> {
    WORKER.iter().chain(session).copied().collect()
}

#[test]
fn a_product_sized_start_app_renders_from_workerd_on_the_patched_runner() {
    let Some(cf) = cloudflare_app("scale-worker") else {
        return;
    };
    let root = cf.app.0.clone();
    generate(&root);
    cloudflare_config(&root, "oj-start-scale");
    // The fixture's probe plugins hook every module; a product's plugins
    // filter theirs, and the host answers the runner's fetches itself.
    filtered_plugins_config(&root);
    let mut m = Measures(Vec::new());

    let started = epoch_ms();
    let dev = Server::oj_dev_with(&root, &worker_session(SESSION_A));
    let port = dev.port;
    let serving = phase(&dev, "serving");
    m.take(
        "worker: cold boot to serving",
        serving - started,
        BUDGET_COLD_SERVE_MS,
    );

    let ms = worker_renders(&dev, "/", &format!("scale-home {ROUTES}"));
    m.take(
        "worker: first render of /",
        ms,
        BUDGET_WORKER_FIRST_RENDER_MS,
    );
    assert_route_tree(&root);
    let log = dev.output();
    assert!(
        !log.contains("configureServer(vite-plugin-cloudflare:dev) skipped"),
        "the Cloudflare plugin's configureServer was skipped:\n{log}"
    );
    for line in [
        "runner transform: native rewrite (ssr)",
        "runner revalidation: off until a hot update",
        "runner fetch: native modules (ssr)",
    ] {
        assert!(
            log.contains(line),
            "the worker render did not run on the host's runner work ({line:?}):\n{log}"
        );
    }
    assert!(
        !log.contains("Parse failure:"),
        "a module failed the native rewrite:\n{log}"
    );

    let ms = worker_renders(&dev, &route_path(ROUTES - 5), &route_marker(ROUTES - 5));
    m.take(
        "worker: route render (deep)",
        ms,
        BUDGET_WORKER_ROUTE_RENDER_MS,
    );
    let ms = worker_renders(&dev, &route_path(13), "fn-13");
    m.take(
        "worker: route render (server fn loader)",
        ms,
        BUDGET_WORKER_ROUTE_RENDER_MS,
    );
    let ms = worker_renders(&dev, "/detail/book/42", "detail-book-42");
    m.take(
        "worker: route render (dynamic)",
        ms,
        BUDGET_WORKER_ROUTE_RENDER_MS,
    );

    // An edit reaches the next worker render, the worker's and not oj's
    // engine's: the hot update's payload advances the runner's generation
    // and the module is fetched again.
    edit_route(&root);
    let ms = until_renders(&dev, &route_path(7), WAIT, |body| {
        body.contains(&edited_marker()) && body.contains(PAGE_MARK)
    })
    .unwrap_or_else(|| {
        panic!(
            "the route edit never rendered from workerd\n{}",
            dev.output()
        )
    });
    m.take("worker: edit to render (route)", ms, BUDGET_EDIT_MS);
    assert_memory(&dev);
    let first = dev.output();
    assert!(
        first.contains("deps preseed done"),
        "the first boot ran no dependency pre-seed, which the warm boot is to skip:\n{first}"
    );
    drop(dev);

    // The warm boot skips the server dependency pre-seed as well.
    let warm = warm_boot(
        &root,
        port,
        &worker_session(SESSION_B),
        &mut m,
        "worker: warm boot to serving",
    );
    assert!(
        warm.output().contains("deps preseed skipped (warm)"),
        "the second boot pre-seeded the dependencies again:\n{}",
        warm.output()
    );
    let ms = worker_renders(&warm, "/", &format!("scale-home {ROUTES}"));
    m.take(
        "worker: warm first render of /",
        ms,
        BUDGET_WORKER_FIRST_RENDER_MS,
    );
    m.hold();
}
