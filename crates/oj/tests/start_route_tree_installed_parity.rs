// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Parity between oj's route tree generator (`oj_route_tree`) and the
//! `@tanstack/router-generator` an app actually installs, over real apps:
//! every golden Start app (crates/oj/tests/golden/start-*/app) and the two
//! Start fixtures. The crate's own parity test runs the package's fixtures
//! at one pinned version; this one runs the installed package, in a node
//! child, over an app's own routes and options, and compares every file
//! both generators leave behind (the tree, the route files whose
//! `createFileRoute` id was brought in line) byte for byte, with the
//! package's warnings, so a convention a real app uses, or a package bump
//! in a fixture's install, cannot drift from the port unnoticed.
//!
//! Each install's generator version must also sit inside the minors oj's
//! generator stands in for (`NATIVE_ROUTE_TREE_MINORS` in
//! crates/oj/src/start_dev.rs): a bump that leaves the gate makes a Start
//! app fall back to the package silently, and this test says so instead.
//!
//! Needs the fixture installs (`npm ci --prefix e2e/fixtures/start-app` and
//! `--prefix e2e/fixtures/start-config-package`); skips without them unless
//! `OJ_REQUIRE_FIXTURES` is set.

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
    let re = regex::Regex::new(r"const NATIVE_ROUTE_TREE_MINORS[^=]*=\s*(\d+)\.\.=(\d+);").unwrap();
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

struct Job {
    id: String,
    install: PathBuf,
    /// The copy the installed package runs on, and oj's.
    package_root: PathBuf,
    oj_root: PathBuf,
}

/// A warning's text with the app's root taken out, so the two copies'
/// messages compare.
fn without_root(message: &str, root: &Path) -> String {
    message.replace(&root.to_string_lossy().into_owned(), "<root>")
}

/// Route files whose `createFileRoute` ids the generator has to bring in
/// line: stale ids, a double-quoted and a template-literal one, a
/// lazy route, a route group, a pathless layout, dot-form names with a `$`
/// segment; beside a file that exports no Route, one the ignore prefix
/// drops and one the config's ignore pattern drops.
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

    // The apps: the golden Start apps and e2e/fixtures/start-app run under
    // the start-app install (they are staged on it) and under the config
    // package's, whose generator is a later patch; the config package app
    // under its own.
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut apps: Vec<(String, PathBuf, Vec<&PathBuf>)> = Vec::new();
    let mut cases: Vec<String> = std::fs::read_dir(&golden)
        .unwrap()
        .filter_map(|e| {
            let name = e.ok()?.file_name().to_string_lossy().into_owned();
            (name.starts_with("start-") && golden.join(&name).join("app").is_dir()).then_some(name)
        })
        .collect();
    cases.sort();
    for case in &cases {
        apps.push((
            format!("golden/{case}"),
            golden.join(case).join("app"),
            vec![&start_app, &config_package],
        ));
    }
    apps.push((
        "fixtures/start-app".into(),
        start_app.clone(),
        vec![&start_app, &config_package],
    ));
    apps.push((
        "fixtures/start-config-package".into(),
        config_package.clone(),
        vec![&config_package],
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
    ));

    let mut jobs: Vec<Job> = Vec::new();
    for (name, app, installs) in &apps {
        for install in installs {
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
                install: (*install).clone(),
                package_root,
                oj_root,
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
    for (job, result) in jobs.iter().zip(&results) {
        let id = &job.id;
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
        let config = match oj_route_tree::Config::load(&oj_inline, &oj_root) {
            Ok(c) => c,
            Err(e) => {
                failures.push(format!("{id}: oj's config: {e} (options {inline:?})"));
                continue;
            }
        };
        let package_error = result["error"].as_str();
        let oj_result = oj_route_tree::generate(&oj_root, &config);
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
                if theirs != ours {
                    failures.push(format!(
                        "{id}: both generators fail, differently:\n  package: {theirs}\n       oj: {ours}"
                    ));
                    continue;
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
                for (path, text) in &output.route_files {
                    std::fs::write(path, text).unwrap();
                }
                let tree = Path::new(&config.generated_route_tree);
                std::fs::create_dir_all(tree.parent().unwrap()).unwrap();
                std::fs::write(tree, &output.route_tree).unwrap();
                Some(output)
            }
        };

        // Every file both runs leave behind.
        let theirs = files(&job.package_root);
        let ours = files(&job.oj_root);
        let mut same = true;
        for name in theirs.keys().chain(ours.keys()) {
            match (theirs.get(name), ours.get(name)) {
                (Some(t), Some(o)) if t == o => {}
                (Some(t), Some(o)) => {
                    same = false;
                    failures.push(format!(
                        "{id}: {name}: {}",
                        first_difference(&String::from_utf8_lossy(t), &String::from_utf8_lossy(o))
                    ));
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
        if let Some(output) = &output {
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
                    "{id}: oj's skipped list and its warnings name different files:\n  list: {listed:?}\n  warned: {warned:?}"
                ));
            }
            their_skipped.sort();
            our_skipped.sort();
            if their_skipped != our_skipped {
                same = false;
                failures.push(format!(
                    "{id}: files skipped for exporting no Route differ:\n  package: {their_skipped:?}\n       oj: {our_skipped:?}"
                ));
            }
            if their_warnings != our_warnings {
                same = false;
                failures.push(format!(
                    "{id}: warnings differ:\n  package: {their_warnings:?}\n       oj: {our_warnings:?}"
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
    }
    eprintln!(
        "{compared}/{} app runs match the installed generator ({} apps; start-app install {}, \
         start-config-package install {})",
        jobs.len(),
        apps.len(),
        installed_version(&start_app),
        installed_version(&config_package)
    );
    for f in &failures {
        eprintln!("--- {f}");
    }
    assert!(failures.is_empty(), "{} difference(s)", failures.len());
}
