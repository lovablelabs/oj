// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Parity between oj's route tree generator (`oj_route_tree`) and the
//! `@tanstack/router-generator` an app actually installs, over real apps
//! and a corpus of layouts: every golden Start app
//! (crates/oj/tests/golden/start-*/app), the two Start fixtures, and the
//! cases under start_route_tree_parity/cases (their README says how each
//! is written). The crate's own parity test runs the package's fixtures
//! at one pinned version; this one runs the installed package, in a node
//! child, over an app's own routes and options, and compares every file
//! both generators leave behind (the tree, the route files whose
//! `createFileRoute` id was brought in line) byte for byte, with the
//! package's warnings, so a convention a real app uses, or a package bump
//! in a fixture's install, cannot drift from the port unnoticed. A case
//! says what to expect of it: the same output, the same error, a package
//! failure the port does not share, or a decline, the port handing the
//! run to the package on purpose.
//!
//! Each install's generator version must also sit inside the minors oj's
//! generator stands in for (`NATIVE_ROUTE_TREE_MINORS` in
//! crates/oj/src/start_dev.rs): a bump that leaves the gate makes a Start
//! app fall back to the package silently, and this test says so instead.
//! The canary fixture (`OJ_TANSTACK_CANARY_FIXTURE`, see tanstack_canary)
//! runs every app and case too: a router-generator inside the gate must
//! write what oj writes, one outside it has its differences reported, not
//! failed, since a Start app on it runs the package's generator.
//!
//! Needs the fixture installs (`npm ci --prefix e2e/fixtures/start-app` and
//! `--prefix e2e/fixtures/start-config-package`); skips without them unless
//! `OJ_REQUIRE_FIXTURES` is set.

mod tanstack_canary;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Map, Value};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// A fixture whose install holds the generator, or None (after saying why)
/// when it is not installed.
fn install(name: &str) -> Option<PathBuf> {
    let dir = repo().join("e2e/fixtures").join(name);
    if dir
        .join("node_modules/@tanstack/router-generator/package.json")
        .is_file()
    {
        return Some(dir);
    }
    assert!(
        std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
        "OJ_REQUIRE_FIXTURES is set but the {name} fixture is not installed"
    );
    eprintln!("skipping: npm ci --prefix e2e/fixtures/{name}");
    None
}

/// The router-generator version the gate reads for an app rooted at the
/// install: the root's own copy (start_dev's
/// `installed_router_generator_version` takes it first).
fn installed_version(install: &Path) -> String {
    let text = std::fs::read_to_string(
        install.join("node_modules/@tanstack/router-generator/package.json"),
    )
    .unwrap();
    let pkg: Value = serde_json::from_str(&text).unwrap();
    pkg["version"].as_str().unwrap().to_string()
}

/// `NATIVE_ROUTE_TREE_MINORS`, read off crates/oj/src/start_dev.rs: the
/// binary crate's constant is private, and a copy here would be the drift
/// this test exists to catch.
fn native_minors() -> std::ops::RangeInclusive<u64> {
    let source =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/start_dev.rs"))
            .unwrap();
    let pattern = r"const NATIVE_ROUTE_TREE_MINORS[^=]*=\s*(\d+)\.\.=(\d+);";
    let re = regex::Regex::new(pattern).unwrap();
    let caps = re
        .captures(&source)
        .expect("NATIVE_ROUTE_TREE_MINORS is declared as `<from>..=<to>` in start_dev.rs");
    caps[1].parse().unwrap()..=caps[2].parse().unwrap()
}

/// `native_route_tree_version` in start_dev.rs: a 1.x whose minor the gate
/// holds.
fn inside_gate(version: &str, minors: &std::ops::RangeInclusive<u64>) -> bool {
    let mut parts = version.split(['.', '-']).map(|p| p.parse::<u64>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(1), Some(minor)) => minors.contains(&minor),
        _ => false,
    }
}

/// An app's sources: no install, output or cache. A committed tree stays,
/// as it is what both generators start from.
fn copy_sources(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some("node_modules" | "dist" | ".oj-cache" | ".tanstack")
        ) {
            continue;
        }
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            copy_sources(&path, &to.join(&name));
        } else {
            std::fs::copy(&path, to.join(&name)).unwrap();
        }
    }
}

/// Every regular file under `root` (the linked node_modules and the
/// generator's temp dir left out), by path relative to it.
fn files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let name = entry.file_name();
            if path.is_symlink() || matches!(name.to_str(), Some("node_modules" | ".tanstack")) {
                continue;
            }
            if path.is_dir() {
                walk(&path, root, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(rel, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn first_difference(expected: &str, actual: &str) -> String {
    let e: Vec<&str> = expected.lines().collect();
    let a: Vec<&str> = actual.lines().collect();
    let n = e.len().max(a.len());
    for i in 0..n {
        if e.get(i) != a.get(i) {
            let from = i.saturating_sub(2);
            let mut out = format!("first difference at line {}:\n", i + 1);
            for j in from..(i + 3).min(n) {
                out.push_str(&format!(
                    "  {:>4} package: {}\n  {:>4}      oj: {}\n",
                    j + 1,
                    e.get(j).unwrap_or(&"<none>"),
                    j + 1,
                    a.get(j).unwrap_or(&"<none>")
                ));
            }
            return out;
        }
    }
    "identical lines, different bytes (line endings or final newline)".into()
}

/// What a case expects of the two generators.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Expect {
    /// Both generate the same files and warnings.
    Same,
    /// Both refuse the routes, with the same first line of error.
    Error,
    /// Both refuse the routes, each with its own text: the package's
    /// parser names a position oxc does not, or a missing file by
    /// another phrase. Printed, not compared.
    ErrorDiffers,
    /// The package fails where oj generates (a name the package's formatter
    /// cannot take, a `null` its schema rejects, a backslash it reads as a
    /// Windows separator): oj staying up is the better outcome.
    PackageFails,
    /// oj declines the run (`oj_route_tree::Error::Unsupported`) and the
    /// package generates in its place; what the package writes is not
    /// compared.
    Declined,
}

impl Expect {
    fn parse(text: &str) -> Expect {
        match text {
            "same" => Expect::Same,
            "error" => Expect::Error,
            "error_differs" => Expect::ErrorDiffers,
            "package_fails" => Expect::PackageFails,
            "declined" => Expect::Declined,
            other => panic!(
                "a case expects {other:?}: same, error, error_differs, package_fails or declined"
            ),
        }
    }
}

struct Job {
    id: String,
    install: PathBuf,
    /// The copy the installed package runs on, and oj's.
    package_root: PathBuf,
    oj_root: PathBuf,
    expect: Expect,
}

/// A warning's text with the app's root taken out, so the two copies'
/// messages compare.
fn without_root(message: &str, root: &Path) -> String {
    message.replace(&root.to_string_lossy().into_owned(), "<root>")
}

/// A default route file for a case's route named `rel` alone: a stale id
/// for the generator to bring in line (a lazy route by its name).
fn default_route_file(rel: &str) -> String {
    let lazy =
        rel.ends_with(".lazy.tsx") || rel.ends_with(".lazy.ts") || rel.ends_with(".lazy.jsx");
    let factory = if lazy {
        "createLazyFileRoute"
    } else {
        "createFileRoute"
    };
    format!(
        "import {{ {factory} }} from '@tanstack/react-router'\n\nexport const Route = \
         {factory}('/stale')({{\n  component: () => <div>{rel}</div>,\n}})\n"
    )
}

const DEFAULT_ROOT_ROUTE: &str =
    "import { createRootRoute, Outlet } from '@tanstack/react-router'\n\
export const Route = createRootRoute({ component: () => <Outlet /> })\n";

/// A case as the specs under start_route_tree_parity/cases write it: the
/// `tanstackStart()` options, the tsr.config.json, the route files (null
/// for the default one), the other files, whether the default root route
/// is written.
struct Case {
    name: String,
    expect: Expect,
    start: Value,
    tsr: Option<Value>,
    root: bool,
    routes: Vec<(String, Option<String>)>,
    files: Vec<(String, String)>,
}

impl Case {
    fn from_spec(name: &str, spec: &Value) -> Case {
        let strings = |key: &str| -> Vec<(String, Option<String>)> {
            spec[key]
                .as_object()
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| (k.clone(), v.as_str().map(str::to_string)))
                        .collect()
                })
                .unwrap_or_default()
        };
        Case {
            name: name.to_string(),
            expect: Expect::parse(spec["expect"].as_str().unwrap_or("same")),
            start: spec
                .get("start")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
            tsr: spec.get("tsr").cloned(),
            root: spec["root"].as_bool().unwrap_or(true),
            routes: strings("routes"),
            files: strings("files")
                .into_iter()
                .map(|(k, v)| (k, v.expect("a case's file holds its text")))
                .collect(),
        }
    }

    /// The case's sources written under `dir`: the vite config calling
    /// `tanstackStart()` with the options as a literal (what the driver
    /// reads), the route files under the source and routes directories.
    fn write(&self, dir: &Path) {
        let src = self.start["srcDirectory"].as_str().unwrap_or("src");
        let routes_dir = self.start["router"]["routesDirectory"]
            .as_str()
            .unwrap_or("routes");
        let routes = dir.join(src).join(routes_dir);
        std::fs::create_dir_all(&routes).unwrap();
        let write = |path: PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            dir.join("package.json"),
            &format!(
                "{{ \"name\": \"case-{}\", \"private\": true, \"type\": \"module\" }}\n",
                self.name
            ),
        );
        write(
            dir.join("vite.config.ts"),
            &format!(
                "import {{ tanstackStart }} from \"@tanstack/react-start/plugin/vite\";\n\
                 import {{ defineConfig }} from \"vite\";\n\n\
                 export default defineConfig({{\n  plugins: [tanstackStart({})],\n}});\n",
                serde_json::to_string_pretty(&self.start).unwrap()
            ),
        );
        if let Some(tsr) = &self.tsr {
            write(
                dir.join("tsr.config.json"),
                &format!("{}\n", serde_json::to_string_pretty(tsr).unwrap()),
            );
        }
        if self.root && !self.routes.iter().any(|(rel, _)| rel == "__root.tsx") {
            write(routes.join("__root.tsx"), DEFAULT_ROOT_ROUTE);
        }
        for (rel, text) in &self.routes {
            let text = text.clone().unwrap_or_else(|| default_route_file(rel));
            write(routes.join(rel), &text);
        }
        for (rel, text) in &self.files {
            write(dir.join(rel), text);
        }
    }
}

/// The header and footer entries of a `header_footer` spec, each a case
/// of its own under the default style and under double quotes with
/// semicolons (where Prettier restyles more), one case with every entry,
/// one with formatting off; an entry says under which styles the port
/// declines it (`never`, `double`, `always`).
fn header_footer_cases(name: &str, spec: &Value) -> Vec<Case> {
    let routes: Vec<(String, Option<String>)> = spec["routes"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().map(str::to_string)))
        .collect();
    let entries = |key: &str| -> Vec<(String, String)> {
        spec[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["text"].as_str().unwrap().to_string(),
                    e["declines"].as_str().unwrap_or("never").to_string(),
                )
            })
            .collect()
    };
    let header = entries("header");
    let footer = entries("footer");
    let double = serde_json::json!({ "quoteStyle": "double", "semicolons": true });
    let case = |suffix: String, expect: Expect, tsr: Value| Case {
        name: format!("{name}/{suffix}"),
        expect,
        start: serde_json::json!({}),
        tsr: Some(tsr),
        root: true,
        routes: routes.clone(),
        files: Vec::new(),
    };
    let expect = |declines: &str, styled: bool| match declines {
        "always" => Expect::Declined,
        "double" if styled => Expect::Declined,
        _ => Expect::Same,
    };
    let mut cases = Vec::new();
    for (key, entries) in [
        ("routeTreeFileHeader", &header),
        ("routeTreeFileFooter", &footer),
    ] {
        for (i, (text, declines)) in entries.iter().enumerate() {
            let short = if key == "routeTreeFileHeader" {
                "h"
            } else {
                "f"
            };
            let mut plain = serde_json::json!({});
            plain[key] = serde_json::json!([text]);
            cases.push(case(format!("{short}{i}"), expect(declines, false), plain));
            let mut styled = double.clone();
            styled[key] = serde_json::json!([text]);
            cases.push(case(
                format!("{short}{i}/double"),
                expect(declines, true),
                styled,
            ));
        }
    }
    let all_header: Vec<&str> = header.iter().map(|(t, _)| t.as_str()).collect();
    let all_footer: Vec<&str> = footer.iter().map(|(t, _)| t.as_str()).collect();
    let any_declines = header.iter().chain(&footer).any(|(_, d)| d == "always");
    cases.push(case(
        "all".to_string(),
        if any_declines {
            Expect::Declined
        } else {
            Expect::Same
        },
        serde_json::json!({
            "routeTreeFileHeader": all_header,
            "routeTreeFileFooter": all_footer
        }),
    ));
    // Formatting off: every entry is pasted as written, none declines.
    cases.push(case(
        "all/unformatted".to_string(),
        Expect::Same,
        serde_json::json!({
            "routeTreeFileHeader": all_header,
            "routeTreeFileFooter": all_footer,
            "enableRouteTreeFormatting": false
        }),
    ));
    cases
}

/// An app of some 190 route files in the shapes a large app has (long
/// dot-form names with parameters, groups under pathless layouts, deep
/// directories with lazy indexes, route pieces, a splat, a server
/// route), under the default style, under double quotes with semicolons,
/// and without types with extensions kept.
fn big_app_cases() -> Vec<Case> {
    const WORDS: [&str; 12] = [
        "organizations",
        "projects",
        "environments",
        "deployments",
        "settings",
        "members",
        "billing",
        "invoices",
        "analytics",
        "dashboards",
        "reports",
        "integrations",
    ];
    let mut routes: Vec<(String, Option<String>)> = Vec::new();
    for i in 0..40 {
        let w = |k: usize| WORDS[(i + k) % 12];
        routes.push((
            format!("{}.${}Id.{}.${}Id.{}-{i}.tsx", w(0), w(0), w(1), w(2), w(3)),
            None,
        ));
    }
    for i in 0..30 {
        routes.push((
            format!("(group-{})/_layout-{}/section-{i}/index.tsx", i % 5, i % 3),
            None,
        ));
        routes.push((format!("(group-{})/_layout-{}.tsx", i % 5, i % 3), None));
    }
    for i in 0..20 {
        let dir = format!(
            "deep/level-one-{}/level-two-{}/level-three-{i}",
            i % 4,
            i % 5
        );
        routes.push((format!("{dir}/route.tsx"), None));
        routes.push((format!("{dir}/index.lazy.tsx"), None));
    }
    for i in 0..15 {
        routes.push((format!("piece-{i}.tsx"), None));
        routes.push((
            format!("piece-{i}.loader.tsx"),
            Some("export const loader = () => 1\n".into()),
        ));
        routes.push((
            format!("piece-{i}.component.tsx"),
            Some("export const component = () => null\n".into()),
        ));
        routes.push((
            format!("piece-{i}.errorComponent.tsx"),
            Some("export const errorComponent = () => null\n".into()),
        ));
    }
    routes.push(("index.tsx".into(), None));
    routes.push(("$.tsx".into(), None));
    routes.push((
        "api/very-long-api-route-name-for-server-handlers-only.ts".into(),
        Some(
            "import { createFileRoute } from '@tanstack/react-router'\n\
             export const Route = createFileRoute('/x')({ server: { handlers: { GET: () => \
             new Response('ok') } } })\n"
                .into(),
        ),
    ));
    [
        ("big-app", None),
        (
            "big-app/double",
            Some(serde_json::json!({ "quoteStyle": "double", "semicolons": true })),
        ),
        (
            "big-app/untyped",
            Some(serde_json::json!({ "disableTypes": true, "addExtensions": true })),
        ),
    ]
    .into_iter()
    .map(|(name, tsr)| Case {
        name: name.to_string(),
        expect: Expect::Same,
        start: serde_json::json!({}),
        tsr,
        root: true,
        routes: routes.clone(),
        files: Vec::new(),
    })
    .collect()
}

/// Every case: the specs under start_route_tree_parity/cases, by file
/// name, and the big app.
fn cases() -> Vec<Case> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/start_route_tree_parity/cases");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| {
            let name = e.ok()?.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".json").map(str::to_string)
        })
        .collect();
    names.sort();
    let mut cases = Vec::new();
    for name in &names {
        let text = std::fs::read_to_string(dir.join(format!("{name}.json"))).unwrap();
        let spec: Value =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}.json: {e}"));
        if spec["kind"].as_str() == Some("header_footer") {
            cases.extend(header_footer_cases(name, &spec));
        } else {
            cases.push(Case::from_spec(name, &spec));
        }
    }
    cases.extend(big_app_cases());
    cases
}

const STALE_IDS_APP: &[(&str, &str)] = &[
    (
        "package.json",
        "{ \"name\": \"stale-ids\", \"private\": true }\n",
    ),
    (
        "vite.config.ts",
        r#"import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [
    tanstackStart({
      srcDirectory: "src",
      router: { routeFileIgnorePattern: "\\.test\\." },
    }),
  ],
});
"#,
    ),
    (
        "src/routes/__root.tsx",
        r#"import { createRootRoute, Outlet } from "@tanstack/react-router";

export const Route = createRootRoute({
  component: () => <Outlet />,
});
"#,
    ),
    (
        "src/routes/index.tsx",
        r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute('/stale')({
  component: () => <p>home</p>,
});
"#,
    ),
    (
        "src/routes/coach.member.$memberId.tsx",
        r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/coach/member/$stale")({
  component: Coach,
});

function Coach() {
  const { memberId } = Route.useParams();
  return <p>{memberId}</p>;
}
"#,
    ),
    (
        "src/routes/posts/$postId.tsx",
        r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute(`/posts/$postId`)({
  loader: ({ params }) => params.postId,
});
"#,
    ),
    (
        "src/routes/posts/$postId.lazy.tsx",
        r#"import { createLazyFileRoute } from "@tanstack/react-router";

export const Route = createLazyFileRoute("/posts/$postId")({
  component: () => <p>post</p>,
});
"#,
    ),
    (
        "src/routes/(marketing)/about.tsx",
        r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/(marketing)/about-old")({
  component: () => <p>about</p>,
});
"#,
    ),
    (
        "src/routes/_shell.tsx",
        r#"import { createFileRoute, Outlet } from "@tanstack/react-router";

export const Route = createFileRoute('/_shell')({
  component: () => <Outlet />,
});
"#,
    ),
    (
        "src/routes/_shell/dashboard.tsx",
        r#"import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute('/dashboard')({
  component: () => <p>dashboard</p>,
});
"#,
    ),
    (
        "src/routes/notes.tsx",
        "export const notes = [\"not a route\"];\n",
    ),
    ("src/routes/-helper.ts", "export const helper = 1;\n"),
    (
        "src/routes/about.test.tsx",
        "export const Route = undefined;\n",
    ),
];

#[test]
fn ojs_generator_writes_what_the_installed_router_generator_writes() {
    let (Some(start_app), Some(config_package)) =
        (install("start-app"), install("start-config-package"))
    else {
        return;
    };
    let minors = native_minors();
    for install in [&start_app, &config_package] {
        let version = installed_version(install);
        assert!(
            inside_gate(&version, &minors),
            "{} installs @tanstack/router-generator {version}, outside the minors oj's generator \
             stands in for (1.{} through 1.{}): a Start app on it gets the package's generator; \
             check the port against this version and raise NATIVE_ROUTE_TREE_MINORS in \
             crates/oj/src/start_dev.rs",
            install.display(),
            minors.start(),
            minors.end()
        );
    }
    // The canary fixture, when a job names one: its generator runs every
    // app and case too; whether the gate admits its version is printed.
    let canary = tanstack_canary::fixture().filter(|dir| {
        if dir
            .join("node_modules/@tanstack/router-generator/package.json")
            .is_file()
        {
            true
        } else {
            eprintln!(
                "canary: {}: no @tanstack/router-generator installed, not run",
                tanstack_canary::versions(dir)
            );
            false
        }
    });

    // The apps: the golden Start apps and e2e/fixtures/start-app run under
    // the start-app install (they are staged on it) and under the config
    // package's, whose generator is a later patch; the config package app
    // under its own. The cases run under the config package's install.
    // Each also runs under the canary's.
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut apps: Vec<(String, PathBuf, Vec<&PathBuf>, Expect)> = Vec::new();
    let mut golden_cases: Vec<String> = std::fs::read_dir(&golden)
        .unwrap()
        .filter_map(|e| {
            let name = e.ok()?.file_name().to_string_lossy().into_owned();
            (name.starts_with("start-") && golden.join(&name).join("app").is_dir()).then_some(name)
        })
        .collect();
    golden_cases.sort();
    for case in &golden_cases {
        apps.push((
            format!("golden/{case}"),
            golden.join(case).join("app"),
            vec![&start_app, &config_package],
            Expect::Same,
        ));
    }
    apps.push((
        "fixtures/start-app".into(),
        start_app.clone(),
        vec![&start_app, &config_package],
        Expect::Same,
    ));
    apps.push((
        "fixtures/start-config-package".into(),
        config_package.clone(),
        vec![&config_package],
        Expect::Same,
    ));
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    // The committed apps' route files all carry their ids already, so the
    // generators rewrite none of them: one app of route files with stale,
    // missing and oddly quoted ids, in the shapes the Start tests build
    // (dot-form names with a `$` segment, a lazy route, a route group, a
    // file exporting no Route), makes the rewrite comparison mean
    // something.
    let stale = base.join("stale-ids");
    for (rel, text) in STALE_IDS_APP {
        let path = stale.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    apps.push((
        "synthesized/stale-ids".into(),
        stale,
        vec![&start_app, &config_package],
        Expect::Same,
    ));
    let cases = cases();
    let case_count = cases.len();
    for case in &cases {
        let dir = base.join("cases").join(case.name.replace('/', "__"));
        case.write(&dir);
        apps.push((
            format!("cases/{}", case.name),
            dir,
            vec![&config_package],
            case.expect,
        ));
    }

    let mut jobs: Vec<Job> = Vec::new();
    for (name, app, installs, expect) in &apps {
        let canary = canary.iter().collect::<Vec<_>>();
        for install in installs.iter().copied().chain(canary) {
            let id = format!(
                "{name} on {}",
                install.file_name().unwrap().to_string_lossy()
            );
            let dir = base.join(jobs.len().to_string());
            let package_root = dir.join("package");
            let oj_root = dir.join("oj");
            for root in [&package_root, &oj_root] {
                copy_sources(app, root);
                std::os::unix::fs::symlink(install.join("node_modules"), root.join("node_modules"))
                    .unwrap();
            }
            jobs.push(Job {
                id,
                install: install.clone(),
                package_root,
                oj_root,
                expect: *expect,
            });
        }
    }

    // The installed generators, one node process over every job.
    let jobs_json: Vec<Value> = jobs
        .iter()
        .map(|j| {
            serde_json::json!({
                "id": j.id,
                "root": j.package_root,
                "install": j.install,
            })
        })
        .collect();
    let jobs_path = base.join("jobs.json");
    let results_path = base.join("results.json");
    std::fs::write(&jobs_path, serde_json::to_vec(&jobs_json).unwrap()).unwrap();
    let driver =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/start_route_tree_parity/generate.mjs");
    let out = Command::new("node")
        .arg(&driver)
        .arg(&jobs_path)
        .arg(&results_path)
        .current_dir(&base)
        .output()
        .expect("node runs");
    assert!(
        out.status.success(),
        "the installed generator's driver failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let results: Vec<Value> =
        serde_json::from_slice(&std::fs::read(&results_path).unwrap()).unwrap();
    assert_eq!(results.len(), jobs.len());

    let no_route = regex::Regex::new(r#"Route file "([^"]+)" does not export a Route"#).unwrap();
    let mut failures: Vec<String> = Vec::new();
    let mut compared = 0usize;
    let mut canary_runs = (0usize, 0usize);
    let mut canary_failures: Vec<String> = Vec::new();
    for (job, result) in jobs.iter().zip(&results) {
        let id = &job.id;
        let on_canary = canary.as_deref() == Some(job.install.as_path());
        let failures_before = failures.len();
        assert_eq!(result["id"].as_str(), Some(id.as_str()));
        if let Some(why) = result["skipped"].as_str() {
            eprintln!("{id}: skipped ({why})");
            continue;
        }
        let Some(inline) = result["inline"].as_object() else {
            failures.push(format!(
                "{id}: the driver could not run the package's generator: {}",
                result["error"].as_str().unwrap_or("no inline config")
            ));
            continue;
        };
        // The version that ran is the one the gate reads: the root's copy.
        let ran = result["version"].as_str().unwrap_or("");
        let gated = installed_version(&job.install);
        if ran != gated {
            failures.push(format!(
                "{id}: the generator that ran is {ran}, the root's package.json says {gated}"
            ));
        }
        // oj's generator over its own copy, on the same options.
        let mut oj_inline: Map<String, Value> = inline.clone();
        for key in ["routesDirectory", "generatedRouteTree"] {
            let rel = inline[key].as_str().unwrap();
            oj_inline.insert(
                key.into(),
                Value::String(job.oj_root.join(rel).to_string_lossy().into_owned()),
            );
        }
        let oj_root = job.oj_root.to_string_lossy().into_owned();
        let package_error = result["error"].as_str();
        let (config, oj_result) = match oj_route_tree::Config::load(&oj_inline, &oj_root) {
            Ok(config) => {
                let result = oj_route_tree::generate(&oj_root, &config);
                (Some(config), result)
            }
            Err(error) => (
                None,
                Err(oj_route_tree::Failure {
                    error,
                    route_files: Vec::new(),
                    warnings: Vec::new(),
                }),
            ),
        };
        let declined = match &oj_result {
            Err(failure) => match &failure.error {
                oj_route_tree::Error::Unsupported(why) => Some(why.clone()),
                oj_route_tree::Error::Route(_) => None,
            },
            Ok(_) => None,
        };
        if job.expect == Expect::Declined {
            match declined {
                Some(why) => {
                    compared += 1;
                    eprintln!(
                        "{id}: oj declines ({why}); the package {}",
                        match package_error {
                            Some(e) => format!("fails: {}", e.lines().next().unwrap_or("")),
                            None => "generates".to_string(),
                        }
                    );
                }
                None => failures.push(format!(
                    "{id}: expected oj to decline the run, it {}",
                    match &oj_result {
                        Ok(_) => "generated".to_string(),
                        Err(f) => format!("failed: {f}"),
                    }
                )),
            }
            if on_canary {
                canary_runs.0 += 1;
                canary_runs.1 += (failures.len() == failures_before) as usize;
                canary_failures.extend(failures.drain(failures_before..));
            }
            continue;
        }
        if let Some(why) = declined {
            failures.push(format!(
                "{id}: oj declines the run ({why}); the package {}",
                match package_error {
                    Some(e) => format!("fails: {}", e.lines().next().unwrap_or("")),
                    None => "generates".to_string(),
                }
            ));
            continue;
        }
        if job.expect == Expect::PackageFails {
            match (package_error, &oj_result) {
                (Some(theirs), Ok(output)) => {
                    compared += 1;
                    eprintln!(
                        "{id}: the package fails ({}), oj writes {} bytes of tree",
                        without_root(theirs.lines().next().unwrap_or(""), &job.package_root),
                        output.route_tree.len()
                    );
                }
                (None, Ok(_)) => failures.push(format!(
                    "{id}: expected the package to fail where oj generates; both generate"
                )),
                (_, Err(failure)) => failures.push(format!(
                    "{id}: expected the package to fail where oj generates; oj fails: {failure}"
                )),
            }
            if on_canary {
                canary_runs.0 += 1;
                canary_runs.1 += (failures.len() == failures_before) as usize;
                canary_failures.extend(failures.drain(failures_before..));
            }
            continue;
        }
        let output = match (package_error, oj_result) {
            (Some(theirs), Err(failure)) => {
                for (path, text) in &failure.route_files {
                    std::fs::write(path, text).unwrap();
                }
                let theirs = without_root(theirs.lines().next().unwrap_or(""), &job.package_root);
                let ours = without_root(
                    failure.error.to_string().lines().next().unwrap_or(""),
                    &job.oj_root,
                );
                match job.expect {
                    Expect::Same => {
                        failures.push(format!(
                            "{id}: both generators fail ({theirs}), where the case expects a tree"
                        ));
                        continue;
                    }
                    Expect::ErrorDiffers => {
                        eprintln!(
                            "{id}: both fail, in their own words:\n  package: {theirs}\n \
                                  oj: {ours}"
                        );
                    }
                    _ if theirs != ours => {
                        failures.push(format!(
                            "{id}: both generators fail, differently:\n  package: {theirs}\n \
                                  oj: {ours}"
                        ));
                        continue;
                    }
                    _ => {}
                }
                None
            }
            (Some(theirs), Ok(_)) => {
                failures.push(format!(
                    "{id}: the package's generator fails ({theirs}), oj's does not"
                ));
                continue;
            }
            (None, Err(failure)) => {
                failures.push(format!(
                    "{id}: oj's generator fails ({failure}), the package's does not"
                ));
                continue;
            }
            (None, Ok(output)) => {
                if matches!(job.expect, Expect::Error | Expect::ErrorDiffers) {
                    failures.push(format!(
                        "{id}: both generators write a tree, where the case expects an error"
                    ));
                    continue;
                }
                for (path, text) in &output.route_files {
                    std::fs::write(path, text).unwrap();
                }
                let tree = Path::new(&config.as_ref().unwrap().generated_route_tree);
                std::fs::create_dir_all(tree.parent().unwrap()).unwrap();
                std::fs::write(tree, &output.route_tree).unwrap();
                Some(output)
            }
        };

        // Every file both runs leave behind, each root taken out of its
        // text (`importRoutesUsingAbsolutePaths` writes it into the tree).
        let theirs = files(&job.package_root);
        let ours = files(&job.oj_root);
        let mut same = true;
        for name in theirs.keys().chain(ours.keys()) {
            match (theirs.get(name), ours.get(name)) {
                (Some(t), Some(o)) => {
                    let t = without_root(&String::from_utf8_lossy(t), &job.package_root);
                    let o = without_root(&String::from_utf8_lossy(o), &job.oj_root);
                    if t != o {
                        same = false;
                        failures.push(format!("{id}: {name}: {}", first_difference(&t, &o)));
                    }
                }
                (Some(_), None) => {
                    same = false;
                    failures.push(format!("{id}: {name}: the package wrote it, oj did not"));
                }
                (None, Some(_)) => {
                    same = false;
                    failures.push(format!("{id}: {name}: oj wrote it, the package did not"));
                }
                (None, None) => unreachable!(),
            }
        }

        // The package's warnings, as oj would print them: the route files
        // that export no Route (skipped, said once) and the rest verbatim.
        // Under `disableLogging` the package says nothing, and oj's warnings
        // are its caller's to keep quiet: only the package's silence is
        // checked.
        let quiet = config.as_ref().is_some_and(|c| c.disable_logging);
        if let Some(output) = output.as_ref().filter(|_| !quiet) {
            let mut their_skipped: Vec<String> = Vec::new();
            let mut their_warnings: Vec<String> = Vec::new();
            for entry in result["logged"].as_array().into_iter().flatten() {
                if entry["level"].as_str() != Some("warn") {
                    continue;
                }
                let message = entry["message"].as_str().unwrap_or("");
                match no_route.captures(message) {
                    Some(c) => their_skipped.push(without_root(&c[1], &job.package_root)),
                    None => their_warnings.push(without_root(message, &job.package_root)),
                }
            }
            // oj's warnings go through the same split; the skipped list it
            // keeps beside them names the same files.
            let mut our_skipped: Vec<String> = Vec::new();
            let mut our_warnings: Vec<String> = Vec::new();
            for message in &output.warnings {
                match no_route.captures(message) {
                    Some(c) => our_skipped.push(without_root(&c[1], &job.oj_root)),
                    None => our_warnings.push(without_root(message, &job.oj_root)),
                }
            }
            let mut listed: Vec<String> = output
                .skipped_no_route
                .iter()
                .map(|p| without_root(p, &job.oj_root))
                .collect();
            listed.sort();
            let mut warned = our_skipped.clone();
            warned.sort();
            if listed != warned {
                same = false;
                failures.push(format!(
                    "{id}: oj's skipped list and its warnings name different files:\n  list: \
                     {listed:?}\n  warned: {warned:?}"
                ));
            }
            their_skipped.sort();
            our_skipped.sort();
            if their_skipped != our_skipped {
                same = false;
                failures.push(format!(
                    "{id}: files skipped for exporting no Route differ:\n \
                     package: {their_skipped:?}\n \
                          oj: {our_skipped:?}"
                ));
            }
            // The package warns in crawl order, and its crawl recurses into
            // sibling directories concurrently (`Promise.all` over the
            // directory listing in getRouteNodes): which of `w/` and `z/`
            // warns first is whichever readdir returns first. Compared as
            // sets, as the skipped lists are.
            their_warnings.sort();
            our_warnings.sort();
            if their_warnings != our_warnings {
                same = false;
                failures.push(format!(
                    "{id}: warnings differ:\n  package: {their_warnings:?}\n \
                          oj: {our_warnings:?}"
                ));
            }
        }
        if quiet {
            let said: Vec<&str> = result["logged"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|e| e["level"] == "warn")
                .filter_map(|e| e["message"].as_str())
                .collect();
            if !said.is_empty() {
                same = false;
                failures.push(format!(
                    "{id}: the package warns under disableLogging: {said:?}"
                ));
            }
        }
        if same {
            compared += 1;
            let what = match &output {
                Some(o) => format!(
                    "{} bytes of tree, {} route file(s) rewritten, {} skipped",
                    o.route_tree.len(),
                    o.route_files.len(),
                    o.skipped_no_route.len()
                ),
                None => format!(
                    "both refuse the routes alike: {}",
                    package_error.unwrap_or("").lines().next().unwrap_or("")
                ),
            };
            eprintln!("{id}: same ({what})");
        }
        if on_canary {
            canary_runs.0 += 1;
            canary_runs.1 += (failures.len() == failures_before) as usize;
            canary_failures.extend(failures.drain(failures_before..));
        }
    }
    eprintln!(
        "{compared}/{} app runs match the installed generator ({} apps, {case_count} of them \
         cases; start-app install {}, start-config-package install {})",
        jobs.len(),
        apps.len(),
        installed_version(&start_app),
        installed_version(&config_package)
    );
    // The canary: a router-generator the gate admits must write what oj
    // writes; one it does not admit gets its differences printed for the
    // gate-mover, not failed (a Start app on it runs the package's
    // generator, not oj's).
    if let Some(canary) = &canary {
        let version = installed_version(canary);
        let (runs, same) = canary_runs;
        let followed = inside_gate(&version, &minors);
        let gate = format!("the gate (1.{} through 1.{})", minors.start(), minors.end());
        let verdict = if !followed {
            format!(
                "outside {gate}: not followed; {} of {runs} runs differ",
                runs - same
            )
        } else if same == runs {
            format!("inside {gate}: {same}/{runs} runs as expected: same")
        } else {
            format!("inside {gate}: {same}/{runs} runs as expected: differs")
        };
        eprintln!(
            "canary: {}: router-generator {version} {verdict}",
            tanstack_canary::versions(canary)
        );
        for f in &canary_failures {
            eprintln!("--- canary: {f}");
        }
        if followed {
            failures.extend(canary_failures);
        }
    }
    for f in &failures {
        eprintln!("--- {f}");
    }
    assert!(failures.is_empty(), "{} difference(s)", failures.len());
}
