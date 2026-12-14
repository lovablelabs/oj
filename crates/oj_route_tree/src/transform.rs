// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The route file transform (`transform/transform.ts`): the exported
//! `Route`'s `createFileRoute('/id')(...)` call gets the id the file's place
//! gives it and the constructor its kind (lazy or not) asks for, and the
//! framework import is brought in line; the file is rewritten only when
//! something changed. The edits are byte-offset splices on the source, the
//! way MagicString applies them.

use std::collections::BTreeSet;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, Declaration, Expression, ImportDeclarationSpecifier, ImportOrExportKind,
    ModuleExportName, PropertyKey, PropertyKind, Statement, VariableDeclaration,
};
use oxc_parser::{ParseOptions, Parser};
use oxc_span::{GetSpan, SourceType, Span};

use crate::config::Target;

pub enum TransformResult {
    NoRouteExport,
    NotModified,
    Modified(String),
    Error(String),
    /// The file parses as TypeScript but not under the TSX grammar the
    /// package reads it with: Babel's parser retries a `<` that opens no
    /// JSX as a type-parameter list (`<T>(x: T) => x`) where oxc's stops,
    /// so the package's own parse decides.
    Unsupported(String),
}

pub struct TransformOutput {
    pub result: TransformResult,
    /// The keys of the options object (`createFileRouteProps`).
    pub create_file_route_props: Option<BTreeSet<String>>,
}

const CREATE_FILE_ROUTE: &str = "createFileRoute";
const CREATE_LAZY_FILE_ROUTE: &str = "createLazyFileRoute";

fn is_route_constructor(name: &str) -> bool {
    name == CREATE_FILE_ROUTE || name == CREATE_LAZY_FILE_ROUTE
}

fn other_constructor(name: &str) -> &'static str {
    if name == CREATE_FILE_ROUTE {
        CREATE_LAZY_FILE_ROUTE
    } else {
        CREATE_FILE_ROUTE
    }
}

#[derive(Clone)]
struct NamedImport {
    imported: String,
    /// `import { "x" as y }`: an imported name that is no identifier.
    imported_is_string: bool,
    local: String,
    type_only: bool,
}

struct ParsedImport {
    span: Span,
    default_import: Option<String>,
    namespace: Option<String>,
    named: Vec<NamedImport>,
    /// (imported span, local span) of each named specifier, for renames.
    named_spans: Vec<(Span, Span)>,
    module_name: String,
    quote: char,
    semicolon: bool,
}

struct Edit {
    start: usize,
    end: usize,
    text: String,
}

fn apply(source: &str, mut edits: Vec<Edit>, prepend: Option<String>) -> String {
    edits.sort_by_key(|e| e.start);
    let mut out = String::with_capacity(source.len() + 64);
    if let Some(p) = prepend {
        out.push_str(&p);
    }
    let mut pos = 0;
    for e in edits {
        out.push_str(&source[pos..e.start]);
        out.push_str(&e.text);
        pos = e.end;
    }
    out.push_str(&source[pos..]);
    out
}

fn export_name(n: &ModuleExportName) -> String {
    match n {
        ModuleExportName::IdentifierName(i) => i.name.to_string(),
        ModuleExportName::IdentifierReference(i) => i.name.to_string(),
        ModuleExportName::StringLiteral(s) => js_str(s.value),
    }
}

/// A string literal's text; a lone surrogate (no UTF-8 form) becomes U+FFFD.
pub(crate) fn js_str(s: oxc_str::JSStr<'_>) -> String {
    match s.as_str() {
        Some(s) => s.to_string(),
        None => String::from_utf8_lossy(s.as_bytes()).into_owned(),
    }
}

/// A `const`/`let`/`var` statement, exported or not.
fn var_decl<'s, 'a>(stmt: &'s Statement<'a>) -> Option<&'s VariableDeclaration<'a>> {
    match stmt {
        Statement::ExportDeclaration(decl) => match &decl.declaration {
            Declaration::VariableDeclaration(v) => Some(v),
            _ => None,
        },
        Statement::VariableDeclaration(v) => Some(v),
        _ => None,
    }
}

fn local_binding_name(n: &ModuleExportName) -> Option<String> {
    match n {
        ModuleExportName::IdentifierName(i) => Some(i.name.to_string()),
        ModuleExportName::IdentifierReference(i) => Some(i.name.to_string()),
        ModuleExportName::StringLiteral(_) => None,
    }
}

/// The grammar the package parses a route file with (router-utils'
/// `getDefaultParserPluginsForFilename`): TypeScript for every file, JSX for
/// every file but a plain `.ts`, `.mts` or `.cts`.
fn source_type(filename: &str) -> SourceType {
    let name = filename.rsplit('/').next().unwrap_or(filename);
    if name.ends_with(".ts") || name.ends_with(".mts") || name.ends_with(".cts") {
        SourceType::ts()
    } else {
        SourceType::tsx()
    }
}

/// `transform({ source, filename, ctx: { target, routeId, lazy } })`.
pub fn transform(
    source: &str,
    filename: &str,
    target: Target,
    route_id: &str,
    lazy: bool,
) -> TransformOutput {
    let allocator = Allocator::default();
    let options = ParseOptions {
        preserve_parens: false,
        ..ParseOptions::default()
    };
    let grammar = source_type(filename);
    let parsed = Parser::new(&allocator, source, grammar)
        .with_options(options)
        .parse();
    // The package spells the error it reports with its class, the way a
    // template literal spells an Error: a parse failure is a `SyntaxError`.
    if parsed.fatal_error || parsed.diagnostics.errors().next().is_some() {
        // Babel's `typescript` with `jsx` accepts what oxc's TSX grammar
        // does not when a failed JSX parse reads as a type-parameter arrow;
        // a file that parses as plain TypeScript may be such a file, and
        // the package's parser decides.
        if grammar.is_jsx() {
            let plain = Parser::new(&allocator, source, SourceType::ts())
                .with_options(options)
                .parse();
            if !plain.fatal_error && plain.diagnostics.errors().next().is_none() {
                return TransformOutput {
                    result: TransformResult::Unsupported(
                        "parses as TypeScript but not as TSX, where the package's parser retries a `<` that opens no JSX as a type-parameter list".into(),
                    ),
                    create_file_route_props: None,
                };
            }
        }
        let msg = parsed
            .diagnostics
            .errors()
            .next()
            .map(|e| e.message.to_string())
            .unwrap_or_else(|| "parse error".to_string());
        return TransformOutput {
            result: TransformResult::Error(format!("SyntaxError: {msg}")),
            create_file_route_props: None,
        };
    }
    // Babel's parse refuses what a parse alone accepts (an import declared
    // twice, a binding declared again): the early errors a scope walk finds.
    let semantic = oxc_semantic::SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    if let Some(e) = semantic.diagnostics.errors().next() {
        return TransformOutput {
            result: TransformResult::Error(format!("SyntaxError: {}", e.message)),
            create_file_route_props: None,
        };
    }
    let body = &parsed.program.body;

    // getExportedRouteNames
    let mut exported: BTreeSet<String> = BTreeSet::new();
    for stmt in body {
        match stmt {
            Statement::ExportDeclaration(decl) => {
                if let Declaration::VariableDeclaration(var) = &decl.declaration {
                    for d in &var.declarations {
                        if d.id
                            .get_identifier_name()
                            .is_some_and(|n| n.as_str() == "Route")
                        {
                            exported.insert("Route".into());
                        }
                    }
                }
            }
            Statement::ExportNamedDeclaration(decl) => {
                for spec in &decl.specifiers {
                    if export_name(&spec.exported) != "Route" {
                        continue;
                    }
                    if let Some(local) = local_binding_name(&spec.local) {
                        exported.insert(local);
                    }
                }
            }
            _ => {}
        }
    }
    if exported.is_empty() {
        return TransformOutput {
            result: TransformResult::NoRouteExport,
            create_file_route_props: None,
        };
    }

    // findExportedRouteCalls
    struct RouteCall<'a, 'b> {
        callee_span: Span,
        callee_name: String,
        route_id_span: Span,
        options_arg: Option<&'b Argument<'a>>,
    }
    let mut calls: Vec<RouteCall<'_, '_>> = Vec::new();
    let mut has_unsupported_route_id = false;
    let mut has_malformed_route_call = false;
    for stmt in body {
        let Some(var) = var_decl(stmt) else { continue };
        for d in &var.declarations {
            let Some(name) = d.id.get_identifier_name() else {
                continue;
            };
            let name = name.as_str();
            if !exported.contains(name) {
                continue;
            }
            let Some(Expression::CallExpression(outer)) = &d.init else {
                continue;
            };
            let Expression::CallExpression(inner) = &outer.callee else {
                if let Expression::Identifier(id) = &outer.callee
                    && is_route_constructor(&id.name)
                {
                    has_malformed_route_call = true;
                }
                continue;
            };
            let Expression::Identifier(callee) = &inner.callee else {
                continue;
            };
            if !is_route_constructor(&callee.name) {
                continue;
            }
            let route_id_span = match inner.arguments.first() {
                Some(Argument::StringLiteral(s)) => s.span,
                Some(Argument::TemplateLiteral(t)) if t.expressions.is_empty() => t.span,
                _ => {
                    has_unsupported_route_id = true;
                    continue;
                }
            };
            calls.push(RouteCall {
                callee_span: callee.span,
                callee_name: callee.name.to_string(),
                route_id_span,
                options_arg: outer.arguments.first(),
            });
        }
    }
    if calls.is_empty() && has_malformed_route_call {
        return TransformOutput {
            result: TransformResult::Error(format!(
                "Error: expected Route export in {route_id} to use createFileRoute('/path')({{...}}) or createLazyFileRoute('/path')({{...}})"
            )),
            create_file_route_props: None,
        };
    }
    if calls.is_empty() && has_unsupported_route_id {
        return TransformOutput {
            result: TransformResult::Error(format!(
                "Error: expected route id to be a string literal or plain template literal in {route_id}"
            )),
            create_file_route_props: None,
        };
    }
    if calls.is_empty() {
        return TransformOutput {
            result: TransformResult::NotModified,
            create_file_route_props: None,
        };
    }
    if calls.len() > 1 {
        return TransformOutput {
            result: TransformResult::Error(format!(
                "Error: expected exactly one createFileRoute/createLazyFileRoute call in {route_id}"
            )),
            create_file_route_props: None,
        };
    }
    let call = &calls[0];
    let raw_id = &source[call.route_id_span.start as usize..call.route_id_span.end as usize];
    let quote = if raw_id.starts_with('\'') {
        '\''
    } else if raw_id.starts_with('"') {
        '"'
    } else {
        '`'
    };

    // getCreateFileRouteProps
    let props = match call.options_arg {
        Some(Argument::ObjectExpression(obj)) => {
            let mut set = BTreeSet::new();
            for p in &obj.properties {
                let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(prop) = p else {
                    continue;
                };
                // Babel's `isObjectProperty`: a method or an accessor is an
                // ObjectMethod, not a prop.
                if prop.computed || prop.method || prop.kind != PropertyKind::Init {
                    continue;
                }
                match &prop.key {
                    PropertyKey::StaticIdentifier(id) => {
                        set.insert(id.name.to_string());
                    }
                    PropertyKey::StringLiteral(s) => {
                        set.insert(js_str(s.value));
                    }
                    _ => {}
                }
            }
            Some(set)
        }
        _ => None,
    };

    let expected_callee = if lazy {
        CREATE_LAZY_FILE_ROUTE
    } else {
        CREATE_FILE_ROUTE
    };
    let expected_route_id = format!("{quote}{route_id}{quote}");
    let target_module = format!(
        "@tanstack/{}-router",
        match target {
            Target::React => "react",
            Target::Solid => "solid",
            Target::Vue => "vue",
        }
    );

    // parseTargetImports
    let mut imports: Vec<ParsedImport> = Vec::new();
    for stmt in body {
        let Statement::ImportDeclaration(decl) = stmt else {
            continue;
        };
        if decl.import_kind == ImportOrExportKind::Type
            || js_str(decl.source.value) != *target_module
        {
            continue;
        }
        let raw_source = &source[decl.source.span.start as usize..decl.source.span.end as usize];
        let stmt_text = &source[decl.span.start as usize..decl.span.end as usize];
        let mut pi = ParsedImport {
            span: decl.span,
            default_import: None,
            namespace: None,
            named: Vec::new(),
            named_spans: Vec::new(),
            module_name: js_str(decl.source.value),
            quote: raw_source.chars().next().unwrap_or('\''),
            semicolon: stmt_text.trim_end().ends_with(';'),
        };
        for spec in decl.specifiers.iter().flatten() {
            match spec {
                ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                    pi.default_import
                        .get_or_insert_with(|| s.local.name.to_string());
                }
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                    pi.namespace.get_or_insert_with(|| s.local.name.to_string());
                }
                ImportDeclarationSpecifier::ImportSpecifier(s) => {
                    pi.named.push(NamedImport {
                        imported: export_name(&s.imported),
                        imported_is_string: matches!(
                            s.imported,
                            ModuleExportName::StringLiteral(_)
                        ),
                        local: s.local.name.to_string(),
                        type_only: s.import_kind == ImportOrExportKind::Type,
                    });
                    pi.named_spans.push((s.imported.span(), s.local.span));
                }
            }
        }
        imports.push(pi);
    }

    let mut edits: Vec<Edit> = Vec::new();
    let mut prepend: Option<String> = None;
    if call.callee_name != expected_callee {
        edits.push(Edit {
            start: call.callee_span.start as usize,
            end: call.callee_span.end as usize,
            text: expected_callee.to_string(),
        });
    }
    if raw_id != expected_route_id {
        edits.push(Edit {
            start: call.route_id_span.start as usize,
            end: call.route_id_span.end as usize,
            text: expected_route_id,
        });
    }
    update_route_imports(
        &imports,
        source,
        &mut edits,
        &mut prepend,
        &target_module,
        expected_callee,
        line_ending(source),
    );
    if edits.is_empty() && prepend.is_none() {
        return TransformOutput {
            result: TransformResult::NotModified,
            create_file_route_props: props,
        };
    }
    TransformOutput {
        result: TransformResult::Modified(apply(source, edits, prepend)),
        create_file_route_props: props,
    }
}

enum Analysis {
    Ok,
    Rename { imported: Span, local: Span },
    Normalize,
}

fn analyze(imports: &[ParsedImport], required: &str) -> Analysis {
    let opposite = other_constructor(required);
    let mut required_count = 0;
    let mut opposite_count = 0;
    let mut rename: Option<(Span, Span)> = None;
    for decl in imports {
        for (spec, spans) in decl.named.iter().zip(decl.named_spans.iter()) {
            if spec.imported_is_string {
                return Analysis::Normalize;
            }
            if !is_route_constructor(&spec.imported) {
                continue;
            }
            if spec.local != spec.imported {
                return Analysis::Normalize;
            }
            if spec.imported == required {
                required_count += 1;
                continue;
            }
            if spec.imported == opposite {
                opposite_count += 1;
                rename = Some(*spans);
            }
        }
    }
    if required_count == 1 && opposite_count == 0 {
        return Analysis::Ok;
    }
    if required_count == 0
        && opposite_count == 1
        && let Some((imported, local)) = rename
    {
        return Analysis::Rename { imported, local };
    }
    Analysis::Normalize
}

fn has_named_import(named: &[NamedImport], required: &str) -> bool {
    named
        .iter()
        .any(|s| s.imported == required && s.local == required && !s.type_only)
}

fn normalize_named(named: &[NamedImport], required: &str, is_owner: bool) -> Vec<NamedImport> {
    let banned = other_constructor(required);
    let mut next: Vec<NamedImport> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for spec in named {
        if spec.imported == banned {
            continue;
        }
        if spec.local == required && (spec.imported != required || !is_owner) {
            continue;
        }
        let key = format!(
            "{}:{}:{}",
            if spec.type_only { "type" } else { "value" },
            spec.imported,
            spec.local
        );
        if !seen.insert(key) {
            continue;
        }
        next.push(spec.clone());
    }
    if is_owner && !has_named_import(&next, required) {
        next.push(NamedImport {
            imported: required.to_string(),
            imported_is_string: false,
            local: required.to_string(),
            type_only: false,
        });
    }
    next
}

fn same_named(a: &[NamedImport], b: &[NamedImport]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            x.imported == y.imported && x.local == y.local && x.type_only == y.type_only
        })
}

fn render_import(decl: &ParsedImport, named: &[NamedImport]) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(d) = &decl.default_import {
        parts.push(d.clone());
    }
    if let Some(n) = &decl.namespace {
        parts.push(format!("* as {n}"));
    }
    if !named.is_empty() {
        let specs: Vec<String> = named
            .iter()
            .map(|s| {
                format!(
                    "{}{}",
                    if s.type_only { "type " } else { "" },
                    if s.imported == s.local {
                        s.imported.clone()
                    } else {
                        format!("{} as {}", s.imported, s.local)
                    }
                )
            })
            .collect();
        parts.push(format!("{{ {} }}", specs.join(", ")));
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "import {} from {}{}{}{}",
        parts.join(", "),
        decl.quote,
        decl.module_name,
        decl.quote,
        if decl.semicolon { ";" } else { "" }
    ))
}

fn line_ending(source: &str) -> &'static str {
    if source.contains("\r\n") {
        "\r\n"
    } else if source.contains('\n') {
        "\n"
    } else if source.contains('\r') {
        "\r"
    } else {
        "\n"
    }
}

fn removal_end(source: &str, end: usize) -> usize {
    let b = source.as_bytes();
    let mut pos = end;
    while pos < b.len() && (b[pos] == b' ' || b[pos] == b'\t') {
        pos += 1;
    }
    if pos + 1 < b.len() && b[pos] == b'\r' && b[pos + 1] == b'\n' {
        return pos + 2;
    }
    if pos < b.len() && (b[pos] == b'\n' || b[pos] == b'\r') {
        return pos + 1;
    }
    end
}

fn update_route_imports(
    imports: &[ParsedImport],
    source: &str,
    edits: &mut Vec<Edit>,
    prepend: &mut Option<String>,
    target_module: &str,
    required: &str,
    line_ending: &str,
) {
    match analyze(imports, required) {
        Analysis::Ok => {}
        Analysis::Rename { imported, local } => {
            edits.push(Edit {
                start: imported.start as usize,
                end: imported.end as usize,
                text: required.to_string(),
            });
            if local != imported {
                edits.push(Edit {
                    start: local.start as usize,
                    end: local.end as usize,
                    text: required.to_string(),
                });
            }
        }
        Analysis::Normalize => {
            let owner = imports
                .iter()
                .position(|d| has_named_import(&d.named, required))
                .or_else(|| imports.iter().position(|d| d.namespace.is_none()));
            for (i, decl) in imports.iter().enumerate() {
                let named = normalize_named(&decl.named, required, owner == Some(i));
                if same_named(&decl.named, &named) {
                    continue;
                }
                match render_import(decl, &named) {
                    None => edits.push(Edit {
                        start: decl.span.start as usize,
                        end: removal_end(source, decl.span.end as usize),
                        text: String::new(),
                    }),
                    Some(text) => edits.push(Edit {
                        start: decl.span.start as usize,
                        end: decl.span.end as usize,
                        text,
                    }),
                }
            }
            if owner.is_none() {
                let quote = imports.first().map(|d| d.quote).unwrap_or('\'');
                let semicolon = imports.first().map(|d| d.semicolon).unwrap_or(false);
                *prepend = Some(format!(
                    "import {{ {required} }} from {quote}{target_module}{quote}{}{line_ending}",
                    if semicolon { ";" } else { "" }
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! `@tanstack/router-generator`'s `tests/transform.test.ts`, case by case.

    use super::*;

    fn run(source: &str, route_id: &str, lazy: bool) -> TransformOutput {
        transform(source, "/test.tsx", Target::React, route_id, lazy)
    }

    fn modified(out: &TransformOutput) -> &str {
        match &out.result {
            TransformResult::Modified(s) => s,
            TransformResult::NotModified => panic!("not modified"),
            TransformResult::NoRouteExport => panic!("no route export"),
            TransformResult::Error(e) => panic!("error: {e}"),
            TransformResult::Unsupported(e) => panic!("unsupported: {e}"),
        }
    }

    fn error(out: &TransformOutput) -> &str {
        match &out.result {
            TransformResult::Error(e) => e,
            _ => panic!("expected an error"),
        }
    }

    fn props(out: &TransformOutput) -> Vec<&str> {
        out.create_file_route_props
            .as_ref()
            .map(|p| p.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// Babel's `isObjectProperty`: a method or an accessor is no prop.
    #[test]
    fn methods_and_accessors_are_no_props() {
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\nexport const Route = createFileRoute('/a')({ server: {}, loader() { return 1 }, get x() { return 1 }, set x(v) {}, component() { return null }, 'quoted': 1 })",
            "/a",
            false,
        );
        assert!(matches!(out.result, TransformResult::NotModified));
        assert_eq!(props(&out), ["quoted", "server"]);
    }

    /// router-utils parses every route file as TypeScript, with JSX unless
    /// it is a plain `.ts`, `.mts` or `.cts`.
    #[test]
    fn every_route_file_is_parsed_as_typescript() {
        let ts_in_js = "import { createFileRoute } from '@tanstack/react-router'\nconst x: number = 1\nexport const Route = createFileRoute('/thing')({ component: () => <div>{x}</div> })";
        for name in [
            "/app/thing.js",
            "/app/thing.jsx",
            "/app/thing.mjs",
            "/app/thing.tsx",
        ] {
            let out = transform(ts_in_js, name, Target::React, "/thing", false);
            assert!(
                matches!(out.result, TransformResult::NotModified),
                "{name}: {}",
                error(&out)
            );
        }
        let out = transform(ts_in_js, "/app/thing.ts", Target::React, "/thing", false);
        assert!(
            error(&out).starts_with("SyntaxError: "),
            "a plain .ts file has no JSX"
        );
    }

    /// The package spells an error with its class: `SyntaxError` for a
    /// parse failure, `Error` for the transform's own.
    #[test]
    fn errors_carry_their_class() {
        let out = run("export const Route = (", "/a", false);
        assert!(error(&out).starts_with("SyntaxError: "), "{}", error(&out));
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\nexport const Route = createFileRoute('/a')({})\nexport const Other = createFileRoute('/a')({})\nexport { Other as Route }",
            "/a",
            false,
        );
        assert!(
            error(&out).starts_with("Error: expected exactly one"),
            "{}",
            error(&out)
        );
    }

    #[test]
    fn reads_and_rewrites_through_parentheses() {
        let out = run(
            "import { createLazyFileRoute } from '@tanstack/react-router'\nexport const Route = (createLazyFileRoute)(('/old'))(({ component: Page, server: {} }))",
            "/new",
            false,
        );
        assert_eq!(
            modified(&out),
            "import { createFileRoute } from '@tanstack/react-router'\nexport const Route = (createFileRoute)(('/new'))(({ component: Page, server: {} }))"
        );
        assert_eq!(props(&out), ["component", "server"]);
    }

    #[test]
    fn parenthesized_calls_keep_their_surroundings() {
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'; export const Route = ((createFileRoute('/old'))({}));",
            "/new",
            false,
        );
        assert!(modified(&out).contains("((createFileRoute('/new'))({}))"));
    }

    #[test]
    fn root_routes_are_no_missing_export() {
        for source in [
            "import { createRootRoute } from '@tanstack/react-router'\n\nexport const Route = createRootRoute()({})",
            "import { createRootRouteWithContext } from '@tanstack/react-router'\n\ninterface RouterContext {}\n\nexport const Route = createRootRouteWithContext<RouterContext>()({})",
            "import { createRootRoute } from '@tanstack/react-router'\n\nconst Route = createRootRoute()({})\n\nexport { Route }",
        ] {
            assert!(matches!(
                run(source, "/", false).result,
                TransformResult::NotModified
            ));
        }
    }

    #[test]
    fn a_parse_failure_is_an_error() {
        let out = run(
            "export const Route = createFileRoute('/broken')(",
            "/broken",
            false,
        );
        error(&out);
    }

    #[test]
    fn a_redeclared_import_is_an_error_as_under_babel() {
        let out = run(
            "import { useState } from 'react'\nimport { useState } from 'react'\nimport { createFileRoute } from '@tanstack/react-router'\nexport const Route = createFileRoute('/a')({})",
            "/a",
            false,
        );
        assert!(error(&out).contains("already been declared"));
    }

    #[test]
    fn an_aliased_exported_binding_is_rewritten() {
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\n\nconst MyRoute = createFileRoute('/old')({ component: Component })\n\nexport { MyRoute as Route }\n\nfunction Component() {\n  return null\n}",
            "/new",
            false,
        );
        assert!(modified(&out).contains("createFileRoute('/new')"));
        assert_eq!(props(&out), ["component"]);
    }

    #[test]
    fn imports_are_removed_cleanly_with_crlf() {
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\r\nimport { createLazyFileRoute } from '@tanstack/react-router'\r\n\r\nexport const Route = createFileRoute('/old')({})",
            "/new",
            false,
        );
        assert_eq!(
            modified(&out),
            "import { createFileRoute } from '@tanstack/react-router'\r\n\r\nexport const Route = createFileRoute('/new')({})"
        );
    }

    #[test]
    fn import_formatting_survives_a_rename() {
        let out = run(
            "import {\n  Link,\n  createFileRoute,\n} from '@tanstack/react-router'\n\nexport const Route = createFileRoute('/old')({})",
            "/new",
            true,
        );
        assert_eq!(
            modified(&out),
            "import {\n  Link,\n  createLazyFileRoute,\n} from '@tanstack/react-router'\n\nexport const Route = createLazyFileRoute('/new')({})"
        );
    }

    #[test]
    fn the_missing_constructor_import_takes_the_file_line_ending() {
        let out = run(
            "import { Link } from '@tanstack/react-router'\r\n\r\nexport const Route = createFileRoute('/old')({})",
            "/new",
            false,
        );
        assert_eq!(
            modified(&out),
            "import { Link, createFileRoute } from '@tanstack/react-router'\r\n\r\nexport const Route = createFileRoute('/new')({})"
        );
    }

    #[test]
    fn non_exported_constructor_calls_are_left_alone() {
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\n\nconst OtherRoute = createFileRoute('/other')({})\nexport const Route = createFileRoute('/old')({})",
            "/new",
            false,
        );
        let text = modified(&out);
        assert!(text.contains("const OtherRoute = createFileRoute('/other')({})"));
        assert!(text.contains("export const Route = createFileRoute('/new')({})"));
    }

    #[test]
    fn an_unsupported_route_id_is_an_error() {
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\n\nconst routeId = getRouteId()\nexport const Route = createFileRoute(routeId)({})",
            "/new",
            false,
        );
        assert!(
            error(&out)
                .contains("expected route id to be a string literal or plain template literal")
        );
    }

    #[test]
    fn malformed_direct_calls_are_a_distinct_error() {
        for (source, lazy) in [
            (
                "import { createFileRoute } from '@tanstack/react-router'\n\nexport const Route = createFileRoute({ component: Home })",
                false,
            ),
            (
                "import { createLazyFileRoute } from '@tanstack/react-router'\n\nexport const Route = createLazyFileRoute({ component: Home })",
                true,
            ),
        ] {
            let out = run(source, "/new", lazy);
            assert!(error(&out).contains(
                "expected Route export in /new to use createFileRoute('/path')({...}) or createLazyFileRoute('/path')({...})"
            ));
        }
    }

    #[test]
    fn double_quote_and_template_route_ids_are_kept() {
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\n\nexport const Route = createFileRoute(\"/old\")({})",
            "/new",
            false,
        );
        assert!(modified(&out).contains("createFileRoute(\"/new\")"));
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\n\nexport const Route = createFileRoute(`/old`)({})",
            "/new",
            false,
        );
        assert!(modified(&out).contains("createFileRoute(`/new`)"));
    }

    #[test]
    fn lazy_to_plain_when_lazy_changes() {
        let out = run(
            "import { createLazyFileRoute } from '@tanstack/react-router'\n\nexport const Route = createLazyFileRoute('/test')({})",
            "/test",
            false,
        );
        let text = modified(&out);
        assert!(text.contains("createFileRoute('/test')"));
        assert!(!text.contains("createLazyFileRoute"));
    }

    #[test]
    fn export_route_with_a_separate_const() {
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\n\nconst Route = createFileRoute('/old')({})\n\nexport { Route }",
            "/new",
            false,
        );
        assert!(modified(&out).contains("createFileRoute('/new')"));
    }

    #[test]
    fn several_exported_route_calls_are_an_error() {
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\n\nexport const Route = createFileRoute('/a')({})\n\nconst AltRoute = createFileRoute('/b')({})\nexport { AltRoute as Route }",
            "/new",
            false,
        );
        assert!(
            error(&out).contains("expected exactly one createFileRoute/createLazyFileRoute call")
        );
    }

    #[test]
    fn a_new_import_is_prepended_without_a_target_import() {
        let out = run(
            "import { useState } from 'react'\n\nexport const Route = createFileRoute('/old')({})",
            "/new",
            false,
        );
        assert_eq!(
            modified(&out),
            "import { createFileRoute } from '@tanstack/react-router'\nimport { useState } from 'react'\n\nexport const Route = createFileRoute('/new')({})"
        );
    }

    #[test]
    fn another_factory_is_not_modified() {
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\n\nexport const Route = someOtherFactory()({})",
            "/test",
            false,
        );
        assert!(matches!(out.result, TransformResult::NotModified));
    }

    #[test]
    fn semicolons_survive_a_normalized_import() {
        let out = run(
            "import { createLazyFileRoute } from '@tanstack/react-router';\n\nexport const Route = createLazyFileRoute('/old')({});",
            "/new",
            false,
        );
        let text = modified(&out);
        assert!(text.contains("import { createFileRoute } from '@tanstack/react-router';"));
        assert!(!text.contains("createLazyFileRoute"));
    }

    #[test]
    fn type_specifiers_survive_a_normalized_import() {
        let out = run(
            "import { type LinkProps, createLazyFileRoute } from '@tanstack/react-router'\n\nexport const Route = createLazyFileRoute('/old')({})",
            "/new",
            false,
        );
        let text = modified(&out);
        assert!(
            text.contains(
                "import { type LinkProps, createFileRoute } from '@tanstack/react-router'"
            )
        );
        assert!(!text.contains("createLazyFileRoute"));
    }

    #[test]
    fn option_keys_recorded_are_identifiers_and_strings() {
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\nexport const Route = createFileRoute('/new')({ 'component': Page, [key]: load, ...rest, server: {} })",
            "/new",
            false,
        );
        assert!(matches!(out.result, TransformResult::NotModified));
        assert_eq!(props(&out), ["component", "server"]);
    }

    /// Babel with `jsx` and `typescript` retries `<T>(x: T) => x` as a
    /// type-parameter arrow where oxc's TSX grammar stops: such a file is
    /// handed to the package rather than failed, a plain `.ts` file reads
    /// the arrow as it is, and a file no grammar parses stays an error.
    #[test]
    fn a_generic_arrow_under_the_tsx_grammar_is_handed_to_the_package() {
        let source = "import { createFileRoute } from '@tanstack/react-router'\nconst id = <T>(x: T) => x\nexport const Route = createFileRoute('/thing')({})";
        for file in ["/thing.tsx", "/thing.js"] {
            let out = transform(source, file, Target::React, "/thing", false);
            assert!(
                matches!(out.result, TransformResult::Unsupported(_)),
                "{file}"
            );
        }
        let out = transform(source, "/thing.ts", Target::React, "/thing", false);
        assert!(matches!(out.result, TransformResult::NotModified));
        let out = run(
            "export const Route = createFileRoute('/thing')({})\nconst x = <div",
            "/thing",
            false,
        );
        assert!(error(&out).starts_with("SyntaxError:"), "{}", error(&out));
    }

    #[test]
    fn spans_hold_after_a_bom_and_astral_characters() {
        let out = run(
            "\u{FEFF}// 😀\nimport { createLazyFileRoute } from '@tanstack/react-router'\nimport { createFileRoute } from '@tanstack/react-router'\nexport const Route = createFileRoute(/* 🚀 */ '/old')({})",
            "/new",
            false,
        );
        assert_eq!(
            modified(&out),
            "\u{FEFF}// 😀\nimport { createFileRoute } from '@tanstack/react-router'\nexport const Route = createFileRoute(/* 🚀 */ '/new')({})"
        );
    }

    #[test]
    fn the_missing_constructor_lands_beside_other_import_forms() {
        let route = "export const Route = createFileRoute('/old')({})";
        for (imports, expected) in [
            (
                "import Router from '@tanstack/react-router'",
                "import Router, { createFileRoute } from '@tanstack/react-router'",
            ),
            (
                "import { createFileRoute as cfr } from '@tanstack/react-router'",
                "import { createFileRoute as cfr, createFileRoute } from '@tanstack/react-router'",
            ),
            (
                "import * as Router from '@tanstack/react-router'\nimport { Link } from '@tanstack/react-router'",
                "import * as Router from '@tanstack/react-router'\nimport { Link, createFileRoute } from '@tanstack/react-router'",
            ),
        ] {
            let out = run(&format!("{imports}\n{route}"), "/new", false);
            assert_eq!(
                modified(&out),
                format!("{expected}\n{}", route.replace("/old", "/new"))
            );
        }
    }

    #[test]
    fn only_the_route_declarator_of_several_changes() {
        let out = run(
            "import { createFileRoute } from '@tanstack/react-router'\nexport const Route = createFileRoute('/old')({}), path = '/old'",
            "/new",
            false,
        );
        assert_eq!(
            modified(&out),
            "import { createFileRoute } from '@tanstack/react-router'\nexport const Route = createFileRoute('/new')({}), path = '/old'"
        );
    }
}
