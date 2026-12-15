// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The plugin's smaller code-splitter suites, ported: `delete-nodes` over the
//! fixture copy (the reference compile deleting route options, what the
//! client's compile does with `ssr`, `server` and `headers`),
//! `detect-route-codesplit-groupings` and `code-splitter-route-options` as
//! unit tests over the same inputs, and a guard that the fixture copy under
//! e2e/fixtures/tanstack-router-tests is the version of the router-plugin
//! the fixture apps install, so a bump of the install cannot leave the copy
//! stale unnoticed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::*;

fn fixtures_dir() -> PathBuf {
    match std::env::var_os("OJ_TANSTACK_ROUTER_TESTS") {
        Some(dir) => PathBuf::from(dir),
        None => Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../e2e/fixtures/tanstack-router-tests/router-plugin/tests"),
    }
}

/// The statements of `code`, each printed by oxc, in order, so formatting
/// is no difference (as the fixtures test of the parent module compares).
fn statements(code: &str, path: &str) -> Vec<String> {
    let allocator = Allocator::default();
    let program = parse(&allocator, code, path).unwrap_or_else(|| panic!("parse {path}:\n{code}"));
    let printed = oxc_codegen::Codegen::new().build(&program).code;
    let allocator2 = Allocator::default();
    let program2 = parse(&allocator2, &printed, path).expect("printed parses");
    program2
        .body
        .iter()
        .filter(|stmt| !matches!(stmt, Statement::EmptyStatement(_)))
        .map(|stmt| {
            code_of(&printed, stmt.span())
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

fn same(expected: &str, actual: &str, path: &str) -> Result<(), String> {
    let e = statements(expected, path);
    let a = statements(actual, path);
    if e == a {
        return Ok(());
    }
    let missing: Vec<&String> = e.iter().filter(|s| !a.contains(s)).collect();
    let extra: Vec<&String> = a.iter().filter(|s| !e.contains(s)).collect();
    Err(format!(
        "expected but missing: {missing:#?}\nextra: {extra:#?}\n--- expected\n{expected}\n--- actual\n{actual}"
    ))
}

fn sorted_file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// `delete-nodes.test.ts`: the reference compile with no groupings and a
/// delete set of nothing (undefined or empty, both leaving the module as it
/// is) or of `ssr` (the option gone, and the import only it used), over the
/// React and the Solid inputs. Nothing splits, so the framework makes no
/// difference to the output.
#[test]
fn the_reference_compile_deletes_route_options_as_tanstacks_does() {
    let dir = fixtures_dir();
    assert!(
        dir.join("delete-nodes/test-files/react").is_dir(),
        "no delete-nodes fixtures at {}",
        dir.display()
    );
    let groups: [(&str, &[&str]); 3] = [
        ("1-delete-nodes-undefined", &[]),
        ("2-delete-nodes-empty", &[]),
        ("3-delete-nodes-ssr", &["ssr"]),
    ];
    let mut failures = Vec::new();
    let mut checked = 0;
    for framework in ["react", "solid"] {
        let files = dir.join("delete-nodes/test-files").join(framework);
        let snapshots = dir.join("delete-nodes/snapshots").join(framework);
        for (group, delete) in groups {
            for name in sorted_file_names(&files) {
                let code = std::fs::read_to_string(files.join(&name)).unwrap();
                let expected = std::fs::read_to_string(snapshots.join(group).join(&name)).unwrap();
                let actual = compile_reference(
                    &code,
                    &name,
                    Reference {
                        groupings: &[],
                        delete,
                        hmr: None,
                        shared: &[],
                        production: false,
                    },
                )
                .unwrap()
                .unwrap_or_else(|| code.clone());
                checked += 1;
                if let Err(e) = same(&expected, &actual, &name) {
                    failures.push(format!("{framework}/{group}/{name}: {e}"));
                }
            }
        }
    }
    for f in &failures {
        eprintln!("\n==== {f}");
    }
    assert!(
        failures.is_empty(),
        "{} of {checked} outputs differ from TanStack's snapshots",
        failures.len()
    );
    assert_eq!(checked, 24, "every input of both frameworks ran");
}

/// `detect-route-codesplit-groupings.test.ts`: the route's own
/// `codeSplitGroupings`, read off `createFileRoute('/posts')({...})` and
/// the pathless `createFileRoute({...})` alike, none for a route that names
/// none, and the plugin's two errors, word for word, for a flat array and
/// for a variable in place of the literal.
#[test]
fn route_groupings_are_detected_as_tanstacks_are() {
    const DEFAULTS: &str = "codeSplitGroupings: [
  ['component'],
  ['errorComponent'],
  ['notFoundComponent']
]";
    const LOADER_SEPARATE: &str = "codeSplitGroupings: [
  ['loader'],
  ['component', 'pendingComponent', 'errorComponent', 'notFoundComponent']
]";
    const LOADER_AND_COMPONENT: &str = "codeSplitGroupings: [
  ['loader', 'component'],
  ['pendingComponent', 'errorComponent', 'notFoundComponent']
]";
    let verbose = |options: &str| {
        format!(
            "\nimport {{createFileRoute}} from '@tanstack/react-router'\nexport const Route = createFileRoute('/posts')({{\n{options}\n}})\n"
        )
    };
    let terse =
        |options: &str| format!("\nexport const Route = createFileRoute({{\n{options}\n}})\n");
    let cases: [(&str, String, Option<Groupings>); 8] = [
        ("verbose:true-defaults", verbose(DEFAULTS), Some(default_groupings())),
        ("verbose:false-defaults", terse(DEFAULTS), Some(default_groupings())),
        (
            "verbose:true-loader-separate-components-combined",
            verbose(LOADER_SEPARATE),
            Some(vec![
                vec![SplitNode::Loader],
                vec![
                    SplitNode::Component,
                    SplitNode::PendingComponent,
                    SplitNode::ErrorComponent,
                    SplitNode::NotFoundComponent,
                ],
            ]),
        ),
        (
            "verbose:false-loader-separate-components-combined",
            terse(LOADER_SEPARATE),
            Some(vec![
                vec![SplitNode::Loader],
                vec![
                    SplitNode::Component,
                    SplitNode::PendingComponent,
                    SplitNode::ErrorComponent,
                    SplitNode::NotFoundComponent,
                ],
            ]),
        ),
        (
            "verbose:true-limited-loader-and-component",
            verbose(LOADER_AND_COMPONENT),
            Some(vec![
                vec![SplitNode::Loader, SplitNode::Component],
                vec![
                    SplitNode::PendingComponent,
                    SplitNode::ErrorComponent,
                    SplitNode::NotFoundComponent,
                ],
            ]),
        ),
        (
            "verbose:false-limited-loader-and-component",
            terse(LOADER_AND_COMPONENT),
            Some(vec![
                vec![SplitNode::Loader, SplitNode::Component],
                vec![
                    SplitNode::PendingComponent,
                    SplitNode::ErrorComponent,
                    SplitNode::NotFoundComponent,
                ],
            ]),
        ),
        (
            "verbose:true-empty",
            "\nimport {createFileRoute} from '@tanstack/react-router'\nexport const Route = createFileRoute('/posts')({})\n".into(),
            None,
        ),
        ("verbose:false-empty", "\nexport const Route = createFileRoute({})\n".into(), None),
    ];
    for (name, code, expected) in &cases {
        assert_eq!(
            groupings_of(code, "test.ts").as_ref(),
            Ok(expected),
            "{name}"
        );
    }

    const FLAT: &str = "codeSplitGroupings: [\n    'loader',\n]";
    let variable = |head: &str, call: &str| {
        format!(
            "\n{head}const groupings = [\n  ['loader'],\n  ['component'],\n]\nexport const Route = {call}({{\ncodeSplitGroupings: groupings\n}})\n"
        )
    };
    let failing: [(&str, String, &str); 4] = [
        (
            "verbose:true-not-nested-array",
            format!("\n  import {{createFileRoute}} from '@tanstack/react-router'\n  export const Route = createFileRoute('/')({{\n  {FLAT}\n  }})\n  "),
            "You must provide arrays with codeSplitGroupings options.",
        ),
        (
            "verbose:false-not-nested-array",
            format!("\n  export const Route = createFileRoute({{\n  {FLAT}\n  }})\n  "),
            "You must provide arrays with codeSplitGroupings options.",
        ),
        (
            "verbose:true-reference-variable",
            variable(
                "import {createFileRoute} from '@tanstack/react-router'\n",
                "createFileRoute('/')",
            ),
            "You must provide an array of arrays for the codeSplitGroupings.",
        ),
        (
            "verbose:false-reference-variable",
            variable("", "createFileRoute"),
            "You must provide an array of arrays for the codeSplitGroupings.",
        ),
    ];
    for (name, code, message) in &failing {
        assert_eq!(
            groupings_of(code, "test.ts").err().as_deref(),
            Some(*message),
            "{name}"
        );
    }
}

// ---- code-splitter-route-options.test.ts ----------------------------------
//
// The suite's helpers (`regression-helpers.ts`, `validate-module.ts`) over
// oj's compiles: every module the splitter emits for a route file with the
// default groupings, the names a module imports from a source, the sources
// it imports, whether it declares a binding, and whether it is a valid
// module (parses, and passes oxc's semantic checks: no duplicate binding,
// no export of an undeclared one).

const HEAD: &str = "import { createFileRoute } from '@tanstack/react-router'\n";

/// `compileRouteModules`: `reference`, one `virtual <split>` per default
/// grouping, `shared` when bindings are shared; and the shared bindings,
/// sorted.
fn route_modules(code: &str) -> (BTreeMap<String, String>, Vec<String>) {
    let path = "route.tsx";
    let groupings = default_groupings();
    let shared = compute_shared_bindings(code, path, &groupings);
    let mut modules = BTreeMap::new();
    let reference = compile_reference(
        code,
        path,
        Reference {
            groupings: &groupings,
            delete: &[],
            hmr: None,
            shared: &shared,
            production: false,
        },
    )
    .unwrap()
    .unwrap_or_else(|| code.to_string());
    modules.insert("reference".to_string(), reference);
    for targets in &groupings {
        let ident = split_ident(targets);
        let module = compile_virtual(
            code,
            &format!("{path}?{SPLIT_QUERY}={ident}"),
            targets,
            &shared,
            false,
        )
        .unwrap();
        modules.insert(format!("virtual {ident}"), module);
    }
    if !shared.is_empty() {
        let module = compile_shared(code, &format!("{path}?{SHARED_QUERY}=1"), &shared).unwrap();
        modules.insert("shared".to_string(), module);
    }
    let mut sorted = shared;
    sorted.sort();
    (modules, sorted)
}

/// `declarationOf`: whether `code` declares `name`, however it is printed.
fn declares(code: &str, name: &str) -> bool {
    regex::Regex::new(&format!(r"\b(?:const|let|var|function|class)\s+{name}\b"))
        .unwrap()
        .is_match(code)
}

fn imports(code: &str) -> Vec<(String, Vec<String>)> {
    let allocator = Allocator::default();
    let program = parse(&allocator, code, "module.tsx").expect("parses");
    let mut out = Vec::new();
    for stmt in &program.body {
        let Statement::ImportDeclaration(decl) = stmt else {
            continue;
        };
        let mut names = Vec::new();
        let specifiers: &[ImportDeclarationSpecifier<'_>] =
            decl.specifiers.as_ref().map_or(&[], |s| s.as_slice());
        for spec in specifiers {
            names.push(match spec {
                ImportDeclarationSpecifier::ImportSpecifier(s) if s.import_kind.is_type() => {
                    continue;
                }
                ImportDeclarationSpecifier::ImportSpecifier(s) => s.imported.name().to_string(),
                ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => "default".to_string(),
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => "*".to_string(),
            });
        }
        out.push((crate::lit_str(decl.source.value).to_string(), names));
    }
    out
}

/// `importSources`: the sources a module imports, side-effect imports
/// included, sorted.
fn import_sources(code: &str) -> Vec<String> {
    let mut sources: Vec<String> = imports(code)
        .into_iter()
        .map(|(source, _)| source)
        .collect();
    sources.sort();
    sources.dedup();
    sources
}

/// `importedNames`: what a module imports from `source`, sorted; `default`
/// and `*` for the default and the namespace import.
fn imported_names(code: &str, source: &str) -> Vec<String> {
    let mut names: Vec<String> = imports(code)
        .into_iter()
        .filter(|(s, _)| s == source)
        .flat_map(|(_, names)| names)
        .collect();
    names.sort();
    names
}

/// `expectValidModules`: every module parses and passes the semantic
/// checks, reported by module name.
fn assert_valid_modules(modules: &BTreeMap<String, String>) {
    let mut errors = BTreeMap::new();
    for (name, code) in modules {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, code, SourceType::tsx()).parse();
        let diagnostics = if parsed.fatal_error || !parsed.diagnostics.is_empty() {
            parsed.diagnostics
        } else {
            SemanticBuilder::new()
                .with_check_syntax_error(true)
                .build(&parsed.program)
                .diagnostics
        };
        let messages: Vec<String> = diagnostics.iter().map(|d| d.message.to_string()).collect();
        if !messages.is_empty() {
            errors.insert(name.clone(), (messages, code.clone()));
        }
    }
    assert!(errors.is_empty(), "invalid modules: {errors:#?}");
}

#[test]
fn route_options_are_split_when_declared_in_a_variable() {
    let code = format!(
        "{HEAD}import {{ fetchPosts }} from './api'
function Posts() {{
  return <ul>{{Route.useLoaderData().length}}</ul>
}}
const options = {{
  loader: () => fetchPosts(),
  component: Posts,
}}
export const Route = createFileRoute('/posts')(options)
"
    );
    let (modules, _) = route_modules(&code);
    let reference = &modules["reference"];
    assert!(reference.contains("tsr-split=component"), "{reference}");
    assert!(!declares(reference, "Posts"), "{reference}");
    assert_eq!(imported_names(reference, "./api"), ["fetchPosts"]);
    let chunk = &modules["virtual component"];
    assert!(declares(chunk, "Posts"), "{chunk}");
    // The split component reads the Route singleton from the reference module.
    assert_eq!(imported_names(chunk, "route.tsx"), ["Route"], "{chunk}");
    assert!(
        !import_sources(chunk).iter().any(|s| s == "./api"),
        "{chunk}"
    );
    assert_valid_modules(&modules);
}

#[test]
fn route_options_that_repeat_a_split_key_split_the_last_one() {
    let code = format!(
        "{HEAD}export const Route = createFileRoute('/')({{
  component: () => <div>first-marker</div>,
  component: () => <div>last-marker</div>,
}})
"
    );
    let (modules, _) = route_modules(&code);
    let chunk = &modules["virtual component"];
    assert!(chunk.contains("last-marker"), "{chunk}");
    assert!(!chunk.contains("first-marker"), "{chunk}");
    assert_valid_modules(&modules);
}

/// `Route` stays in the reference module, so reading it from a split option
/// must not attribute every dependency of the route options to that option.
#[test]
fn split_options_reading_route_share_only_what_both_read() {
    let components = [
        (
            "an inline arrow component",
            "() => <p>{format(Route.useLoaderData().length)}</p>",
        ),
        (
            "an inline named function component",
            "function Posts() {\n    const { page } = Route.useSearch()\n    return <p>{format(page)}</p>\n  }",
        ),
    ];
    for (name, component) in components {
        let code = format!(
            "{HEAD}const format = (value: unknown) => String(value)
const prefix = 'post:'
function fetchPosts() {{
  return [prefix + 1]
}}
export const Route = createFileRoute('/posts')({{
  loader: () => [fetchPosts(), format(0)],
  component: {component},
}})
"
        );
        let (modules, shared) = route_modules(&code);
        assert_eq!(shared, ["format"], "{name}");
        let reference = &modules["reference"];
        assert!(declares(reference, "fetchPosts"), "{name}: {reference}");
        assert!(declares(reference, "prefix"), "{name}: {reference}");
        assert_valid_modules(&modules);
    }
}

#[test]
fn a_reassigned_loader_only_binding_is_no_import() {
    let code = format!(
        "{HEAD}let label = 'initial'
label = 'updated'
export const Route = createFileRoute('/label')({{
  loader: () => label,
  component: () => <p>{{Route.useLoaderData()}}</p>,
}})
"
    );
    let (modules, shared) = route_modules(&code);
    assert!(shared.is_empty(), "{shared:?}");
    // An imported binding is read-only: `label = ...` would throw at run time.
    let reference = &modules["reference"];
    assert!(declares(reference, "label"), "{reference}");
    assert_eq!(import_sources(reference), ["@tanstack/react-router"]);
}

/// Bindings that depend on `Route` are never shared (the plugin's own
/// trade-off), so each module that reads `cache` keeps its own copy.
#[test]
fn a_destructuring_whose_sibling_depends_on_route_is_never_shared() {
    let code = format!(
        "{HEAD}const getRoute = () => Route
const [cache, routeGetter] = [new Map(), getRoute]
export const Route = createFileRoute('/')({{
  loader: () => cache.size,
  component: () => <div>{{cache.size}}{{typeof routeGetter}}</div>,
}})
"
    );
    let (modules, shared) = route_modules(&code);
    assert!(shared.is_empty(), "{shared:?}");
    assert_valid_modules(&modules);
}

// ---- The fixture copy's version ---------------------------------------------

/// The version of an installed package, or None without the install.
fn installed_version(node_modules: &Path, package: &str) -> Option<String> {
    let manifest = std::fs::read_to_string(node_modules.join(package).join("package.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    Some(manifest["version"].as_str()?.to_string())
}

/// The copy under e2e/fixtures/tanstack-router-tests is the version of
/// @tanstack/router-plugin that e2e/fixtures/start-config-package installs
/// (the parity tests check the splitter against the copy, the end-to-end
/// tests run the install), so an `npm ci` bump of the install fails here
/// until the copy is refreshed per its README. Skips without the install,
/// unless `OJ_REQUIRE_FIXTURES`.
#[test]
fn the_fixture_copy_is_the_installed_router_plugins_version() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../e2e/fixtures");
    let copy = std::fs::read_to_string(fixtures.join("tanstack-router-tests/VERSION"))
        .expect("the copy's VERSION");
    let copy = copy.trim().trim_start_matches('v');
    let node_modules = fixtures.join("start-config-package/node_modules");
    let Some(installed) = installed_version(&node_modules, "@tanstack/router-plugin") else {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "OJ_REQUIRE_FIXTURES is set but the start-config-package fixture is not installed"
        );
        eprintln!("skipping: npm ci --prefix e2e/fixtures/start-config-package");
        return;
    };
    assert_eq!(
        installed, copy,
        "e2e/fixtures/start-config-package installs @tanstack/router-plugin {installed} but \
         e2e/fixtures/tanstack-router-tests is the copy of v{copy}: refresh the copy per \
         e2e/fixtures/tanstack-router-tests/README.md and bump its VERSION"
    );
}
