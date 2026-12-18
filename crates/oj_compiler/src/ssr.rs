// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::collections::{HashMap, HashSet};
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    AssignmentTargetPropertyIdentifier, BlockStatement, Directive, FunctionBody, Program,
    SimpleAssignmentTarget, StaticBlock, SwitchCase,
};
use oxc_ast::ast::{
    BindingPattern, Declaration, ExportAllDeclaration, ExportDefaultDeclaration,
    ExportDefaultDeclarationKind, ExportFromDeclaration, ExportNamedDeclaration, ExportSpecifier,
    Expression, ImportDeclaration, ImportDeclarationSpecifier, ImportExpression, ImportMeta,
    ModuleExportName, ObjectProperty, PropertyKey, Statement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_semantic::{ReferenceId, Scoping, SemanticBuilder, SymbolId};
use oxc_span::{GetSpan, SourceType};

struct Edit {
    start: u32,
    end: u32,
    text: String,
}

/// Whether `s` may follow a `.` as a member name: a JS identifier name
/// (ID_Start and ID_Continue, not Rust's alphabetic classes, which take
/// `Ⓐ` and `²`), else the member is written in brackets, as Vite writes it.
fn is_ident(s: &str) -> bool {
    oxc_syntax::identifier::is_identifier_name(s)
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("{s:?}"))
}

fn member(uid: usize, name: &str) -> String {
    if is_ident(name) {
        format!("__vite_ssr_import_{uid}__.{name}")
    } else {
        format!("__vite_ssr_import_{uid}__[{}]", json_str(name))
    }
}

fn export_name(name: &str, local_expr: &str) -> String {
    format!(
        "__vite_ssr_exportName__({}, () => {{ try {{ return {local_expr} }} catch {{}} }});",
        json_str(name)
    )
}

fn men_name(m: &ModuleExportName) -> String {
    match m {
        ModuleExportName::IdentifierName(i) => i.name.to_string(),
        ModuleExportName::IdentifierReference(i) => i.name.to_string(),
        ModuleExportName::StringLiteral(s) => crate::lit_str(s.value).to_string(),
    }
}

fn men_key(key: &PropertyKey) -> String {
    match key {
        PropertyKey::StaticIdentifier(i) => i.name.to_string(),
        PropertyKey::StringLiteral(s) => json_str(crate::lit_str(s.value)),
        _ => "?".into(),
    }
}

/// Rewrites references to import bindings (`(0, ns.name)`, shorthand
/// properties expanded), `import.meta` and `import(`.
struct RefCollector<'b> {
    source: &'b str,
    scoping: &'b Scoping,
    imports: &'b HashMap<SymbolId, String>,
    edits: Vec<Edit>,
    /// Span starts of shorthand values already rewritten with their key.
    handled: HashSet<u32>,
    /// See [`Specifiers`]: what a literal `import()` specifier becomes.
    specifiers: &'b mut dyn Specifiers,
}

impl<'b> RefCollector<'b> {
    fn repl_for_ref(&self, reference_id: Option<ReferenceId>) -> Option<&'b String> {
        let rid = reference_id?;
        let sym = self.scoping.get_reference(rid).symbol_id()?;
        self.imports.get(&sym)
    }

    /// Vite's `onStatements`: every statement of a body but the last ends in
    /// `;` once rewritten, since a rewritten reference opens with `(` and
    /// a bare `a()` on the next line of a semicolon-less module would read as
    /// a call of the line before. Function, class and block statements and
    /// imports (hoisted away) are left as they are, as Vite leaves them. The
    /// body's directives come first (oxc keeps them apart from its
    /// statements; Vite's walker sees them as statements): `'use client'` on a
    /// line of its own is a string the next line would call.
    fn end_statements(&mut self, directives: &[Directive], stmts: &[Statement]) {
        let ends = directives
            .iter()
            .map(|d| Some(d.span.end))
            .chain(stmts.iter().map(|stmt| {
                (!matches!(
                    stmt,
                    Statement::FunctionDeclaration(_)
                        | Statement::ClassDeclaration(_)
                        | Statement::BlockStatement(_)
                        | Statement::ImportDeclaration(_)
                ))
                .then(|| stmt.span().end)
            }));
        let count = directives.len() + stmts.len();
        for end in ends.take(count.saturating_sub(1)).flatten() {
            if self.source.as_bytes().get(end as usize - 1) != Some(&b';') {
                self.edits.push(Edit {
                    start: end,
                    end,
                    text: ";".into(),
                });
            }
        }
    }

    /// A write to an import binding (`a = 1`, `a++`, `[a] = x`): the member
    /// as it is, never wrapped, since `(0, ns.a)` is no assignment target (a
    /// syntax error for the whole module where the runtime would have thrown
    /// at the line, as Vite's output does).
    fn write_target(&mut self, id: &oxc_ast::ast::IdentifierReference<'_>) {
        if let Some(repl) = self.repl_for_ref(id.reference_id.get()) {
            self.edits.push(Edit {
                start: id.span.start,
                end: id.span.end,
                text: repl.clone(),
            });
            self.handled.insert(id.span.start);
        }
    }
}

impl<'a> Visit<'a> for RefCollector<'_> {
    fn visit_program(&mut self, it: &Program<'a>) {
        self.end_statements(&it.directives, &it.body);
        walk::walk_program(self, it);
    }

    // A function's body (a method's, an arrow's, a constructor's too) is no
    // block statement in oxc.
    fn visit_function_body(&mut self, it: &FunctionBody<'a>) {
        self.end_statements(&it.directives, &it.statements);
        walk::walk_function_body(self, it);
    }

    fn visit_block_statement(&mut self, it: &BlockStatement<'a>) {
        self.end_statements(&[], &it.body);
        walk::walk_block_statement(self, it);
    }

    fn visit_static_block(&mut self, it: &StaticBlock<'a>) {
        self.end_statements(&[], &it.body);
        walk::walk_static_block(self, it);
    }

    fn visit_switch_case(&mut self, it: &SwitchCase<'a>) {
        self.end_statements(&[], &it.consequent);
        walk::walk_switch_case(self, it);
    }

    fn visit_simple_assignment_target(&mut self, it: &SimpleAssignmentTarget<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = it {
            self.write_target(id);
        }
        walk::walk_simple_assignment_target(self, it);
    }

    fn visit_assignment_target_property_identifier(
        &mut self,
        it: &AssignmentTargetPropertyIdentifier<'a>,
    ) {
        // `({ a } = o)` with `a` imported: `{ a: ns.a }`, as Vite expands it.
        if let Some(repl) = self.repl_for_ref(it.binding.reference_id.get()) {
            self.edits.push(Edit {
                start: it.binding.span.start,
                end: it.binding.span.end,
                text: format!("{}: {repl}", it.binding.name),
            });
            self.handled.insert(it.binding.span.start);
        }
        walk::walk_assignment_target_property_identifier(self, it);
    }

    fn visit_expression(&mut self, expr: &Expression<'a>) {
        if let Expression::ImportMeta(m) = expr {
            self.visit_import_meta(m);
            return;
        }
        walk::walk_expression(self, expr);
    }

    fn visit_import_meta(&mut self, m: &ImportMeta) {
        self.edits.push(Edit {
            start: m.span.start,
            end: m.span.end,
            text: "__vite_ssr_import_meta__".into(),
        });
    }

    fn visit_object_property(&mut self, prop: &ObjectProperty<'a>) {
        if prop.shorthand {
            if let Expression::Identifier(id) = &prop.value {
                if let Some(repl) = self.repl_for_ref(id.reference_id.get()) {
                    let key = men_key(&prop.key);
                    self.edits.push(Edit {
                        start: id.span.start,
                        end: id.span.end,
                        text: format!("{key}: (0, {repl})"),
                    });
                    self.handled.insert(id.span.start);
                }
            }
        }
        walk::walk_object_property(self, prop);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if self.handled.contains(&id.span.start) {
            return;
        }
        if let Some(repl) = self.repl_for_ref(id.reference_id.get()) {
            self.edits.push(Edit {
                start: id.span.start,
                end: id.span.end,
                text: format!("(0, {repl})"),
            });
        }
    }

    fn visit_import_expression(&mut self, e: &ImportExpression<'a>) {
        self.edits.push(Edit {
            start: e.span.start,
            end: e.span.start + 6,
            text: "__vite_ssr_dynamic_import__".into(),
        });
        // A literal specifier (a string, or a template with no substitution,
        // as Vite's import analysis reads one) goes through the hook; one the
        // hook changes is written in its place as a JSON string.
        let literal = match &e.source {
            Expression::StringLiteral(lit) => Some((lit.span, crate::lit_str(lit.value))),
            Expression::TemplateLiteral(tpl) if tpl.expressions.is_empty() => tpl
                .quasis
                .first()
                .and_then(|q| q.value.cooked)
                .map(|cooked| (tpl.span, crate::lit_str(cooked))),
            _ => None,
        };
        if let Some((span, spec)) = literal {
            let written = self.specifiers.specifier(spec, false);
            if written != spec {
                self.edits.push(Edit {
                    start: span.start,
                    end: span.end,
                    text: json_str(&written),
                });
            }
        }
        walk::walk_import_expression(self, e);
    }
}

/// What the transform writes for each import specifier it moves: the
/// static imports and re-exports it hoists, and the literal `import()`
/// specifiers it rewrites in place. Vite's import analysis runs ahead of its
/// ssrTransform and writes each specifier as the url the module runner
/// fetches; a caller that resolves the specifiers itself does the same here,
/// in the transform's one parse.
pub trait Specifiers {
    /// The specifier to write for `spec` (`spec` itself to leave it), with
    /// whether it is a static import's.
    fn specifier(&mut self, spec: &str, is_static: bool) -> String;
}

/// Every specifier as written.
struct AsWritten;

impl Specifiers for AsWritten {
    fn specifier(&mut self, spec: &str, _is_static: bool) -> String {
        spec.to_string()
    }
}

/// Vite's `ssrTransform`: static imports and re-exports become hoisted
/// `__vite_ssr_import__` consts, exports become `__vite_ssr_exportName__`
/// getters, and import bindings, `import.meta` and `import()` are rewritten
/// in place. Unparseable input is returned unchanged.
pub fn ssr_transform(source: &str, path: &Path) -> String {
    ssr_transform_checked(source, path).unwrap_or_else(|_| source.to_string())
}

/// [`ssr_transform`], with a parse failure reported (the parser's first
/// message) instead of the input returned: a caller that feeds the output
/// to a module runner wants to know, since the runner would fail on the
/// `import` statements left in place.
pub fn ssr_transform_checked(source: &str, path: &Path) -> Result<String, String> {
    ssr_transform_specifiers(source, path, &mut AsWritten)
}

/// [`ssr_transform_checked`] with each import specifier written as
/// `specifiers` says (see [`Specifiers`]).
pub fn ssr_transform_specifiers(
    source: &str,
    path: &Path,
    specifiers: &mut dyn Specifiers,
) -> Result<String, String> {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    // Any diagnostic, not the fatal ones alone: a lexer error (an unterminated
    // string) ends the parse with a program cut off at the error and no fatal
    // flag, whose rewrite would leave the imports after it in place. Vite's
    // parser rejects on any diagnostic too.
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return Err(match parsed.diagnostics.first() {
            Some(d) => {
                let at = d
                    .labels
                    .first()
                    .map(|label| {
                        let (line, col) = line_col(source, label.offset() as usize);
                        format!(" ({line}:{col})")
                    })
                    .unwrap_or_default();
                format!("{}{at}", d.message)
            }
            None => "parse error".to_string(),
        });
    }
    let program = parsed.program;
    let scoping = SemanticBuilder::new()
        .build(&program)
        .semantic
        .into_scoping();

    let mut hoister = Hoister::new(&scoping, specifiers);
    for stmt in &program.body {
        hoister.statement(stmt);
    }
    let Hoister {
        imports,
        mut edits,
        hoisted_exports,
        hoisted_imports,
        specifiers,
        ..
    } = hoister;

    let mut collector = RefCollector {
        source,
        scoping: &scoping,
        imports: &imports,
        edits: Vec::new(),
        handled: HashSet::new(),
        specifiers,
    };
    collector.visit_program(&program);
    edits.extend(collector.edits);

    // Vite's order: every export getter at the file's start, then the imports
    // (each `export *` right after its own). A module in an import cycle
    // evaluates while this one waits on its first import's `await`; the
    // getters are already defined by then, so a hoisted function export of
    // this module is reachable from the cycle, as in ESM.
    let mut hoisted = hoisted_exports;
    hoisted.extend(hoisted_imports);
    Ok(apply(source, edits, &hoisted))
}

/// 1-based line and column of byte `offset` in `source`.
fn line_col(source: &str, offset: usize) -> (usize, usize) {
    let head = &source[..offset.min(source.len())];
    let line = head.matches('\n').count() + 1;
    let col = head.rfind('\n').map(|i| offset - i).unwrap_or(offset + 1);
    (line, col)
}

/// The top-level pass: hoisted import/export lines, the span edits that drop
/// the original statements, and the import bindings the reference pass
/// rewrites. `uid` numbers the `__vite_ssr_import_N__` consts in source order.
struct Hoister<'s> {
    scoping: &'s Scoping,
    imports: HashMap<SymbolId, String>,
    edits: Vec<Edit>,
    /// The export getters, hoisted ahead of the imports (Vite's order).
    hoisted_exports: Vec<String>,
    /// The imports in source order, an `__vite_ssr_exportAll__` after its own.
    hoisted_imports: Vec<String>,
    uid: usize,
    /// See [`Specifiers`]: what a hoisted import's specifier becomes.
    specifiers: &'s mut dyn Specifiers,
}

impl<'s> Hoister<'s> {
    fn new(scoping: &'s Scoping, specifiers: &'s mut dyn Specifiers) -> Self {
        Self {
            scoping,
            imports: HashMap::new(),
            edits: Vec::new(),
            hoisted_exports: Vec::new(),
            hoisted_imports: Vec::new(),
            uid: 0,
            specifiers,
        }
    }

    fn replace(&mut self, start: u32, end: u32, text: impl Into<String>) {
        self.edits.push(Edit {
            start,
            end,
            text: text.into(),
        });
    }

    fn remove(&mut self, start: u32, end: u32) {
        self.replace(start, end, String::new());
    }

    /// Hoists `const __vite_ssr_import_N__ = await __vite_ssr_import__(src)`,
    /// with Vite's `importedNames` metadata when there are named bindings, and
    /// returns N.
    fn hoist_import(&mut self, src: &str, names: &[String]) -> usize {
        let uid = self.uid;
        self.uid += 1;
        let meta = if names.is_empty() {
            String::new()
        } else {
            let list: Vec<String> = names.iter().map(|n| json_str(n)).collect();
            format!(", {{\"importedNames\":[{}]}}", list.join(","))
        };
        let src = self.specifiers.specifier(src, true);
        self.hoisted_imports.push(format!(
            "const __vite_ssr_import_{uid}__ = await __vite_ssr_import__({}{meta});",
            json_str(&src)
        ));
        uid
    }

    fn hoist_export(&mut self, name: &str, local_expr: &str) {
        self.hoisted_exports.push(export_name(name, local_expr));
    }

    fn statement(&mut self, stmt: &Statement) {
        match stmt {
            Statement::ImportDeclaration(imp) => self.import(imp),
            Statement::ExportDeclaration(exp) => {
                for name in declared_names(&exp.declaration) {
                    self.hoist_export(&name, &name);
                }
                self.remove(exp.span.start, exp.declaration.span().start);
            }
            Statement::ExportFromDeclaration(exp) => self.export_from(exp),
            Statement::ExportNamedDeclaration(exp) => self.export_named(exp),
            Statement::ExportDefaultDeclaration(exp) => self.export_default(exp),
            Statement::ExportAllDeclaration(exp) => self.export_all(exp),
            _ => {}
        }
    }

    fn import(&mut self, imp: &ImportDeclaration) {
        if imp.import_kind.is_type() {
            self.remove(imp.span.start, imp.span.end);
            return;
        }
        let uid = self.uid;
        let mut names: Vec<String> = Vec::new();
        for spec in imp.specifiers.iter().flatten() {
            let (local, repl) = match spec {
                ImportDeclarationSpecifier::ImportSpecifier(s) if s.import_kind.is_type() => {
                    continue
                }
                ImportDeclarationSpecifier::ImportSpecifier(s) => {
                    let name = men_name(&s.imported);
                    let repl = member(uid, &name);
                    names.push(name);
                    (&s.local, repl)
                }
                ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                    names.push("default".into());
                    (&s.local, member(uid, "default"))
                }
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                    (&s.local, format!("__vite_ssr_import_{uid}__"))
                }
            };
            if let Some(sym) = local.symbol_id.get() {
                self.imports.insert(sym, repl);
            }
        }
        self.hoist_import(crate::lit_str(imp.source.value), &names);
        self.remove(imp.span.start, imp.span.end);
    }

    fn export_from(&mut self, exp: &ExportFromDeclaration) {
        let value_specs: Vec<&ExportSpecifier> = exp
            .specifiers
            .iter()
            .filter(|s| !s.export_kind.is_type())
            .collect();
        if !exp.export_kind.is_type() && !value_specs.is_empty() {
            let names: Vec<String> = value_specs.iter().map(|s| men_name(&s.local)).collect();
            let uid = self.hoist_import(crate::lit_str(exp.source.value), &names);
            for (s, local) in value_specs.iter().zip(&names) {
                self.hoist_export(&men_name(&s.exported), &member(uid, local));
            }
        }
        self.remove(exp.span.start, exp.span.end);
    }

    fn export_named(&mut self, exp: &ExportNamedDeclaration) {
        if !exp.export_kind.is_type() {
            for s in exp.specifiers.iter().filter(|s| !s.export_kind.is_type()) {
                let local_expr = resolve_local_symbol(self.scoping, s)
                    .and_then(|sym| self.imports.get(&sym).cloned())
                    .unwrap_or_else(|| men_name(&s.local));
                self.hoist_export(&men_name(&s.exported), &local_expr);
            }
        }
        self.remove(exp.span.start, exp.span.end);
    }

    fn export_default(&mut self, exp: &ExportDefaultDeclaration) {
        // A named function or class keeps its binding: only `export default`
        // goes. Anything else is captured in `__vite_ssr_export_default__`.
        let named = match &exp.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                f.id.as_ref().map(|id| (id.name.to_string(), f.span.start))
            }
            ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                c.id.as_ref().map(|id| (id.name.to_string(), c.span.start))
            }
            _ => None,
        };
        match named {
            Some((name, decl_start)) => {
                self.hoist_export("default", &name);
                self.remove(exp.span.start, decl_start);
            }
            None => {
                self.hoist_export("default", "__vite_ssr_export_default__");
                self.replace(
                    exp.span.start,
                    exp.declaration.span().start,
                    "const __vite_ssr_export_default__ = ",
                );
            }
        }
    }

    fn export_all(&mut self, exp: &ExportAllDeclaration) {
        if !exp.export_kind.is_type() {
            let uid = self.hoist_import(crate::lit_str(exp.source.value), &[]);
            let ns = format!("__vite_ssr_import_{uid}__");
            match &exp.exported {
                Some(exported) => self.hoist_export(&men_name(exported), &ns),
                None => self
                    .hoisted_imports
                    .push(format!("__vite_ssr_exportAll__({ns});")),
            }
        }
        self.remove(exp.span.start, exp.span.end);
    }
}

pub fn ssr_transform_module(
    path: &Path,
    source: &str,
    opts: &crate::CompileOptions,
) -> Result<String, crate::CompileError> {
    ssr_transform_module_with_map(path, source, opts).map(|(code, _)| code)
}

/// The transformed module plus the compile step's source map (a data URL). The
/// SSR rewrite is line-preserving, so the map still locates every line of the
/// result in the original source (Vite's ssrFixStacktrace input).
pub fn ssr_transform_module_with_map(
    path: &Path,
    source: &str,
    opts: &crate::CompileOptions,
) -> Result<(String, Option<String>), crate::CompileError> {
    let compiled = crate::compile(path, source, opts)?;
    Ok((ssr_transform(&compiled.code, path), compiled.map_json))
}

fn resolve_local_symbol(scoping: &Scoping, s: &ExportSpecifier) -> Option<SymbolId> {
    if let ModuleExportName::IdentifierReference(r) = &s.local {
        let rid = r.reference_id.get()?;
        return scoping.get_reference(rid).symbol_id();
    }
    None
}

fn declared_names(decl: &Declaration) -> Vec<String> {
    let mut out = Vec::new();
    match decl {
        Declaration::VariableDeclaration(v) => {
            for d in &v.declarations {
                collect_pattern_names(&d.id, &mut out);
            }
        }
        Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.push(id.name.to_string());
            }
        }
        Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.push(id.name.to_string());
            }
        }
        _ => {}
    }
    out
}

fn collect_pattern_names(pat: &BindingPattern, out: &mut Vec<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.to_string()),
        BindingPattern::ObjectPattern(o) => {
            for p in &o.properties {
                collect_pattern_names(&p.value, out);
            }
            if let Some(rest) = &o.rest {
                collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(a) => {
            for el in a.elements.iter().flatten() {
                collect_pattern_names(el, out);
            }
            if let Some(rest) = &a.rest {
                collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => collect_pattern_names(&a.left, out),
    }
}

// Line-preserving: the hoisted imports/exports share the first line with the
// module's own code, and a removed span (an import statement, an `export`
// keyword) keeps its line breaks, so every line keeps its number and the
// compile step's source map still applies line for line (Vite gets the same
// effect from magic-string; the runner's stack rewriting relies on it).
fn apply(source: &str, mut edits: Vec<Edit>, hoisted: &[String]) -> String {
    edits.sort_by_key(|e| (e.start, e.end));
    let mut prefix_end = 0usize;
    if source.starts_with("#!") {
        prefix_end = source.find('\n').map(|i| i + 1).unwrap_or(source.len());
    }
    let mut out =
        String::with_capacity(source.len() + hoisted.iter().map(|h| h.len() + 1).sum::<usize>());
    out.push_str(&source[..prefix_end]);
    for line in hoisted {
        out.push_str(line);
        out.push(' ');
    }
    let mut pos = prefix_end as u32;
    for e in &edits {
        if e.start < pos {
            continue;
        }
        out.push_str(&source[pos as usize..e.start as usize]);
        out.push_str(&e.text);
        let removed = source[e.start as usize..e.end as usize]
            .matches('\n')
            .count();
        let kept = e.text.matches('\n').count();
        for _ in kept..removed {
            out.push('\n');
        }
        pos = e.end;
    }
    out.push_str(&source[pos as usize..]);
    out
}

#[cfg(test)]
mod tests {
    use super::{ssr_transform, ssr_transform_checked};
    use std::path::Path;

    fn t(src: &str) -> String {
        ssr_transform(src, Path::new("m.js"))
    }

    /// The specifier hook: every specifier of `./` written as its url.
    struct Urls;

    impl super::Specifiers for Urls {
        fn specifier(&mut self, spec: &str, _is_static: bool) -> String {
            match spec.strip_prefix("./") {
                Some(rest) => format!("/src/{rest}.js"),
                None => spec.to_string(),
            }
        }
    }

    #[test]
    fn specifiers_are_written_as_the_hook_says() {
        let o = super::ssr_transform_specifiers(
            "import { a } from './a';\nexport * from './b';\nexport { c } from './c';\nimport 'react';\nconst d = import('./d');\nconst e = import(`./e`);\nconst f = import(x);\n",
            Path::new("m.js"),
            &mut Urls,
        )
        .unwrap();
        assert!(
            o.contains("__vite_ssr_import__(\"/src/a.js\", {\"importedNames\":[\"a\"]})"),
            "{o}"
        );
        assert!(o.contains("__vite_ssr_import__(\"/src/b.js\")"), "{o}");
        assert!(
            o.contains("__vite_ssr_import__(\"/src/c.js\", {\"importedNames\":[\"c\"]})"),
            "{o}"
        );
        // A specifier the hook leaves is written as it was.
        assert!(o.contains("__vite_ssr_import__(\"react\")"), "{o}");
        // A literal dynamic import, a template with no substitution included,
        // is rewritten in place as a JSON string; a computed one is left.
        assert!(
            o.contains("__vite_ssr_dynamic_import__(\"/src/d.js\")"),
            "{o}"
        );
        assert!(
            o.contains("__vite_ssr_dynamic_import__(\"/src/e.js\")"),
            "{o}"
        );
        assert!(o.contains("__vite_ssr_dynamic_import__(x)"), "{o}");
        // Without a hook, the specifiers stay as written.
        let plain = t("import { a } from './a';\nconst d = import('./d');");
        assert!(plain.contains("__vite_ssr_import__(\"./a\""), "{plain}");
        assert!(
            plain.contains("__vite_ssr_dynamic_import__('./d')"),
            "{plain}"
        );
    }

    // Vite's order: the export getters ahead of the imports, so a module in an
    // import cycle, evaluating while this one awaits its first import, finds
    // this module's hoisted function export defined.
    #[test]
    fn export_getters_are_hoisted_ahead_of_the_imports() {
        let o = t("import { b } from './b';\nexport function mine() { return b() }");
        let getter = o.find("__vite_ssr_exportName__(\"mine\"").unwrap();
        let import = o.find("const __vite_ssr_import_0__ =").unwrap();
        assert!(getter < import, "{o}");
        // An `export *` stays right after its own import.
        let o = t(
            "export const x = 1;\nexport * from './d';\nimport { y } from './y';\nconsole.log(y)",
        );
        let x = o.find("__vite_ssr_exportName__(\"x\"").unwrap();
        let d = o.find("await __vite_ssr_import__(\"./d\")").unwrap();
        let all = o
            .find("__vite_ssr_exportAll__(__vite_ssr_import_0__);")
            .unwrap();
        let y = o.find("await __vite_ssr_import__(\"./y\"").unwrap();
        assert!(x < d && d < all && all < y, "{o}");
    }

    // Vite's onStatements: a statement without a `;` gets one, since the next
    // line may open with a rewritten `(0, ns.a)`.
    #[test]
    fn a_statement_without_a_semicolon_ends_in_one() {
        let o = t("import { a } from './a'\nconst y = 1\na()\nfunction f() {}\nif (y) { a()\n a() }\nswitch (y) { case 1: a()\n a() }\nlet last = a");
        assert!(
            o.contains("const y = 1;\n(0, __vite_ssr_import_0__.a)();\nfunction f() {}\n"),
            "{o}"
        );
        assert!(
            o.contains("{ (0, __vite_ssr_import_0__.a)();\n (0, __vite_ssr_import_0__.a)() }"),
            "a block's last statement is left alone: {o}"
        );
        assert!(
            o.contains(
                "case 1: (0, __vite_ssr_import_0__.a)();\n (0, __vite_ssr_import_0__.a)() }"
            ),
            "{o}"
        );
        assert!(
            o.ends_with("let last = (0, __vite_ssr_import_0__.a)"),
            "the program's last statement is left alone: {o}"
        );
        assert_eq!(o.matches('\n').count(), 8, "lines kept: {o}");
    }

    // A write to an import binding is the member as it is: `(0, ns.a)++`
    // would be a syntax error for the whole module; Vite's form throws at
    // the line when run.
    #[test]
    fn a_write_to_an_import_binding_is_not_wrapped() {
        let o = t("import { a } from './a';\na++;\na = 2;\n({ a } = o);\n[a] = [1];\nfor (a of []) {}\nconsole.log(a)");
        assert!(o.contains("__vite_ssr_import_0__.a++;"), "{o}");
        assert!(o.contains("__vite_ssr_import_0__.a = 2;"), "{o}");
        assert!(o.contains("({ a: __vite_ssr_import_0__.a } = o);"), "{o}");
        assert!(o.contains("[__vite_ssr_import_0__.a] = [1];"), "{o}");
        assert!(o.contains("for (__vite_ssr_import_0__.a of []) {}"), "{o}");
        assert!(
            o.contains("console.log((0, __vite_ssr_import_0__.a))"),
            "a read stays wrapped: {o}"
        );
    }

    // Vite's walker sees a function body as a block: its statements end in `;`
    // too, and so do the directives ahead of a body's statements (oxc keeps
    // them apart), since `'use client'` on a line of its own would call the
    // rewritten line after it.
    #[test]
    fn statements_of_a_function_body_and_directives_end_in_a_semicolon() {
        let o = t("'use client'\n'use strict'\nimport { a } from './a'\na()\nexport function f() {\n  'use strict'\n  const x = 1\n  a()\n}\nconst g = () => {\n  let y = 2\n  a.b()\n}\nclass K { m() { const z = 3\n a() } }\na()");
        assert!(
            o.contains("'use client';\n'use strict';\n\n(0, __vite_ssr_import_0__.a)();\n"),
            "{o}"
        );
        assert!(
            o.contains("{\n  'use strict';\n  const x = 1;\n  (0, __vite_ssr_import_0__.a)()\n}"),
            "{o}"
        );
        assert!(
            o.contains("{\n  let y = 2;\n  (0, __vite_ssr_import_0__.a).b()\n};"),
            "an arrow's body too, and the `const` it is the initializer of: {o}"
        );
        assert!(
            o.contains("{ const z = 3;\n (0, __vite_ssr_import_0__.a)() }"),
            "a method's body too: {o}"
        );
        assert_eq!(o.matches('\n').count(), 15, "lines kept: {o}");
        // A directive that ends in `;` keeps the one it has; a body's last
        // node, directive or not, is left alone.
        let o = t("'use strict';\nimport { a } from './a'\nfunction f() { 'use strict' }\nexport const n = a");
        assert!(
            o.contains("'use strict';\n\nfunction f() { 'use strict' }\n"),
            "{o}"
        );
        assert!(!o.contains(";;"), "{o}");
    }

    // A member name is a JS identifier name, else the bracket form, as Vite
    // writes it: Rust's alphabetic classes take `Ⓐ` and `²`, and `.Ⓐ` is a
    // syntax error for the whole module.
    #[test]
    fn a_non_identifier_import_name_takes_the_bracket_form() {
        let o = t("import { 'Ⓐ' as c, 'a²' as s, 'a-b' as d, ünïcode } from './a';\nconsole.log(c, s, d, ünïcode)");
        assert!(o.contains("__vite_ssr_import_0__[\"Ⓐ\"]"), "{o}");
        assert!(o.contains("__vite_ssr_import_0__[\"a²\"]"), "{o}");
        assert!(o.contains("__vite_ssr_import_0__[\"a-b\"]"), "{o}");
        assert!(o.contains("__vite_ssr_import_0__.ünïcode)"), "{o}");
    }

    // A lexer error ends oxc's parse with a program cut off at the error and no
    // fatal flag: the checked rewrite reports it (with its place) instead of
    // rewriting the part before it and leaving the imports after it in place.
    #[test]
    fn a_truncated_parse_is_reported() {
        let src = "import { a } from './a';\nfoo();\n'unterminated\nimport { b } from './b';";
        let err = ssr_transform_checked(src, Path::new("m.js")).unwrap_err();
        assert!(err.contains("(3:1)"), "{err}");
        assert_eq!(
            ssr_transform(src, Path::new("m.js")),
            src,
            "the unchecked form returns the input"
        );
        assert!(
            ssr_transform_checked("export default 1; export default 2", Path::new("m.js")).is_err()
        );
    }

    fn tts(src: &str) -> String {
        ssr_transform(src, Path::new("m.ts"))
    }

    #[test]
    fn default_import() {
        let o = t("import foo from 'vue';console.log(foo.bar)");
        assert!(
            o.contains(r#"await __vite_ssr_import__("vue", {"importedNames":["default"]})"#),
            "{o}"
        );
        assert!(o.contains("__vite_ssr_import_0__.default"), "{o}");
        assert!(!o.contains("import foo from"), "{o}");
    }

    #[test]
    fn named_import_call_wrapped() {
        let o = t("import { ref } from 'vue';function foo() { return ref(0) }");
        assert!(o.contains(r#"{"importedNames":["ref"]}"#), "{o}");
        assert!(o.contains("(0, __vite_ssr_import_0__.ref)(0)"), "{o}");
    }

    #[test]
    fn namespace_import_no_metadata() {
        let o = t("import * as vue from 'vue';vue.ref(0)");
        assert!(o.contains(r#"await __vite_ssr_import__("vue")"#), "{o}");
        assert!(!o.contains("importedNames"), "{o}");
        assert!(o.contains("(0, __vite_ssr_import_0__).ref(0)"), "{o}");
    }

    #[test]
    fn export_function_decl() {
        let o = t("export function foo() {}");
        assert!(
            o.contains(r#"__vite_ssr_exportName__("foo", () => { try { return foo } catch {} });"#),
            "{o}"
        );
        assert!(o.contains("function foo() {}"), "{o}");
        assert!(!o.contains("export function"), "{o}");
    }

    #[test]
    fn export_const_multiple() {
        let o = t("export const a = 1, b = 2");
        assert!(o.contains(r#"__vite_ssr_exportName__("a""#), "{o}");
        assert!(o.contains(r#"__vite_ssr_exportName__("b""#), "{o}");
        assert!(o.contains("const a = 1, b = 2"), "{o}");
    }

    #[test]
    fn specifier_export() {
        let o = t("const a = 1, b = 2; export { a, b as c }");
        assert!(
            o.contains(r#"__vite_ssr_exportName__("a", () => { try { return a } catch {} });"#),
            "{o}"
        );
        assert!(
            o.contains(r#"__vite_ssr_exportName__("c", () => { try { return b } catch {} });"#),
            "{o}"
        );
    }

    #[test]
    fn re_export_from() {
        let o = t("export { ref, computed as c } from 'vue'");
        assert!(o.contains(r#"{"importedNames":["ref","computed"]}"#), "{o}");
        assert!(o.contains(r#"return __vite_ssr_import_0__.ref"#), "{o}");
        assert!(
            o.contains(r#"return __vite_ssr_import_0__.computed"#),
            "{o}"
        );
    }

    #[test]
    fn export_all() {
        let o = t("export * from 'vue'");
        assert!(o.contains(r#"await __vite_ssr_import__("vue")"#), "{o}");
        assert!(
            o.contains("__vite_ssr_exportAll__(__vite_ssr_import_0__);"),
            "{o}"
        );
    }

    #[test]
    fn export_all_as_ns() {
        let o = t("export * as foo from 'vue'");
        assert!(
            o.contains(
                r#"__vite_ssr_exportName__("foo", () => { try { return __vite_ssr_import_0__ }"#
            ),
            "{o}"
        );
    }

    #[test]
    fn export_default_expr() {
        let o = t("export default {}");
        assert!(o.contains("const __vite_ssr_export_default__ = {}"), "{o}");
        assert!(o.contains(r#"__vite_ssr_exportName__("default", () => { try { return __vite_ssr_export_default__ }"#), "{o}");
    }

    #[test]
    fn export_default_named_function() {
        let o = t("export default function foo() {}\nfoo.prototype = {};");
        assert!(
            o.contains(r#"__vite_ssr_exportName__("default", () => { try { return foo }"#),
            "{o}"
        );
        assert!(o.contains("function foo() {}"), "{o}");
        assert!(!o.contains("export default"), "{o}");
    }

    #[test]
    fn dynamic_import() {
        let o = t("export const i = () => import('./foo')");
        assert!(o.contains("__vite_ssr_dynamic_import__('./foo')"), "{o}");
    }

    #[test]
    fn import_meta() {
        let o = t("console.log(import.meta.url)");
        assert!(o.contains("__vite_ssr_import_meta__.url"), "{o}");
    }

    #[test]
    fn hoist_import_to_top() {
        let o = t("path.resolve('x');import path from 'node:path';");
        // the import const must precede the use
        let import_at = o.find("__vite_ssr_import__").unwrap();
        let use_at = o.find(".resolve").unwrap();
        assert!(import_at < use_at, "{o}");
        assert!(
            o.contains("(0, __vite_ssr_import_0__.default).resolve"),
            "{o}"
        );
    }

    #[test]
    fn shadowed_local_not_rewritten() {
        let o = t("import { fn } from 'vue';function A(){ const fn = () => {}; return fn; }");
        assert!(
            o.contains("const fn = () => {}; return fn;"),
            "shadowed fn rewritten: {o}"
        );
    }

    #[test]
    fn shorthand_property_expanded() {
        let o = t("import { inject } from 'vue';const a = { inject }");
        assert!(
            o.contains("{ inject: (0, __vite_ssr_import_0__.inject) }"),
            "{o}"
        );
    }

    #[test]
    fn method_key_not_rewritten_call_is() {
        let o = t("import { fn } from 'vue';class A { fn() { fn() } }");
        assert!(
            o.contains("fn() { (0, __vite_ssr_import_0__.fn)() }"),
            "{o}"
        );
    }

    #[test]
    fn type_only_import_is_dropped() {
        let o = tts("import type { X } from './t';\nconst y = 1;");
        assert!(
            !o.contains("__vite_ssr_import__"),
            "type import emitted a runtime import: {o}"
        );
        assert!(!o.contains("import type"), "{o}");
    }

    #[test]
    fn inline_type_specifier_is_skipped() {
        let o = tts("import { a, type B } from './m';\nconsole.log(a)");
        assert!(
            o.contains(r#"{"importedNames":["a"]}"#),
            "type spec leaked into importedNames: {o}"
        );
        assert!(o.contains("(0, __vite_ssr_import_0__.a)"), "{o}");
        assert!(
            !o.contains("__vite_ssr_import_0__.B"),
            "type spec was referenced: {o}"
        );
    }

    #[test]
    fn type_only_export_from_is_dropped() {
        let o = tts("export type { T } from './t';\nexport const v = 1;");
        assert!(
            !o.contains("__vite_ssr_import__"),
            "type re-export emitted a runtime import: {o}"
        );
        assert!(o.contains(r#"__vite_ssr_exportName__("v""#), "{o}");
    }

    #[test]
    fn type_only_export_star_is_dropped() {
        let o = tts("export type * from './t';\nexport const v = 1;");
        assert!(
            !o.contains("__vite_ssr_import__"),
            "type export* emitted a runtime import: {o}"
        );
        assert!(!o.contains("__vite_ssr_exportAll__"), "{o}");
        assert!(o.contains(r#"__vite_ssr_exportName__("v""#), "{o}");
    }

    #[test]
    fn inline_type_export_specifier_is_skipped() {
        let o = tts("const a = 1; export { a, type T }");
        assert!(o.contains(r#"__vite_ssr_exportName__("a""#), "{o}");
        assert!(
            !o.contains(r#"__vite_ssr_exportName__("T""#),
            "type export spec leaked: {o}"
        );
    }

    #[test]
    fn composes_ts_strip_then_ssr_transform() {
        use super::ssr_transform_module;
        use crate::CompileOptions;
        let src =
            "import { helper } from './u';\nexport const x: number = helper(1);\nexport default 2;";
        let o = ssr_transform_module(Path::new("c.ts"), src, &CompileOptions::prod()).unwrap();
        assert!(!o.contains("import { helper"), "import survived: {o}");
        assert!(o.contains(r#"await __vite_ssr_import__("./u""#), "{o}");
        assert!(o.contains(".helper)("), "ref rewritten to member call: {o}");
        assert!(o.contains(r#"__vite_ssr_exportName__("x""#), "{o}");
        assert!(o.contains(r#"__vite_ssr_exportName__("default""#), "{o}");
        assert!(!o.contains(": number"), "TS type survived: {o}");
    }

    #[test]
    fn rewrite_keeps_every_line_in_place() {
        let src = "import {\n  a,\n  b,\n} from './u';\nimport d from './d';\nexport const x = a(b);\nexport default function f() {\n  return d + x;\n}\n";
        let o = t(src);
        assert_eq!(o.lines().count(), src.lines().count(), "{o}");
        let out_lines: Vec<&str> = o.lines().collect();
        let src_lines: Vec<&str> = src.lines().collect();
        assert!(
            out_lines[0].contains("__vite_ssr_import__(\"./u\""),
            "hoisted on line 1: {o}"
        );
        assert!(
            out_lines[0].contains("__vite_ssr_exportName__(\"x\""),
            "{o}"
        );
        assert!(out_lines[5].contains("const x = "), "line 6 keeps `x`: {o}");
        assert_eq!(src_lines[5], "export const x = a(b);");
        assert!(
            out_lines[6].starts_with("function f() {"),
            "line 7 keeps `f`: {o}"
        );
        assert_eq!(
            out_lines[7],
            "  return (0, __vite_ssr_import_1__.default) + x;"
        );
    }

    #[test]
    fn module_with_map_returns_the_compile_map() {
        use super::ssr_transform_module_with_map;
        use crate::CompileOptions;
        let src = "import { helper } from './u';\nexport const x: number = helper(1);";
        let (code, map) =
            ssr_transform_module_with_map(Path::new("c.ts"), src, &CompileOptions::dev()).unwrap();
        assert!(code.contains("__vite_ssr_import__"), "{code}");
        let map = map.expect("dev compile carries a source map");
        // Raw JSON since the encode-at-serve split (Vite's genSourceMapUrl
        // builds the data URL per send).
        assert!(
            map.trim_start().starts_with('{') && map.contains("\"mappings\""),
            "{map}"
        );
    }

    #[test]
    fn composes_jsx_strip_then_ssr_transform() {
        use super::ssr_transform_module;
        use crate::CompileOptions;
        let src = "import { wrap } from './ui';\nexport const C = () => wrap(<div className=\"x\">hi</div>);";
        let o = ssr_transform_module(Path::new("c.tsx"), src, &CompileOptions::prod()).unwrap();
        assert!(!o.contains("<div"), "JSX survived: {o}");
        assert!(
            o.contains(r#"await __vite_ssr_import__("./ui""#),
            "user import transformed: {o}"
        );
        assert!(o.contains(".wrap)("), "user import ref rewritten: {o}");
        assert!(o.contains(r#"__vite_ssr_exportName__("C""#), "{o}");
        assert!(
            !o.contains("\nimport "),
            "an import statement survived: {o}"
        );
    }

    // ---- Vite's ssrTransform scope-tracking suite (ssrTransform.spec.ts),
    // ported case for case: a shadowed binding is NEVER rewritten while the
    // same name outside the shadow IS. oj rewrites from oxc semantic
    // reference_ids, which should get these right structurally; this suite
    // pins each shape Vite regression-tested (#5472 #5727 #6520 #16452 #2221
    // #9585 #10386 #23232 and friends) so a rewrite-strategy change cannot
    // silently regress one.

    #[test]
    fn scope_label_collision_not_rewritten() {
        let o = t("import { query } from 'vue';function foo() { query: while (true) { continue query; break query } }");
        assert!(
            o.contains("query: while (true) { continue query; break query }"),
            "{o}"
        );
    }

    #[test]
    fn scope_shadow_object_destructuring() {
        let o = t("import { fn } from 'vue';function A(){ let {fn, test} = {fn: 'foo', test: 'bar'}; return { fn }; }");
        assert!(
            o.contains("return { fn };"),
            "shorthand of a destructured shadow was rewritten: {o}"
        );
        assert!(!o.contains("fn: (0,"), "{o}");
    }

    #[test]
    fn scope_shadow_array_destructuring() {
        let o = t("import { fn } from 'vue';function A(){ let [fn, test] = ['foo', 'bar']; return { fn }; }");
        assert!(o.contains("return { fn };"), "{o}");
    }

    #[test]
    fn scope_default_value_in_nested_template_arg_rewritten() {
        let o = t("import { fn } from 'vue';function A({foo = `test${fn}`} = {}){ return {}; }");
        assert!(o.contains("__vite_ssr_import_0__.fn"), "{o}");
    }

    #[test]
    fn scope_default_value_of_destructuring_param_rewritten() {
        let o = t("import { fn } from 'vue';function A({foo = fn}){ return {}; }");
        assert!(o.contains("__vite_ssr_import_0__.fn"), "{o}");
    }

    #[test]
    fn scope_shadow_function_declaration() {
        let o = t("import { fn } from 'vue';function A(){ function fn() {}; return { fn }; }");
        assert!(o.contains("return { fn };"), "{o}");
    }

    #[test]
    fn scope_shadow_function_expression_name() {
        let o = t("import {fn} from './vue';var a = function() { return function fn() { console.log(fn) } }");
        assert!(
            o.contains("console.log(fn)"),
            "a function expression's own name was rewritten: {o}"
        );
    }

    #[test]
    fn scope_shadow_function_expression_name_in_global_scope() {
        let o = t("import {fn} from './vue';foo(function fn(a = fn) { console.log(fn) })");
        assert!(o.contains("function fn(a = fn) { console.log(fn) }"), "{o}");
    }

    #[test]
    fn scope_shadow_class_declaration() {
        let o = t("import { cls } from 'vue';function A(){ class cls {} return { cls }; }");
        assert!(o.contains("return { cls };"), "{o}");
    }

    #[test]
    fn scope_shadow_class_expression_name() {
        let o = t("import { cls } from './vue';var a = function() { return class cls { constructor() { console.log(cls) } } }");
        assert!(o.contains("console.log(cls)"), "{o}");
    }

    #[test]
    fn scope_shadow_class_expression_name_in_global_scope() {
        let o =
            t("import { cls } from './vue';foo(class cls { constructor() { console.log(cls) } })");
        assert!(o.contains("console.log(cls)"), "{o}");
    }

    #[test]
    fn scope_shadow_catch_clause() {
        let o = t("import {error} from './dependency';try {} catch(error) {}");
        assert!(
            o.contains("catch(error) {}") || o.contains("catch (error) {}"),
            "{o}"
        );
        assert!(!o.contains("catch(__vite"), "{o}");
    }

    #[test]
    fn scope_imported_super_class_usable_in_extends() {
        // #2221: `class A extends Foo` needs the import usable in extends
        // position (Vite declares a local; a direct member expression is an
        // equally valid rewrite; loading the module must work either way).
        let o = t("import { Foo } from './dependency';class A extends Foo {}");
        // oj rewrites the extends position directly (wrapped member read);
        // Vite declares a local first. Both load correctly.
        assert!(o.contains("__vite_ssr_import_0__.Foo"), "{o}");
        assert!(!o.contains("extends Foo {}"), "{o}");
    }

    #[test]
    fn scope_computed_destructure_key_rewritten_value_shadowed() {
        // #23232: the computed KEY reads the import; the bound VALUE shadows.
        let o =
            t("import { key } from 'foo';function declaration({ [key]: value = null } = {}) {}");
        assert!(o.contains("__vite_ssr_import_0__.key"), "{o}");
        assert!(o.contains("]: value"), "{o}");
        let o = t("import { key } from 'foo';class Foo { method({ [key]: value } = {}) {} }");
        assert!(o.contains("__vite_ssr_import_0__.key"), "{o}");
        assert!(o.contains("]: value"), "{o}");
    }

    #[test]
    fn scope_destructured_params_preserve_shadowing() {
        let o = t(concat!(
            "import { key } from 'foo';\n",
            "function shorthand({ key } = {}) { return key }\n",
            "function aliased({ prop: key } = {}) { return key }\n",
            "function defaulted({ key = 'default' } = {}) { return key }\n",
            "function array([key] = []) { return key }\n",
            "function plain(key) { return key }\n",
            "console.log(key)\n",
        ));
        // Five shadowed returns stay bare; only the global read rewrites.
        assert_eq!(o.matches("return key").count(), 5, "{o}");
        assert!(
            o.contains("console.log((0, __vite_ssr_import_0__.key))")
                || o.contains("console.log(__vite_ssr_import_0__.key)"),
            "{o}"
        );
    }

    #[test]
    fn scope_object_destructure_alias_shadows() {
        let o = t("import { n } from 'foo';const a = () => { const { type: n = 'bar' } = {}; console.log(n) }");
        assert!(
            o.contains("console.log(n)"),
            "aliased destructure shadow was rewritten: {o}"
        );
    }

    #[test]
    fn scope_computed_key_reads_import_in_block() {
        // #9585: the computed key uses the import; the bound name shadows in
        // its block only.
        let o = t("import { n, m } from 'foo';const foo = {};{ const { [n]: m } = foo }");
        assert!(o.contains("__vite_ssr_import_0__.n"), "{o}");
        assert!(o.contains("]: m }"), "the bound name was rewritten: {o}");
    }

    #[test]
    fn scope_destructuring_assignments() {
        let o = t(concat!(
            "import { key } from 'foo';\n",
            "let value;\n",
            "const object = {};\n",
            "({ [key]: value = key } = object);\n",
            "[value = key] = [];\n",
            "function shadowed(key) { ({ key } = object); ({ alias: key } = object); [key] = []; return key }\n",
        ));
        // Three import reads (computed key, its default, the array default);
        // every shadowed assignment target inside `shadowed` stays bare.
        assert!(o.matches("__vite_ssr_import_0__.key").count() >= 3, "{o}");
        assert!(
            o.contains("({ key } = object)"),
            "a shadowed assignment target was rewritten: {o}"
        );
        assert!(o.contains("({ alias: key } = object)"), "{o}");
        assert!(o.contains("return key }"), "{o}");
    }

    #[test]
    fn scope_nested_object_destructure_alias() {
        let o = t(concat!(
            "import { remove, add, get, set, rest, objRest } from 'vue';\n",
            "function a() {\n",
            "  const { o: { remove }, a: { b: { c: [ add ] }}, d: [{ get }, set, ...rest], ...objRest } = foo;\n",
            "  remove(); add(); get(); set(); rest(); objRest();\n",
            "}\n",
            "remove(); add(); get(); set(); rest(); objRest();\n",
        ));
        // Inside a(): every name is a destructured local, no rewrites.
        assert!(
            o.contains("remove(); add(); get(); set(); rest(); objRest();"),
            "{o}"
        );
        // Outside: every call rewrites.
        for name in ["remove", "add", "get", "set", "rest", "objRest"] {
            assert!(
                o.contains(&format!("__vite_ssr_import_0__.{name})()")),
                "global {name} not rewritten: {o}"
            );
        }
    }

    #[test]
    fn scope_class_props() {
        let o = t(concat!(
            "import { remove, add, update, del, call } from 'vue';\n",
            "class A { remove = 1\n add = null\n update = update\n del = () => del()\n call = call(4) }\n",
            "remove(2); add(4);\n",
        ));
        assert!(
            o.contains("remove = 1"),
            "a class prop KEY was rewritten: {o}"
        );
        assert!(o.contains("__vite_ssr_import_0__.update"), "{o}");
        assert!(!o.contains("__vite_ssr_import_0__.remove = 1"), "{o}");
        assert!(o.contains("(0, __vite_ssr_import_0__.del)()"), "{o}");
        assert!(o.contains("(0, __vite_ssr_import_0__.call)(4)"), "{o}");
        assert!(o.contains("(0, __vite_ssr_import_0__.remove)(2)"), "{o}");
    }

    #[test]
    fn scope_class_methods() {
        let o = t(concat!(
            "import foo from 'foo';\n",
            "const bar = 'bar';\n",
            "class A { foo() {}\n [foo]() {}\n [bar]() {}\n #foo() {}\n bar(foo) {} }\n",
        ));
        assert!(o.contains("foo() {}"), "a method NAME was rewritten: {o}");
        assert!(
            o.contains("__vite_ssr_import_0__.default"),
            "the computed method key was not rewritten: {o}"
        );
        assert!(o.contains("[bar]() {}"), "{o}");
        assert!(o.contains("#foo() {}"), "{o}");
        assert!(
            o.contains("bar(foo) {}"),
            "a method PARAM was rewritten: {o}"
        );
    }

    #[test]
    fn scope_function_scope_declarations_shadow_before_their_line() {
        // Vite's 'declare scope': consts and function declarations shadow the
        // import across the WHOLE function scope, including reads above the
        // declaration line.
        let o = t(concat!(
            "import { aaa, bbb, ccc, ddd } from 'vue';\n",
            "function foobar() { ddd();\n",
            "  const aaa = () => { bbb(ccc); ddd() };\n",
            "  const bbb = () => {};\n",
            "  const ccc = 1;\n",
            "  function ddd() {}\n",
            "  aaa(); bbb(); ccc();\n",
            "}\n",
            "aaa(); bbb();\n",
        ));
        assert!(
            o.contains("function foobar() { ddd();"),
            "hoisted fn shadow missed: {o}"
        );
        assert!(
            o.contains("bbb(ccc); ddd()"),
            "TDZ-positioned shadows rewritten: {o}"
        );
        assert!(o.contains("(0, __vite_ssr_import_0__.aaa)()"), "{o}");
        assert!(o.contains("(0, __vite_ssr_import_0__.bbb)()"), "{o}");
    }

    #[test]
    fn scope_condition_blocks_and_class_constructor() {
        let o = t(concat!(
            "import { foo, bar } from 'foobar';\n",
            "if (false) { const foo = 'foo'; console.log(foo) }\n",
            "else if (false) { const [bar] = ['bar']; console.log(bar) }\n",
            "else { console.log(foo); console.log(bar) }\n",
        ));
        assert!(o.contains("const foo = 'foo'; console.log(foo)"), "{o}");
        assert!(o.contains("const [bar] = ['bar']; console.log(bar)"), "{o}");
        assert!(
            o.contains("console.log(__vite_ssr_import_0__.foo)")
                || o.contains("console.log((0, __vite_ssr_import_0__.foo))"),
            "{o}"
        );
    }

    #[test]
    fn scope_var_hoists_to_function_scope() {
        // #10386: `var` inside a block shadows for the whole enclosing
        // function, so the return below the block is NOT the import.
        let o = t(concat!(
            "import { foo, bar } from 'foobar';\n",
            "function test() { if (true) { var foo = () => { var why = 'would' }, bar = 'someone' } return [foo, bar] }\n",
        ));
        assert!(
            o.contains("return [foo, bar]"),
            "var-hoisted shadows were rewritten: {o}"
        );
    }
}
