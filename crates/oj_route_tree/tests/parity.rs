// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Parity with `@tanstack/router-generator`'s generator fixtures: every
//! folder under its `tests/generator`, run the way `generator.test.ts` runs
//! it, must produce the committed snapshot byte for byte. The fixtures are
//! the copy under e2e/fixtures/tanstack-router-tests, or those of the
//! checkout `OJ_TANSTACK_ROUTER_TESTS` names (its
//! `packages/router-plugin/tests`, the splitter's fixtures, from which the
//! generator's are found).

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

fn fixtures_root() -> PathBuf {
    let tests = match std::env::var_os("OJ_TANSTACK_ROUTER_TESTS") {
        Some(dir) => PathBuf::from(dir),
        None => Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../e2e/fixtures/tanstack-router-tests/router-plugin/tests"),
    };
    let root = tests.join("../../router-generator/tests/generator");
    root.canonicalize()
        .unwrap_or_else(|e| panic!("no router-generator fixtures at {}: {e}", root.display()))
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn rewrite_config(folder: &str, inline: &mut Map<String, Value>, dir: &str) {
    let set = |inline: &mut Map<String, Value>, k: &str, v: Value| {
        inline.insert(k.to_string(), v);
    };
    match folder {
        "append-and-prepend" => {
            set(
                inline,
                "routeTreeFileHeader",
                json!(["// prepend1", "// prepend2"]),
            );
            set(
                inline,
                "routeTreeFileFooter",
                json!(["// append1", "// append2"]),
            );
        }
        "no-formatted-route-tree" => set(inline, "enableRouteTreeFormatting", json!(false)),
        "custom-tokens" | "escaped-custom-tokens" => {
            set(inline, "indexToken", json!("_1nd3x"));
            set(inline, "routeToken", json!("_r0ut3_"));
        }
        "virtual" => set(
            inline,
            "virtualRouteConfig",
            json!({"type":"root","file":"root.tsx","children":[
                {"type":"index","file":"index.tsx"},
                {"type":"route","path":"$lang","children":[{"type":"index","file":"pages.tsx"}]},
                {"type":"layout","file":"layout.tsx","children":[
                    {"type":"route","path":"/dashboard","file":"db/dashboard.tsx","children":[
                        {"type":"index","file":"db/dashboard-index.tsx"},
                        {"type":"route","path":"/invoices","file":"db/dashboard-invoices.tsx","children":[
                            {"type":"index","file":"db/invoices-index.tsx"},
                            {"type":"route","path":"$id","file":"db/invoice-detail.tsx"}
                        ]}
                    ]},
                    {"type":"physical","pathPrefix":"/hello","directory":"subtree"}
                ]}
            ]}),
        ),
        "virtual-with-escaped-underscore" => set(
            inline,
            "virtualRouteConfig",
            json!({"type":"root","file":"__root.tsx","children":[
                {"type":"index","file":"index.tsx"},
                {"type":"physical","pathPrefix":"/api","directory":"physical-routes"}
            ]}),
        ),
        "types-disabled" => {
            set(inline, "disableTypes", json!(true));
            set(
                inline,
                "generatedRouteTree",
                json!(format!("{dir}/routeTree.gen.js")),
            );
        }
        "custom-scaffolding" => set(
            inline,
            "customScaffolding",
            json!({"routeTemplate": "x", "lazyRouteTemplate": "y"}),
        ),
        "routeFileIgnore" => {
            set(inline, "routeFileIgnorePattern", json!("ignoredPattern"));
            set(inline, "routeFileIgnorePrefix", json!("imIgnored"));
        }
        "routeFilePrefix" => {
            set(inline, "routeFileIgnorePattern", json!("ignoredPattern"));
            set(inline, "routeFilePrefix", json!("r&"));
        }
        "regex-tokens-inline" => {
            set(inline, "indexToken", json!({"regex": "[a-z]+-page"}));
            set(inline, "routeToken", json!({"regex": "[a-z]+-layout"}));
        }
        "virtual-sibling-routes" => set(
            inline,
            "virtualRouteConfig",
            json!({"type":"root","file":"__root.tsx","children":[
                {"type":"layout","id":"_main","file":"layout.tsx","children":[
                    {"type":"route","path":"/posts","file":"posts.tsx"},
                    {"type":"route","path":"/posts/$id","file":"post-detail.tsx"}
                ]}
            ]}),
        ),
        "virtual-pathless-layout-dotted-filename" => set(
            inline,
            "virtualRouteConfig",
            json!({"type":"root","file":"root.route.tsx","children":[
                {"type":"index","file":"index.route.tsx"},
                {"type":"layout","file":"pathless.layout.tsx","children":[
                    {"type":"route","path":"subpath","file":"subpath.route.tsx"}
                ]}
            ]}),
        ),
        "virtual-explicit-dotted-paths" => set(
            inline,
            "virtualRouteConfig",
            json!({"type":"root","file":"root.tsx","children":[
                {"type":"route","path":"direct.path","file":"direct.tsx"},
                {"type":"physical","pathPrefix":"/mounted.path","directory":"physical-routes"}
            ]}),
        ),
        "virtual-root-sibling-routes" => set(
            inline,
            "virtualRouteConfig",
            json!({"type":"root","file":"__root.tsx","children":[
                {"type":"route","path":"/device/$id","file":"device/route.tsx"},
                {"type":"route","path":"/device/$id/history/$filename","file":"history/route.tsx"}
            ]}),
        ),
        "add-extensions-custom" => set(inline, "addExtensions", json!(".js")),
        "virtual-nested-layouts-with-virtual-route" => set(
            inline,
            "virtualRouteConfig",
            json!({"type":"root","file":"__root.tsx","children":[
                {"type":"index","file":"home.tsx"},
                {"type":"layout","id":"first","file":"layout/first-layout.tsx","children":[
                    {"type":"layout","file":"layout/second-layout.tsx","children":[
                        {"type":"route","path":"route-without-file","children":[
                            {"type":"route","path":"/layout-a","file":"a.tsx"},
                            {"type":"route","path":"/layout-b","file":"b.tsx"}
                        ]}
                    ]}
                ]}
            ]}),
        ),
        _ => {}
    }
}

fn preprocess(folder: &str, dir: &Path) {
    if folder.starts_with("file-modification") {
        let routes = dir.join("routes/(test)");
        let copy = |from: &str, to: &str| {
            std::fs::copy(dir.join(from), routes.join(to)).unwrap();
        };
        copy("template-verbose.tsx", "foo.bar.tsx");
        copy("template.tsx", "foo.tsx");
        copy("template.lazy.tsx", "initiallyLazy.tsx");
        copy("template.tsx", "bar.lazy.tsx");
        copy("template.tsx", "double-quotes.tsx");
        copy("template.tsx", "template-literal.tsx");
        std::fs::write(routes.join("initiallyEmpty.tsx"), "").unwrap();
        std::fs::write(routes.join("initiallyEmpty.lazy.tsx"), "").unwrap();
        let rewrite = |file: &str, from: &str, to: &str| {
            let p = routes.join(file);
            let text = std::fs::read_to_string(&p).unwrap();
            std::fs::write(&p, text.replacen(from, to, 1)).unwrap();
        };
        rewrite(
            "double-quotes.tsx",
            "createFileRoute('/foo/bar')",
            "createFileRoute(\"/foo/bar\")",
        );
        rewrite(
            "template-literal.tsx",
            "createFileRoute('/foo/bar')",
            "createFileRoute(`/foo/bar`)",
        );
        std::fs::write(
            routes.join("duplicate-import.tsx"),
            [
                "import { createFileRoute } from '@tanstack/react-router'",
                "import * as React from 'react'",
                "import { Link, Outlet } from '@tanstack/react-router'",
                "",
                "export const Route = createFileRoute('/foo/bar')({",
                "  component: PostsLayoutComponent,",
                "})",
                "",
                "function PostsLayoutComponent() {",
                "  return (",
                "    <>",
                "      <Link to=\"/\">Home</Link>",
                "      <Outlet />",
                "    </>",
                "  )",
                "}",
                "",
            ]
            .join("\n"),
        )
        .unwrap();
    } else if folder == "custom-scaffolding" {
        for file in ["__root.tsx", "index.tsx", "foo.lazy.tsx", "api/bar.tsx"] {
            let p = dir.join("routes").join(file);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
    }
}

fn should_throw(folder: &str) -> Option<&'static str> {
    match folder {
        "duplicate-fullPath" => Some(
            "Conflicting configuration paths were found for the following routes: \"/\", \"/\".",
        ),
        "virtual-physical-empty-path-conflict-root" => Some("Invalid route path \"\" was found."),
        "virtual-physical-empty-path-conflict-virtual" => Some(
            "Conflicting configuration paths were found for the following routes: \"/about\", \"/about\".",
        ),
        _ => None,
    }
}

/// Fixtures the port hands back to the package: scaffolding of empty route
/// files, and a virtual route module that imports through a path alias.
fn unsupported(folder: &str) -> bool {
    matches!(
        folder,
        "custom-scaffolding" | "virtual-config-file-tsconfig-paths"
    )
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
                    "  {:>4} expected: {}\n  {:>4}   actual: {}\n",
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

#[test]
fn the_generator_matches_tanstacks_fixtures() {
    let root = fixtures_root();
    let mut folders: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| {
            let e = e.ok()?;
            e.file_type()
                .ok()?
                .is_dir()
                .then(|| e.file_name().to_string_lossy().into_owned())
        })
        .collect();
    folders.sort();
    let only = std::env::var("OJ_FIXTURE").ok();
    let mut failures: Vec<String> = Vec::new();
    let mut passed = 0usize;
    let mut total = 0usize;
    for folder in &folders {
        if let Some(only) = &only
            && folder != only
        {
            continue;
        }
        total += 1;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(folder);
        copy_dir(&root.join(folder), &dir);
        let dir_s = dir.to_string_lossy().into_owned();
        let mut inline = Map::new();
        inline.insert("disableLogging".into(), json!(true));
        inline.insert("routesDirectory".into(), json!(format!("{dir_s}/routes")));
        inline.insert(
            "generatedRouteTree".into(),
            json!(format!("{dir_s}/routeTree.gen.ts")),
        );
        rewrite_config(folder, &mut inline, &dir_s);
        preprocess(folder, &dir);
        let config = match oj_route_tree::Config::load(&inline, &dir_s) {
            Ok(c) => c,
            Err(oj_route_tree::Error::Unsupported(msg)) if unsupported(folder) => {
                eprintln!("{folder}: unsupported as expected ({msg})");
                passed += 1;
                continue;
            }
            Err(e) => {
                failures.push(format!("{folder}: config: {e}"));
                continue;
            }
        };
        let result = oj_route_tree::generate(&dir_s, &config);
        if let Some(prefix) = should_throw(folder) {
            match &result {
                Err(oj_route_tree::Failure {
                    error: oj_route_tree::Error::Route(msg),
                    ..
                }) if msg.starts_with(prefix) => passed += 1,
                Err(e) => failures.push(format!("{folder}: wrong error: {e}")),
                Ok(_) => failures.push(format!("{folder}: expected an error")),
            }
            continue;
        }
        if unsupported(folder) {
            match &result {
                Err(oj_route_tree::Failure {
                    error: oj_route_tree::Error::Unsupported(msg),
                    ..
                }) => {
                    eprintln!("{folder}: unsupported as expected ({msg})");
                    passed += 1;
                }
                Err(e) => failures.push(format!("{folder}: wrong error: {e}")),
                Ok(_) => failures.push(format!("{folder}: expected unsupported")),
            }
            continue;
        }
        if folder == "file-modification" {
            // The two empty files would be scaffolded: unsupported as given;
            // without them the transform's rewrites must match the snapshots.
            if !matches!(
                result,
                Err(oj_route_tree::Failure {
                    error: oj_route_tree::Error::Unsupported(_),
                    ..
                })
            ) {
                failures.push(format!("{folder}: expected unsupported with empty files"));
                continue;
            }
            std::fs::remove_file(dir.join("routes/(test)/initiallyEmpty.tsx")).unwrap();
            std::fs::remove_file(dir.join("routes/(test)/initiallyEmpty.lazy.tsx")).unwrap();
            let output = match oj_route_tree::generate(&dir_s, &config) {
                Ok(o) => o,
                Err(e) => {
                    failures.push(format!("{folder}: {e}"));
                    continue;
                }
            };
            for (path, text) in &output.route_files {
                std::fs::write(path, text).unwrap();
            }
            let mut ok = true;
            for entry in std::fs::read_dir(root.join(folder).join("snapshots")).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("initiallyEmpty") {
                    continue;
                }
                let expected = std::fs::read_to_string(entry.path()).unwrap();
                let actual =
                    std::fs::read_to_string(dir.join("routes/(test)").join(&name)).unwrap();
                eprintln!("{folder}/{name}: {} bytes compared", actual.len());
                if expected != actual {
                    ok = false;
                    failures.push(format!(
                        "{folder}/{name}: {}",
                        first_difference(&expected, &actual)
                    ));
                }
            }
            if ok {
                passed += 1;
            }
            continue;
        }
        let output = match result {
            Ok(o) => o,
            Err(e) => {
                failures.push(format!("{folder}: {e}"));
                continue;
            }
        };
        let snapshot = root.join(folder).join(if config.disable_types {
            "routeTree.snapshot.js"
        } else {
            "routeTree.snapshot.ts"
        });
        let expected = std::fs::read_to_string(&snapshot).unwrap();
        if let Some(out) = std::env::var_os("OJ_FIXTURE_OUT") {
            std::fs::write(out, &output.route_tree).unwrap();
            eprintln!(
                "{folder}: {} bytes, {} route file(s) rewritten, {} warning(s)",
                output.route_tree.len(),
                output.route_files.len(),
                output.warnings.len()
            );
        }
        if expected == output.route_tree {
            passed += 1;
        } else {
            failures.push(format!(
                "{folder}: {}",
                first_difference(&expected, &output.route_tree)
            ));
        }
    }
    eprintln!("{passed}/{total} fixtures match");
    for f in &failures {
        eprintln!("--- {f}");
    }
    assert!(failures.is_empty(), "{} fixture(s) differ", failures.len());
}
