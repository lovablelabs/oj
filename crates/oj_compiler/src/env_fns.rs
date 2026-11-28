// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! TanStack Start's environment functions, compiled per environment the way
//! its start-compiler does (handleCreateIsomorphicFn, handleEnvOnly), so the
//! other side's code never reaches a bundle:
//!
//! - `createIsomorphicFn().server(s).client(c)` becomes this side's function,
//!   or a no-op when it has none; the chain may start from a module variable
//!   holding an isomorphic function (`const iso = createIsomorphicFn()`),
//!   which Start resolves through its binding, while a bare
//!   `createIsomorphicFn()` is no candidate and stays as written;
//! - `createServerOnlyFn(f)` / `createClientOnlyFn(f)` become `f` on their
//!   side, and a function that throws on the other: found anywhere under the
//!   factory's own name, and under a renamed import only as a module
//!   variable's initializer, as Start's candidate scan has it;
//! - `createMiddleware()` chains lose their `.server(..)`, `.validator(..)`
//!   and `.inputValidator(..)` links on the client (handleCreateMiddleware),
//!   keeping `.middleware(..)` and `.client(..)`.
//!
//! A call counts when its factory is imported from a `@tanstack/*` module
//! (the framework packages re-export `@tanstack/start-fn-stubs`), by name or
//! through a namespace import, or by name from a module the caller found
//! re-exports TanStack's ([`foreign_factory_imports`], [`reexport_of`]), as
//! TanStack resolves an import through the modules that re-export it. The
//! app's Start instance (`createStart(..)`, declared in the module or in one
//! the caller found declares it: [`instance_imports`],
//! [`declares_start_instance`]) carries a typed `createMiddleware`, so
//! `startInstance.createMiddleware()` is the factory's call too, as TanStack's
//! compiler resolves it (a call on what `createStart` made is a Builder, and
//! `.server(..)` on a Builder a Middleware). Edits keep the module's line count. As
//! TanStack's compiler does after it, the bindings only the dropped side used
//! go too, so the other side's imports are not bundled.

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, BindingPattern, CallExpression, Expression, ImportDeclarationSpecifier,
    ModuleExportName, Program, Statement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use std::collections::HashSet;

/// The environment a module is compiled for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Env {
    Client,
    Server,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Factory {
    Isomorphic,
    ServerOnly,
    ClientOnly,
    Middleware,
    /// `createStart`, whose instance carries `createMiddleware`.
    Start,
}

const FACTORIES: [(&str, Factory); 5] = [
    ("createIsomorphicFn", Factory::Isomorphic),
    ("createServerOnlyFn", Factory::ServerOnly),
    ("createClientOnlyFn", Factory::ClientOnly),
    ("createMiddleware", Factory::Middleware),
    ("createStart", Factory::Start),
];

/// The middleware links the client drops (handleCreateMiddleware's
/// `stripMethodCall`s): the server implementation and its input validation.
const SERVER_MIDDLEWARE_LINKS: [&str; 3] = ["server", "validator", "inputValidator"];

/// An isomorphic chain's links, and the calls that make it a candidate.
const ISOMORPHIC_LINKS: [&str; 2] = ["server", "client"];

/// The calls a middleware chain must end in to be a compiler candidate
/// (Start's `candidateCallIdentifier`). Only a chain's outermost call is one
/// (the calls inside it are the chain's own links), and from it the compiler
/// records the innermost link of each name, so it drops at most one
/// `.server(..)`, `.validator(..)` and `.inputValidator(..)` each, and none
/// of a chain ending in another link (`createMiddleware().server(s).validator(v)`).
const MIDDLEWARE_CANDIDATES: [&str; 3] = ["server", "client", "createMiddlewares"];

/// `code` with its environment functions compiled for `env`; `None` when it
/// has none. `path` picks the parser's language. Like TanStack's compiler, it
/// fails when this side's implementation is not a plain expression
/// (`createIsomorphicFn().client(func) must be called with a function!`).
pub fn rewrite_env_fns(code: &str, path: &str, env: Env) -> Result<Option<String>, String> {
    rewrite_env_fns_with(code, path, env, &[], &[])
}

/// [`rewrite_env_fns`], also counting the `(source, name)` imports in
/// `reexported` as TanStack's factories and those in `instances` as the
/// app's Start instance.
pub fn rewrite_env_fns_with(
    code: &str,
    path: &str,
    env: Env,
    reexported: &[(String, String)],
    instances: &[(String, String)],
) -> Result<Option<String>, String> {
    if !has_factory_name(code) {
        return Ok(None);
    }
    let mut out = code.to_string();
    let mut changed = false;
    let mut map = crate::dce::EditMap::default();
    // A factory call inside a kept function is compiled on the next pass,
    // once the call around it is gone.
    for _ in 0..16 {
        let Some((next, nested, step)) = rewrite_outermost(&out, path, env, reexported, instances)?
        else {
            break;
        };
        out = next;
        map.push(step);
        changed = true;
        if !nested {
            break;
        }
    }
    Ok(changed.then(|| drop_dead_bindings(code, out, path, &map)))
}

/// Whether `code` names one of the factories (the compile's cheap gate).
pub fn has_factory_name(code: &str) -> bool {
    FACTORIES.iter().any(|(name, _)| code.contains(name))
}

/// The `(source, name)` imports of a factory name from outside `@tanstack/*`
/// (`import { createIsomorphicFn } from "~/lib/start"`): the ones whose module
/// re-exports TanStack's go to [`rewrite_env_fns_with`].
pub fn foreign_factory_imports(code: &str, path: &str) -> Vec<(String, String)> {
    if !has_factory_name(code) {
        return Vec::new();
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type(path)).parse();
    let mut out = Vec::new();
    for statement in &parsed.program.body {
        let Statement::ImportDeclaration(import) = statement else {
            continue;
        };
        if import.source.value.starts_with("@tanstack/") {
            continue;
        }
        for specifier in import.specifiers.iter().flatten() {
            if let ImportDeclarationSpecifier::ImportSpecifier(s) = specifier {
                let imported = export_name(&s.imported);
                if factory_named(imported).is_some() {
                    out.push((
                        crate::lit_str(import.source.value).to_string(),
                        imported.to_string(),
                    ));
                }
            }
        }
    }
    out
}

/// Where a module's export `name` comes from, when it re-exports it.
#[derive(Debug, PartialEq, Eq)]
pub enum ReExport {
    /// A factory of a `@tanstack/*` module.
    TanStack,
    /// Export `name` of module `source`.
    From { source: String, name: String },
    /// One of these `export *` sources, if any has it.
    Stars(Vec<String>),
}

/// How `code` (a module) exports `name`: `export { x as name } from`, an
/// import it exports again, or `export *`; `None` when it defines it itself.
pub fn reexport_of(code: &str, path: &str, name: &str) -> Option<ReExport> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type(path)).parse();
    let from = |source: &str, imported: &str| {
        if source.starts_with("@tanstack/") && factory_named(imported).is_some() {
            ReExport::TanStack
        } else {
            ReExport::From {
                source: source.to_string(),
                name: imported.to_string(),
            }
        }
    };
    let mut local = None;
    let mut stars = Vec::new();
    for statement in &parsed.program.body {
        match statement {
            Statement::ExportFromDeclaration(export) => {
                for s in &export.specifiers {
                    if export_name(&s.exported) == name {
                        return Some(from(
                            crate::lit_str(export.source.value),
                            export_name(&s.local),
                        ));
                    }
                }
            }
            Statement::ExportNamedDeclaration(export) => {
                for s in &export.specifiers {
                    if export_name(&s.exported) == name {
                        local = Some(export_name(&s.local).to_string());
                    }
                }
            }
            Statement::ExportAllDeclaration(export) if export.exported.is_none() => {
                stars.push(crate::lit_str(export.source.value).to_string());
            }
            _ => {}
        }
    }
    if let Some(local) = local {
        for statement in &parsed.program.body {
            let Statement::ImportDeclaration(import) = statement else {
                continue;
            };
            for specifier in import.specifiers.iter().flatten() {
                if let ImportDeclarationSpecifier::ImportSpecifier(s) = specifier {
                    if s.local.name == local.as_str() {
                        return Some(from(
                            crate::lit_str(import.source.value),
                            export_name(&s.imported),
                        ));
                    }
                }
            }
        }
        return None;
    }
    if stars.iter().any(|s| s.starts_with("@tanstack/")) && factory_named(name).is_some() {
        return Some(ReExport::TanStack);
    }
    (!stars.is_empty()).then_some(ReExport::Stars(stars))
}

/// The `(source, name)` imports from outside `@tanstack/*` the module calls
/// `createMiddleware` on (`startInstance.createMiddleware()`, however the
/// chain is laid out or wrapped: a line break before the `.`, parentheses,
/// `startInstance!`), or keeps in a module variable (`const s =
/// startInstance`), a default import as `default`: the ones whose module
/// declares a Start instance go to [`rewrite_env_fns_with`].
pub fn instance_imports(code: &str, path: &str) -> Vec<(String, String)> {
    // A member call, however it is laid out, has the `.` before the name.
    if !code.contains(".createMiddleware") {
        return Vec::new();
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type(path)).parse();
    let mut imports = Vec::new();
    for statement in &parsed.program.body {
        let Statement::ImportDeclaration(import) = statement else {
            continue;
        };
        if import.source.value.starts_with("@tanstack/") {
            continue;
        }
        for specifier in import.specifiers.iter().flatten() {
            let (local, imported) = match specifier {
                ImportDeclarationSpecifier::ImportSpecifier(s) => {
                    (s.local.name.as_str(), export_name(&s.imported))
                }
                ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                    (s.local.name.as_str(), "default")
                }
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => continue,
            };
            imports.push((local, crate::lit_str(import.source.value), imported));
        }
    }
    if imports.is_empty() {
        return Vec::new();
    }
    let mut called = CalledAsInstance::default();
    called.visit_program(&parsed.program);
    if called.names.is_empty() {
        return Vec::new();
    }
    // What a variable `createMiddleware` is called on aliases is called on
    // too (`const s = startInstance; s.createMiddleware()`), to a fixed point.
    let declarators: Vec<_> = module_declarators(&parsed.program).collect();
    loop {
        let before = called.names.len();
        for (name, init) in &declarators {
            if let Expression::Identifier(id) = init.get_inner_expression() {
                if called.names.contains(*name) {
                    called.names.insert(id.name.to_string());
                }
            }
        }
        if called.names.len() == before {
            break;
        }
    }
    imports
        .into_iter()
        .filter(|(local, _, _)| called.names.contains(*local))
        .map(|(_, source, imported)| (source.to_string(), imported.to_string()))
        .collect()
}

/// The identifiers `createMiddleware` is called on.
#[derive(Default)]
struct CalledAsInstance {
    names: HashSet<String>,
}

impl<'a> Visit<'a> for CalledAsInstance {
    fn visit_static_member_expression(&mut self, m: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if m.property.name == "createMiddleware" && !m.optional {
            if let Expression::Identifier(id) = m.object.get_inner_expression() {
                self.names.insert(id.name.to_string());
            }
        }
        walk::walk_static_member_expression(self, m);
    }
}

/// Whether `code` (a module) exports `name` as a Start instance: a module
/// variable initialized with `createStart(..)` (the factory imported from
/// `@tanstack/*`), exported where it is declared or by an export list, or
/// `export default createStart(..)` for `default`. The `(source, name)`
/// imports in `reexported` count as TanStack's factories, as in
/// [`rewrite_env_fns_with`] (`createStart` from a module of the app that
/// re-exports it: [`foreign_factory_imports`]).
pub fn declares_start_instance(
    code: &str,
    path: &str,
    name: &str,
    reexported: &[(String, String)],
) -> bool {
    if !code.contains("createStart") {
        return false;
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type(path)).parse();
    let mut bindings = Bindings::of(&parsed.program, reexported, &[]);
    bindings.find_held(&parsed.program, Held::Instance);
    let is_instance = |expr: &Expression| bindings.is_instance(expr);
    for statement in &parsed.program.body {
        match statement {
            Statement::ExportDeclaration(export) => {
                if let oxc_ast::ast::Declaration::VariableDeclaration(var) = &export.declaration {
                    if var.declarations.iter().any(|d| {
                        matches!(&d.id, BindingPattern::BindingIdentifier(id) if id.name == name)
                            && d.init.as_ref().is_some_and(is_instance)
                    }) {
                        return true;
                    }
                }
            }
            Statement::ExportNamedDeclaration(export) => {
                if export.specifiers.iter().any(|s| {
                    export_name(&s.exported) == name
                        && bindings
                            .instances
                            .iter()
                            .any(|i| i == export_name(&s.local))
                }) {
                    return true;
                }
            }
            Statement::ExportDefaultDeclaration(export) if name == "default" => {
                if let Some(expr) = export.declaration.as_expression() {
                    if is_instance(expr) {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn export_name<'a>(name: &'a ModuleExportName) -> &'a str {
    match name {
        ModuleExportName::IdentifierName(id) => id.name.as_str(),
        ModuleExportName::IdentifierReference(id) => id.name.as_str(),
        ModuleExportName::StringLiteral(lit) => crate::lit_str(lit.value),
    }
}

fn factory_named(name: &str) -> Option<Factory> {
    FACTORIES.iter().find(|(n, _)| *n == name).map(|(_, f)| *f)
}

fn rewrite_outermost(
    code: &str,
    path: &str,
    env: Env,
    reexported: &[(String, String)],
    instances: &[(String, String)],
) -> Result<Option<(String, bool, Vec<crate::dce::Replaced>)>, String> {
    #[cfg(test)]
    tests::PASSES.with(|n| n.set(n.get() + 1));
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type(path)).parse();
    if parsed.fatal_error {
        return Ok(None);
    }
    let mut bindings = Bindings::of(&parsed.program, reexported, instances);
    if bindings.is_empty() {
        return Ok(None);
    }
    bindings.find_aliases(&parsed.program);
    for held in [Held::Instance, Held::Middleware, Held::Isomorphic] {
        bindings.find_held(&parsed.program, held);
    }
    let mut parens = ParenPositions::default();
    parens.visit_program(&parsed.program);
    // Start's `isTopLevelDirectCallCandidate`: a call that initializes a
    // module variable, through parentheses and TypeScript's wrappers.
    let top_level_calls = module_declarators(&parsed.program)
        .filter_map(|(_, init)| match init.get_inner_expression() {
            Expression::CallExpression(call) => Some((call.span.start, call.span.end)),
            _ => None,
        })
        .collect();
    let mut finder = Finder {
        bindings: &bindings,
        env,
        code,
        parens: &parens.0,
        top_level_calls,
        edits: Vec::new(),
        kept: Vec::new(),
        error: None,
        chain_inner: HashSet::new(),
        member_call_objects: HashSet::new(),
    };
    finder.visit_program(&parsed.program);
    if let Some(error) = finder.error {
        return Err(error);
    }
    // A call inside a kept implementation needs another pass.
    let nested = finder.edits.iter().any(|e| {
        finder
            .kept
            .iter()
            .any(|&(start, end)| start <= e.start && e.end <= end)
    });
    // Only the outermost: a chain's own prefix (`createIsomorphicFn().server(s)`
    // inside `.client(c)`) and calls inside its arguments are covered by it.
    let mut edits = finder.edits;
    edits.sort_by_key(|e| (e.start, std::cmp::Reverse(e.end)));
    let mut outermost: Vec<Edit> = Vec::new();
    for edit in edits {
        if outermost.last().is_some_and(|o| edit.start < o.end) {
            continue;
        }
        outermost.push(edit);
    }
    if outermost.is_empty() {
        return Ok(None);
    }
    let (out, step) = apply(code, outermost);
    Ok(Some((out, nested, step)))
}

/// `code` with `edits` (sorted, disjoint) applied, each padded with the
/// newlines it removed, and what each replacement did.
fn apply(code: &str, edits: Vec<Edit>) -> (String, Vec<crate::dce::Replaced>) {
    let mut out = String::with_capacity(code.len());
    let mut step = Vec::with_capacity(edits.len());
    let mut last = 0;
    for Edit {
        start,
        end,
        text,
        moved,
    } in edits
    {
        out.push_str(&code[last..start]);
        let lost = code[start..end].matches('\n').count();
        let kept = text.matches('\n').count();
        let padding = lost.saturating_sub(kept);
        step.push(crate::dce::Replaced {
            start,
            end,
            len: text.len() + padding,
            moved,
        });
        out.push_str(&text);
        out.push_str(&"\n".repeat(padding));
        last = end;
    }
    out.push_str(&code[last..]);
    (out, step)
}

/// TanStack's dead-code pass, run after the edits (see [`crate::dce`]).
pub(crate) fn drop_dead_bindings(
    before: &str,
    after: String,
    path: &str,
    map: &crate::dce::EditMap,
) -> String {
    crate::dce::drop_dead_bindings(before, after, path, map)
}

fn source_type(path: &str) -> SourceType {
    SourceType::from_path(path).unwrap_or_else(|_| SourceType::tsx())
}

/// The module's local names for the factories: imported names and namespace
/// imports of `@tanstack/*` modules.
#[derive(Default)]
struct Bindings {
    names: Vec<(String, Factory)>,
    namespaces: Vec<String>,
    /// Module variables holding a middleware (`const base = createMiddleware()`),
    /// whose chains the compiler resolves through the binding.
    middlewares: Vec<String>,
    /// Module variables holding an isomorphic function (`const iso =
    /// createIsomorphicFn()`, or a chain on one), whose `.server(..)` /
    /// `.client(..)` chains the compiler resolves through the binding too.
    isomorphics: Vec<String>,
    /// The app's Start instance: module variables holding `createStart(..)`,
    /// and the imports the caller found declare one.
    instances: Vec<String>,
}

impl Bindings {
    fn of(
        program: &Program,
        reexported: &[(String, String)],
        instances: &[(String, String)],
    ) -> Bindings {
        let mut out = Bindings::default();
        for statement in &program.body {
            let Statement::ImportDeclaration(import) = statement else {
                continue;
            };
            let source = crate::lit_str(import.source.value);
            let tanstack = source.starts_with("@tanstack/");
            let instance = |imported: &str| {
                instances
                    .iter()
                    .any(|(src, n)| src == source && n == imported)
            };
            for specifier in import.specifiers.iter().flatten() {
                match specifier {
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        let imported = export_name(&s.imported);
                        let counts = tanstack
                            || reexported
                                .iter()
                                .any(|(src, n)| src == source && n == imported);
                        if let Some(factory) = factory_named(imported).filter(|_| counts) {
                            out.names.push((s.local.name.to_string(), factory));
                        } else if instance(imported) {
                            out.instances.push(s.local.name.to_string());
                        }
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) if tanstack => {
                        out.namespaces.push(s.local.name.to_string());
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {}
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                        if instance("default") {
                            out.instances.push(s.local.name.to_string());
                        }
                    }
                }
            }
        }
        out
    }

    fn is_empty(&self) -> bool {
        self.names.is_empty() && self.namespaces.is_empty() && self.instances.is_empty()
    }

    /// The module variables bound to a factory's local name (`const so =
    /// createServerOnlyFn`), or to another such variable, to a fixed point:
    /// the compiler's `resolveBindingKind` carries a kind through an alias
    /// (an initializer that is an identifier, type wrappers aside) and
    /// clears it for a call (`const fn = createServerOnlyFn(f)` holds the
    /// result, not the factory). So `so(f)` compiles where the factory's
    /// own call would, and `so` goes with the import once nothing else reads
    /// it.
    fn find_aliases(&mut self, program: &Program) {
        let declarators: Vec<_> = module_declarators(program).collect();
        loop {
            let found: Vec<(String, Factory)> = declarators
                .iter()
                .filter(|(name, _)| !self.names.iter().any(|(n, _)| n == name))
                .filter_map(|(name, init)| match init.get_inner_expression() {
                    Expression::Identifier(id) => self
                        .names
                        .iter()
                        .find(|(n, _)| *n == id.name.as_str())
                        .map(|(_, factory)| (name.to_string(), *factory)),
                    _ => None,
                })
                .collect();
            if found.is_empty() {
                return;
            }
            self.names.extend(found);
        }
    }

    /// The module variables holding `held` (`createStart(..)`, a middleware,
    /// an isomorphic function), or another such variable, to a fixed point.
    /// TanStack's compiler resolves a binding through its initializer, type
    /// wrappers aside (`resolveIdentifierKind`), by name over the module's
    /// top-level declarations.
    fn find_held(&mut self, program: &Program, held: Held) {
        let declarators: Vec<_> = module_declarators(program).collect();
        loop {
            let found: Vec<String> = declarators
                .iter()
                .filter(|(name, init)| {
                    !self.held(held).iter().any(|h| h == name) && self.is_held(held, init)
                })
                .map(|(name, _)| name.to_string())
                .collect();
            if found.is_empty() {
                return;
            }
            self.held_mut(held).extend(found);
        }
    }

    fn held(&self, held: Held) -> &Vec<String> {
        match held {
            Held::Instance => &self.instances,
            Held::Middleware => &self.middlewares,
            Held::Isomorphic => &self.isomorphics,
        }
    }

    fn held_mut(&mut self, held: Held) -> &mut Vec<String> {
        match held {
            Held::Instance => &mut self.instances,
            Held::Middleware => &mut self.middlewares,
            Held::Isomorphic => &mut self.isomorphics,
        }
    }

    fn is_held(&self, held: Held, expr: &Expression) -> bool {
        match held {
            Held::Instance => self.is_instance(expr),
            Held::Middleware => self.is_middleware(expr),
            Held::Isomorphic => self.is_isomorphic(expr),
        }
    }

    /// Whether `expr` is the Start instance: `createStart(..)` or a binding
    /// holding one, through parentheses and TypeScript's wrappers (`as`,
    /// `satisfies`, `!`), which TanStack's `unwrapExpression` sees through.
    fn is_instance(&self, expr: &Expression) -> bool {
        match expr.get_inner_expression() {
            Expression::Identifier(id) => self.instances.iter().any(|i| *i == id.name.as_str()),
            Expression::CallExpression(call) => self.factory(&call.callee) == Some(Factory::Start),
            _ => false,
        }
    }

    /// Whether `expr` is a middleware: the factory's call, a chain on one, or
    /// a variable holding one.
    fn is_middleware(&self, expr: &Expression) -> bool {
        match expr.get_inner_expression() {
            Expression::Identifier(id) => self.middlewares.iter().any(|m| *m == id.name.as_str()),
            Expression::CallExpression(call) => {
                self.factory(&call.callee) == Some(Factory::Middleware)
                    || matches!(
                        call.callee.without_parentheses(),
                        Expression::StaticMemberExpression(m)
                            if !m.optional && self.is_middleware(&m.object)
                    )
            }
            _ => false,
        }
    }

    /// Whether `expr` is an isomorphic function, as the compiler resolves a
    /// kind (`resolveExprKind`): the factory's call, a `.server(..)` /
    /// `.client(..)` link on one, or a variable holding one, through
    /// parentheses and TypeScript's wrappers.
    fn is_isomorphic(&self, expr: &Expression) -> bool {
        match expr.get_inner_expression() {
            Expression::Identifier(id) => self.isomorphics.iter().any(|i| *i == id.name.as_str()),
            Expression::CallExpression(call) => {
                self.factory(&call.callee) == Some(Factory::Isomorphic)
                    || matches!(
                        call.callee.without_parentheses(),
                        Expression::StaticMemberExpression(m)
                            if ISOMORPHIC_LINKS.contains(&m.property.name.as_str())
                                && self.is_isomorphic(&m.object)
                    )
            }
            _ => false,
        }
    }

    /// The factory `callee` names, when it is one: an imported name, a
    /// namespace import's member, or the Start instance's `createMiddleware`.
    fn factory(&self, callee: &Expression) -> Option<Factory> {
        match callee.without_parentheses() {
            Expression::Identifier(id) => self
                .names
                .iter()
                .find(|(local, _)| *local == id.name.as_str())
                .map(|(_, f)| *f),
            // `a?.createMiddleware()` is no candidate of TanStack's compiler
            // (an OptionalCallExpression), nor is a chain on one.
            Expression::StaticMemberExpression(m) if !m.optional => {
                let property = m.property.name.as_str();
                if let Expression::Identifier(object) = m.object.without_parentheses() {
                    if self.namespaces.iter().any(|n| *n == object.name.as_str()) {
                        return factory_named(property);
                    }
                }
                (property == "createMiddleware" && self.is_instance(&m.object))
                    .then_some(Factory::Middleware)
            }
            _ => None,
        }
    }
}

/// What a module variable may hold that the compiler resolves through the
/// binding (see [`Bindings::find_held`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    Instance,
    Middleware,
    Isomorphic,
}

/// The module's variable declarators with an identifier and an initializer,
/// exported or not: `(name, init)`.
fn module_declarators<'a>(
    program: &'a Program<'a>,
) -> impl Iterator<Item = (&'a str, &'a Expression<'a>)> {
    program
        .body
        .iter()
        .filter_map(|statement| match statement {
            Statement::VariableDeclaration(var) => Some(var),
            Statement::ExportDeclaration(export) => match &export.declaration {
                oxc_ast::ast::Declaration::VariableDeclaration(var) => Some(var),
                _ => None,
            },
            _ => None,
        })
        .flat_map(|var| var.declarations.iter())
        .filter_map(|d| match (&d.id, &d.init) {
            (BindingPattern::BindingIdentifier(id), Some(init)) => Some((id.name.as_str(), init)),
            _ => None,
        })
}

struct Edit {
    start: usize,
    end: usize,
    text: String,
    /// The stretches of the code `text` carries over: `(start, end, offset
    /// in text)`.
    moved: Vec<crate::dce::Moved>,
}

struct Finder<'b> {
    bindings: &'b Bindings,
    env: Env,
    code: &'b str,
    /// The calls whose place needs parentheses around a function (see
    /// [`ParenPositions`]).
    parens: &'b HashSet<(u32, u32)>,
    /// The calls that initialize a module variable, as spans: where Start
    /// takes any simple call as a direct-call candidate (a renamed import's
    /// among them) and lets its binding resolution decide.
    top_level_calls: HashSet<(u32, u32)>,
    edits: Vec<Edit>,
    /// The implementations kept as replacement text, as source spans.
    kept: Vec<(usize, usize)>,
    /// The first call TanStack's compiler rejects.
    error: Option<String>,
    /// The calls inside a middleware chain already seen, as spans.
    chain_inner: HashSet<(u32, u32)>,
    /// The calls that are the object of a member expression a call is made
    /// on (`createIsomorphicFn().server(s).client(c).bind(null)`'s
    /// `.client(c)`), as spans: the compiler's `chainCallPaths`, a chain's
    /// own inner calls, never candidates. The outer call is one when its
    /// link is one of the chain's; `.bind(null)` is not, and the whole
    /// chain stays as written.
    member_call_objects: HashSet<(u32, u32)>,
}

/// The calls whose place needs parentheses around the function that takes
/// it. TanStack's compiler puts the implementation node in the call's place
/// and babel's generator prints the parentheses the position asks for: a
/// callee, a member expression's object, a template's tag, a conditional's
/// test, a unary, binary, logical or await operand, an expression
/// statement's own expression, the expression under a TypeScript wrapper
/// (`(<fn>)!`, `(<fn>) as T`, `(<fn>) satisfies T`, `<T> (<fn>)`: without
/// them `() => { .. }!` does not parse and `() => 1 as T` types the body),
/// a class's `extends` expression. Anywhere else (`const f = <fn>`, an
/// argument, a return) the function stands bare, and the chunk's minifier
/// keeps the parentheses it is given, so a wrapped function differed from
/// Vite's output by two bytes per call.
#[derive(Default)]
struct ParenPositions(HashSet<(u32, u32)>);

impl ParenPositions {
    fn note(&mut self, expr: &oxc_ast::ast::Expression<'_>) {
        if let oxc_ast::ast::Expression::CallExpression(call) = expr.without_parentheses() {
            self.0.insert((call.span.start, call.span.end));
        }
    }
}

impl<'a> Visit<'a> for ParenPositions {
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        self.note(&it.callee);
        walk::walk_call_expression(self, it);
    }
    fn visit_new_expression(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
        self.note(&it.callee);
        walk::walk_new_expression(self, it);
    }
    fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'a>) {
        self.note(&it.object);
        walk::walk_static_member_expression(self, it);
    }
    fn visit_computed_member_expression(
        &mut self,
        it: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        self.note(&it.object);
        walk::walk_computed_member_expression(self, it);
    }
    fn visit_private_field_expression(&mut self, it: &oxc_ast::ast::PrivateFieldExpression<'a>) {
        self.note(&it.object);
        walk::walk_private_field_expression(self, it);
    }
    fn visit_tagged_template_expression(
        &mut self,
        it: &oxc_ast::ast::TaggedTemplateExpression<'a>,
    ) {
        self.note(&it.tag);
        walk::walk_tagged_template_expression(self, it);
    }
    fn visit_conditional_expression(&mut self, it: &oxc_ast::ast::ConditionalExpression<'a>) {
        self.note(&it.test);
        walk::walk_conditional_expression(self, it);
    }
    fn visit_binary_expression(&mut self, it: &oxc_ast::ast::BinaryExpression<'a>) {
        self.note(&it.left);
        self.note(&it.right);
        walk::walk_binary_expression(self, it);
    }
    fn visit_logical_expression(&mut self, it: &oxc_ast::ast::LogicalExpression<'a>) {
        self.note(&it.left);
        self.note(&it.right);
        walk::walk_logical_expression(self, it);
    }
    fn visit_unary_expression(&mut self, it: &oxc_ast::ast::UnaryExpression<'a>) {
        self.note(&it.argument);
        walk::walk_unary_expression(self, it);
    }
    fn visit_await_expression(&mut self, it: &oxc_ast::ast::AwaitExpression<'a>) {
        self.note(&it.argument);
        walk::walk_await_expression(self, it);
    }
    fn visit_expression_statement(&mut self, it: &oxc_ast::ast::ExpressionStatement<'a>) {
        self.note(&it.expression);
        walk::walk_expression_statement(self, it);
    }
    fn visit_ts_non_null_expression(&mut self, it: &oxc_ast::ast::TSNonNullExpression<'a>) {
        self.note(&it.expression);
        walk::walk_ts_non_null_expression(self, it);
    }
    fn visit_ts_as_expression(&mut self, it: &oxc_ast::ast::TSAsExpression<'a>) {
        self.note(&it.expression);
        walk::walk_ts_as_expression(self, it);
    }
    fn visit_ts_satisfies_expression(&mut self, it: &oxc_ast::ast::TSSatisfiesExpression<'a>) {
        self.note(&it.expression);
        walk::walk_ts_satisfies_expression(self, it);
    }
    fn visit_ts_type_assertion(&mut self, it: &oxc_ast::ast::TSTypeAssertion<'a>) {
        self.note(&it.expression);
        walk::walk_ts_type_assertion(self, it);
    }
    fn visit_class(&mut self, it: &oxc_ast::ast::Class<'a>) {
        if let Some(heritage) = &it.heritage {
            self.note(&heritage.expression);
        }
        walk::walk_class(self, it);
    }
}

/// An isomorphic chain's implementations.
#[derive(Default)]
struct Chain {
    server: Option<Arg>,
    client: Option<Arg>,
}

/// A middleware chain: where its root ends, its links innermost first, and
/// the spans of the calls inside it.
type MiddlewareChain<'s> = (usize, Vec<Link<'s>>, Vec<(u32, u32)>);

/// One `.name(..)` link of a middleware chain: from the end of what it is
/// called on, parentheses included (where `.name` starts), to its own end.
struct Link<'s> {
    name: &'s str,
    from: usize,
    end: usize,
    no_args: bool,
}

/// A factory call's implementation argument.
#[derive(Clone, Copy)]
enum Arg {
    /// A plain expression, as a source span.
    Expr(usize, usize),
    /// Missing or spread: TanStack's "must be called with a function!".
    NotAFunction,
}

impl Finder<'_> {
    /// `call` as an isomorphic chain: `.server(..)` / `.client(..)` links on
    /// `createIsomorphicFn()`, or on a module variable holding an isomorphic
    /// function, whose kind the compiler resolves through the binding
    /// (`resolveCalleeKind`), TypeScript's wrappers aside. None when it is
    /// not one: a bare `createIsomorphicFn()` is no candidate (Start's are
    /// the `.server(` / `.client(` calls), so it and its import stay. The
    /// compiler's methodChain walk follows the chain's own calls only, so the
    /// links of a variable's initializer, or under a wrapper
    /// (`(iso.server(s) as any).client(c)`), are not this chain's.
    fn chain(&self, call: &CallExpression) -> Option<Chain> {
        let Expression::StaticMemberExpression(m) = call.callee.without_parentheses() else {
            return None;
        };
        let side = m.property.name.as_str();
        if !ISOMORPHIC_LINKS.contains(&side) {
            return None;
        }
        let mut chain = match m.object.without_parentheses() {
            Expression::CallExpression(inner) => match self.chain(inner) {
                Some(chain) => chain,
                None if self.bindings.is_isomorphic(&m.object) => Chain::default(),
                None => return None,
            },
            _ if self.bindings.is_isomorphic(&m.object) => Chain::default(),
            _ => return None,
        };
        // The innermost link of each side is the one, as the compiler's
        // methodChain keeps it: `createIsomorphicFn().server(a).server(b)`
        // is `a` on the server.
        let arg = first_arg(call);
        let slot = if side == "server" {
            &mut chain.server
        } else {
            &mut chain.client
        };
        slot.get_or_insert(arg);
        Some(chain)
    }

    /// Whether `call`, the `factory`'s, is one of Start's direct-call
    /// candidates: found anywhere by its callee's name alone
    /// (`isNestedDirectCallCandidate`: the factory's own name, as an
    /// identifier or a member's property), or any simple call initializing a
    /// module variable (`isTopLevelDirectCallCandidate`), which the binding
    /// resolution then verifies. So a renamed import (`createServerOnlyFn as
    /// so`) compiles at module level only, and `so(f)()` inside a function
    /// stays as written.
    fn direct_candidate(&self, call: &CallExpression, factory: Factory) -> bool {
        let name = match call.callee.without_parentheses() {
            Expression::Identifier(id) => id.name.as_str(),
            Expression::StaticMemberExpression(m) => m.property.name.as_str(),
            _ => return false,
        };
        factory_named(name) == Some(factory)
            || self
                .top_level_calls
                .contains(&(call.span.start, call.span.end))
    }

    /// `call` as a middleware chain: `createMiddleware(..)`, or a module
    /// variable holding a middleware, followed by method links. Where its
    /// root ends, the links innermost first, and the spans of the calls
    /// inside it (the chain's own, never candidates). None when it is not one.
    fn middleware_links<'s>(&self, call: &'s CallExpression) -> Option<MiddlewareChain<'s>> {
        if self.bindings.factory(&call.callee) == Some(Factory::Middleware) {
            return Some((call.span.end as usize, Vec::new(), Vec::new()));
        }
        let Expression::StaticMemberExpression(m) = call.callee.without_parentheses() else {
            return None;
        };
        if m.optional {
            return None;
        }
        // Through parentheses and TypeScript's wrappers, as the instance is
        // (`base!.server(..)`, `(createMiddleware() as any).server(..)`).
        let (root_end, mut links, inner) = match m.object.get_inner_expression() {
            Expression::CallExpression(c) => {
                let (root_end, links, mut inner) = self.middleware_links(c)?;
                inner.push((c.span.start, c.span.end));
                (root_end, links, inner)
            }
            Expression::Identifier(id)
                if self
                    .bindings
                    .middlewares
                    .iter()
                    .any(|n| n == id.name.as_str()) =>
            {
                (id.span.end as usize, Vec::new(), Vec::new())
            }
            _ => return None,
        };
        links.push(Link {
            name: m.property.name.as_str(),
            from: m.object.span().end as usize,
            end: call.span.end as usize,
            no_args: call.arguments.is_empty(),
        });
        Some((root_end, links, inner))
    }

    /// The client's middleware chain `start..end` with the links Start's
    /// compiler drops cut out, or None when it drops none. None too (and the
    /// error recorded) for a dropped validator link without its validator.
    fn client_middleware(
        &mut self,
        start: usize,
        end: usize,
        links: &[Link],
    ) -> Option<(String, Vec<crate::dce::Moved>)> {
        if !links
            .last()
            .is_some_and(|l| MIDDLEWARE_CANDIDATES.contains(&l.name))
        {
            return None;
        }
        // The innermost of each name, as the compiler's methodChain keeps it.
        let mut dropped: Vec<&Link> = SERVER_MIDDLEWARE_LINKS
            .iter()
            .filter_map(|name| links.iter().find(|l| l.name == *name))
            .collect();
        if dropped.is_empty() {
            return None;
        }
        if let Some(link) = dropped.iter().find(|l| l.no_args && l.name != "server") {
            self.error.get_or_insert_with(|| {
                format!(
                    "createMiddleware().{}() must be called with a validator!",
                    link.name
                )
            });
            return None;
        }
        dropped.sort_by_key(|l| l.from);
        let mut text = String::new();
        let mut moved = Vec::new();
        let mut cursor = start;
        for link in dropped {
            moved.push((cursor, link.from, text.len()));
            text.push_str(&self.code[cursor..link.from]);
            self.kept.push((cursor, link.from));
            cursor = link.end;
        }
        moved.push((cursor, end, text.len()));
        text.push_str(&self.code[cursor..end]);
        self.kept.push((cursor, end));
        Some((text, moved))
    }

    /// Whether the call at `start..end` sits where its replacement needs
    /// parentheses (see [`ParenPositions`]).
    fn needs_parens(&self, start: usize, end: usize) -> bool {
        self.parens.contains(&(start as u32, end as u32))
    }

    /// `text`, a function, in the call at `start..end`'s place.
    fn function_text(&self, start: usize, end: usize, text: &str) -> String {
        if self.needs_parens(start, end) {
            format!("({text})")
        } else {
            text.to_string()
        }
    }

    /// `arg` as the replacement of the call at `start..end`, or `error`
    /// recorded when it is not one.
    fn arg_text(
        &mut self,
        arg: Arg,
        call: (usize, usize),
        error: impl FnOnce() -> String,
    ) -> Option<(String, Vec<crate::dce::Moved>)> {
        match arg {
            Arg::Expr(start, end) => {
                self.kept.push((start, end));
                let wrapped = self.needs_parens(call.0, call.1);
                Some((
                    self.function_text(call.0, call.1, &self.code[start..end]),
                    vec![(start, end, usize::from(wrapped))],
                ))
            }
            Arg::NotAFunction => {
                self.error.get_or_insert_with(error);
                None
            }
        }
    }
}

fn first_arg(call: &CallExpression) -> Arg {
    match call.arguments.first() {
        None | Some(Argument::SpreadElement(_)) => Arg::NotAFunction,
        Some(arg) => {
            let span = arg.span();
            Arg::Expr(span.start as usize, span.end as usize)
        }
    }
}

impl<'a> Visit<'a> for Finder<'_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let span = call.span;
        let (start, end) = (span.start as usize, span.end as usize);
        if let Expression::StaticMemberExpression(m) = call.callee.without_parentheses() {
            if let Expression::CallExpression(object) = m.object.without_parentheses() {
                self.member_call_objects
                    .insert((object.span.start, object.span.end));
            }
        }
        // The compiler's traversal marks a call whose parent is a member
        // expression a call is made on as a chain's inner call and goes
        // on: the isomorphic chain is a candidate only as the outermost
        // `.server(..)` / `.client(..)` call.
        let chain = if self.member_call_objects.contains(&(span.start, span.end)) {
            None
        } else {
            self.chain(call)
        };
        if let Some(chain) = chain {
            let (side, name) = match self.env {
                Env::Server => (chain.server, "server"),
                Env::Client => (chain.client, "client"),
            };
            let text = match side {
                None => Some((self.function_text(start, end, "() => {}"), Vec::new())),
                Some(arg) => self.arg_text(arg, (start, end), || {
                    format!("createIsomorphicFn().{name}(func) must be called with a function!")
                }),
            };
            if let Some((text, moved)) = text {
                self.edits.push(Edit {
                    start,
                    end,
                    text,
                    moved,
                });
            }
        } else if let Some((_, links, inner)) = self.middleware_links(call) {
            // A call inside a chain is one of its links, never a candidate.
            let outermost = !self.chain_inner.contains(&(span.start, span.end));
            self.chain_inner.extend(inner);
            if outermost && self.env == Env::Client {
                if let Some((text, moved)) = self.client_middleware(start, end, &links) {
                    self.edits.push(Edit {
                        start,
                        end,
                        text,
                        moved,
                    });
                }
            }
        } else if let Some(factory @ (Factory::ServerOnly | Factory::ClientOnly)) = self
            .bindings
            .factory(&call.callee)
            .filter(|&factory| self.direct_candidate(call, factory))
        {
            let (target, name) = match factory {
                Factory::ServerOnly => (Env::Server, "Server"),
                _ => (Env::Client, "Client"),
            };
            let text = if self.env == target {
                self.arg_text(first_arg(call), (start, end), || {
                    format!("create{name}OnlyFn() must be called with a function!")
                })
            } else {
                let side = name.to_lowercase();
                let stub = format!(
                    "() => {{ throw new Error({:?}); }}",
                    format!("create{name}OnlyFn() functions can only be called on the {side}!")
                );
                Some((self.function_text(start, end, &stub), Vec::new()))
            };
            if let Some((text, moved)) = text {
                self.edits.push(Edit {
                    start,
                    end,
                    text,
                    moved,
                });
            }
        }
        walk::walk_call_expression(self, call);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn passes(f: impl FnOnce()) -> usize {
        PASSES.with(|n| n.set(0));
        f();
        PASSES.with(|n| n.get())
    }

    const IMPORT: &str = "import { createIsomorphicFn, createServerOnlyFn, createClientOnlyFn } from \"@tanstack/react-start\";\n";

    fn rewrite(body: &str, env: Env) -> String {
        rewrite_env_fns(&format!("{IMPORT}{body}"), "a.ts", env)
            .unwrap()
            .unwrap_or_else(|| panic!("rewritten: {body}"))
    }

    const MIDDLEWARE: &str = "import { createMiddleware } from \"@tanstack/react-start\";\n\
        import { getRequest } from \"@tanstack/react-start/server\";\n\
        import { z } from \"zod\";\n\
        import { base } from \"./base\";\n\
        export const authed = createMiddleware({ type: \"function\" })\n\
        \x20 .middleware([base])\n\
        \x20 .validator(z.string())\n\
        \x20 .client(({ next }) => next())\n\
        \x20 .server(({ next }) => next({ context: { method: getRequest().method } }));\n";

    #[test]
    fn client_middleware_drops_its_server_links_and_what_only_they_used() {
        let client = rewrite_env_fns(MIDDLEWARE, "a.ts", Env::Client)
            .unwrap()
            .unwrap();
        assert!(
            client.contains("export const authed = createMiddleware({ type: \"function\" })\n  .middleware([base])"),
            "{client}"
        );
        assert!(client.contains(".client(({ next }) => next())"), "{client}");
        for gone in [".server(", ".validator(", "getRequest", "zod"] {
            assert!(!client.contains(gone), "{gone} stayed:\n{client}");
        }
        assert!(
            client.contains("import { base } from \"./base\";"),
            "{client}"
        );
        assert_eq!(
            client.lines().count(),
            MIDDLEWARE.lines().count(),
            "{client}"
        );
        // The server keeps the whole chain.
        assert_eq!(
            rewrite_env_fns(MIDDLEWARE, "a.ts", Env::Server).unwrap(),
            None
        );
    }

    #[test]
    fn client_middleware_without_server_links_is_left_alone() {
        let code = "import { createMiddleware } from \"@tanstack/react-start\";\n\
            export const m = createMiddleware().client(({ next }) => next());\n";
        assert_eq!(rewrite_env_fns(code, "a.ts", Env::Client).unwrap(), None);
    }

    // The compiler's traversal marks a call whose parent is a member
    // expression a call is made on as a chain's inner call (compiler.ts
    // `chainCallPaths`), so `.client(c)` under `.bind(null)` is no
    // candidate and the whole chain stays as written; `.client(c)` called
    // directly (`...client(c)()`) is the candidate.
    #[test]
    fn an_isomorphic_chain_under_another_member_call_is_left_alone() {
        let bound = "export const v = createIsomorphicFn().server(() => 's').client(() => 'c').bind(null);\n";
        for env in [Env::Client, Env::Server] {
            assert_eq!(
                rewrite_env_fns(&format!("{IMPORT}{bound}"), "a.ts", env).unwrap(),
                None
            );
        }
        let called =
            "export const v = createIsomorphicFn().server(() => 's').client(() => 'c')();\n";
        let client = rewrite(called, Env::Client);
        assert!(
            client.contains("export const v = (() => 'c')();"),
            "{client}"
        );
        let server = rewrite(called, Env::Server);
        assert!(
            server.contains("export const v = (() => 's')();"),
            "{server}"
        );
    }

    #[test]
    fn client_middleware_through_a_namespace_import_drops_its_server_link() {
        let code = "import * as start from \"@tanstack/react-start\";\n\
            import { secret } from \"./secret\";\n\
            export const m = start.createMiddleware().server(({ next }) => next({ context: secret() }));\n";
        let client = rewrite_env_fns(code, "a.ts", Env::Client).unwrap().unwrap();
        assert!(
            client.contains("export const m = start.createMiddleware();"),
            "{client}"
        );
        assert!(!client.contains("secret"), "{client}");
    }

    #[test]
    fn only_a_chain_ending_in_a_candidate_drops_links_like_tanstack() {
        let import = "import { createMiddleware } from \"@tanstack/react-start\";\n";
        let client =
            |body: &str| rewrite_env_fns(&format!("{import}{body}"), "a.ts", Env::Client).unwrap();
        // The outermost call is not `.server`/`.client`/`.createMiddlewares`:
        // no candidate, nothing dropped, as Start's compiler.
        for body in [
            "export const m = createMiddleware().validator(check);\n",
            "export const m = createMiddleware().server(s).validator(check);\n",
            "export const m = createMiddleware().validator(v).server(s).middleware([a]);\n",
        ] {
            assert_eq!(client(body), None, "{body}");
        }
        // Only the innermost link of each name goes.
        let out = client("export const m = createMiddleware().server(a).server(b);\n").unwrap();
        assert!(
            out.contains("export const m = createMiddleware().server(b);"),
            "{out}"
        );
    }

    #[test]
    fn a_parenthesized_middleware_chain_stays_valid() {
        let code = "import { createMiddleware } from \"@tanstack/react-start\";\n\
            import { getRequest } from \"@tanstack/react-start/server\";\n\
            export const m = (createMiddleware().middleware([a])).server(() => getRequest());\n";
        let out = rewrite_env_fns(code, "a.ts", Env::Client).unwrap().unwrap();
        assert!(
            out.contains("export const m = (createMiddleware().middleware([a]));"),
            "{out}"
        );
        assert!(!out.contains("getRequest"), "{out}");
    }

    #[test]
    fn a_middleware_held_in_a_variable_drops_its_server_link() {
        let code = "import { createMiddleware } from \"@tanstack/react-start\";\n\
            import { getRequest } from \"@tanstack/react-start/server\";\n\
            const base = createMiddleware({ type: \"function\" });\n\
            const logged = base.middleware([log]);\n\
            export const m = logged.server(() => getRequest());\n";
        let out = rewrite_env_fns(code, "a.ts", Env::Client).unwrap().unwrap();
        assert!(out.contains("export const m = logged;"), "{out}");
        assert!(!out.contains("getRequest"), "{out}");
        assert!(
            out.contains("const logged = base.middleware([log]);"),
            "{out}"
        );
    }

    #[test]
    fn a_middleware_validator_without_one_fails_like_tanstack() {
        for link in ["validator", "inputValidator"] {
            let code = format!(
                "import {{ createMiddleware }} from \"@tanstack/react-start\";\n\
                 export const m = createMiddleware().{link}().server(() => 1);\n"
            );
            assert_eq!(
                rewrite_env_fns(&code, "a.ts", Env::Client),
                Err(format!(
                    "createMiddleware().{link}() must be called with a validator!"
                ))
            );
        }
    }

    #[test]
    fn isomorphic_chains_keep_only_this_sides_function() {
        let body = "export const f = createIsomorphicFn()\n  .server(() => secretOnServer())\n  .client(() => window.__X__);\n";
        let client = rewrite(body, Env::Client);
        assert!(
            client.contains("export const f = () => window.__X__"),
            "{client}"
        );
        assert!(!client.contains("secretOnServer"), "{client}");
        let server = rewrite(body, Env::Server);
        assert!(
            server.contains("export const f = () => secretOnServer()"),
            "{server}"
        );
        assert!(!server.contains("window.__X__"), "{server}");
        for out in [&client, &server] {
            assert_eq!(
                out.lines().count(),
                format!("{IMPORT}{body}").lines().count(),
                "{out}"
            );
        }
    }

    #[test]
    fn a_missing_side_becomes_a_no_op() {
        let out = rewrite(
            "const f = createIsomorphicFn().server(() => db());\n",
            Env::Client,
        );
        assert!(out.contains("const f = () => {};"), "{out}");
        assert!(!out.contains("db()"), "{out}");
    }

    #[test]
    fn env_only_functions_throw_on_the_other_side() {
        let body = "const s = createServerOnlyFn(() => readSecrets());\nconst c = createClientOnlyFn(() => localStorage.x);\n";
        let client = rewrite(body, Env::Client);
        assert!(!client.contains("readSecrets"), "{client}");
        assert!(
            client.contains("throw new Error(\"createServerOnlyFn() functions can only be called on the server!\")"),
            "{client}"
        );
        assert!(
            client.contains("const c = () => localStorage.x;"),
            "{client}"
        );
        let server = rewrite(body, Env::Server);
        assert!(
            server.contains("const s = () => readSecrets();"),
            "{server}"
        );
        assert!(
            server.contains("createClientOnlyFn() functions can only be called on the client!"),
            "{server}"
        );
    }

    #[test]
    fn aliases_namespaces_and_nested_calls_compile() {
        let code = "import { createIsomorphicFn as iso } from \"@tanstack/start-fn-stubs\";\nimport * as S from \"@tanstack/react-start\";\nexport const a = iso().client(() => S.createServerOnlyFn(() => inner())).server(() => 1);\nexport const b = S.createClientOnlyFn(() => 2);\n";
        let client = rewrite_env_fns(code, "a.js", Env::Client).unwrap().unwrap();
        assert!(
            client.contains("export const a = () => () => { throw new Error("),
            "{client}"
        );
        assert!(!client.contains("inner()"), "{client}");
        assert!(client.contains("export const b = () => 2;"), "{client}");
    }

    #[test]
    fn calls_off_other_modules_and_shadow_free_code_stay() {
        let code = "import { createIsomorphicFn } from \"./mine\";\nconst f = createIsomorphicFn().server(() => 1);\n";
        assert_eq!(rewrite_env_fns(code, "a.ts", Env::Client), Ok(None));
        assert_eq!(
            rewrite_env_fns("const x = 1;\n", "a.ts", Env::Client),
            Ok(None)
        );
    }

    #[test]
    fn a_replacement_keeps_precedence() {
        let out = rewrite("createServerOnlyFn(() => 1).call(null);\n", Env::Server);
        assert!(out.contains("(() => 1).call(null);"), "{out}");
    }

    #[test]
    fn imports_only_the_dropped_side_used_go() {
        let code = "import { createIsomorphicFn } from \"@tanstack/react-start\";\nimport { db, other } from \"./db\";\nimport { unused } from \"./kept-as-it-was\";\nimport \"./side-effect\";\nconst query = () => db.q();\nfunction load() { return query(); }\nexport const who = createIsomorphicFn().server(() => load()).client(() => other);\n";
        let client = rewrite_env_fns(code, "a.js", Env::Client).unwrap().unwrap();
        for gone in ["db,", "db.q", "createIsomorphicFn", "query", "load"] {
            assert!(!client.contains(gone), "{gone}:\n{client}");
        }
        for kept in [
            "import { other } from \"./db\";",
            "import { unused } from \"./kept-as-it-was\";",
            "import \"./side-effect\";",
            "export const who = () => other;",
        ] {
            assert!(client.contains(kept), "{kept}:\n{client}");
        }
        assert_eq!(client.lines().count(), code.lines().count(), "{client}");
        let server = rewrite_env_fns(code, "a.js", Env::Server).unwrap().unwrap();
        assert!(server.contains("import { db } from \"./db\";"), "{server}");
        assert!(server.contains("function load()"), "{server}");
    }

    // The client branch moves up several lines into the call's place; the
    // dead-code pass follows it there. A declaration in it that nothing read
    // before the edit is not a candidate (Babel's candidates are the nodes,
    // which the edit moves), so its side effect stays, while one only the
    // server branch held goes with that branch.
    #[test]
    fn a_moved_branch_keeps_what_it_declared() {
        let code = "import { createIsomorphicFn } from \"@tanstack/react-start\";\nexport const f = createIsomorphicFn()\n  .server(() => {\n    const a = 1;\n    return a;\n  })\n  .client(() => {\n    let z = 0;\n    const a = side();\n    return z;\n  });\n";
        let client = rewrite_env_fns(code, "a.ts", Env::Client).unwrap().unwrap();
        assert!(client.contains("const a = side();"), "{client}");
        assert!(client.contains("let z = 0;"), "{client}");
        assert!(!client.contains("const a = 1;"), "{client}");
    }

    #[test]
    fn exported_and_still_used_bindings_stay() {
        let code = "import { createServerOnlyFn } from \"@tanstack/react-start\";\nimport def, * as ns from \"./x\";\nconst a = () => ns.a, b = 1;\nconst c = () => def;\nexport { c };\nexport function helper() { return b; }\nexport const s = createServerOnlyFn(() => [a(), c(), helper()]);\n";
        let client = rewrite_env_fns(code, "a.ts", Env::Client).unwrap().unwrap();
        assert!(client.contains("const b = 1;"), "{client}");
        assert!(!client.contains("ns.a"), "{client}");
        assert!(client.contains("import def from \"./x\";"), "{client}");
        assert!(client.contains("const c = () => def;"), "{client}");
        assert!(client.contains("export function helper()"), "{client}");
    }

    #[test]
    fn a_factory_reexported_by_a_local_module_compiles() {
        let code = "import { createIsomorphicFn } from \"~/lib/start\";\nimport { createServerOnlyFn } from \"@tanstack/react-start\";\nexport const f = createIsomorphicFn().server(() => 1).client(() => 2);\n";
        assert_eq!(
            foreign_factory_imports(code, "a.ts"),
            vec![("~/lib/start".to_string(), "createIsomorphicFn".to_string())]
        );
        assert_eq!(rewrite_env_fns(code, "a.ts", Env::Client), Ok(None));
        let reexported = foreign_factory_imports(code, "a.ts");
        let out = rewrite_env_fns_with(code, "a.ts", Env::Client, &reexported, &[])
            .unwrap()
            .unwrap();
        assert!(out.contains("export const f = () => 2;"), "{out}");
    }

    #[test]
    fn reexports_are_traced_to_tanstack() {
        let name = "createIsomorphicFn";
        let of = |code: &str| reexport_of(code, "lib.ts", name);
        assert_eq!(
            of("export { createIsomorphicFn } from \"@tanstack/react-start\";"),
            Some(ReExport::TanStack)
        );
        assert_eq!(
            of("import { createIsomorphicFn as iso } from \"@tanstack/react-start\";\nexport { iso as createIsomorphicFn };"),
            Some(ReExport::TanStack)
        );
        assert_eq!(
            of("export * from \"@tanstack/react-start\";"),
            Some(ReExport::TanStack)
        );
        assert_eq!(
            of("export { iso as createIsomorphicFn } from \"./inner\";"),
            Some(ReExport::From {
                source: "./inner".to_string(),
                name: "iso".to_string()
            })
        );
        assert_eq!(
            of("export * from \"./a\";\nexport * from \"./b\";"),
            Some(ReExport::Stars(vec!["./a".to_string(), "./b".to_string()]))
        );
        assert_eq!(of("export const createIsomorphicFn = () => ({});"), None);
        assert_eq!(
            of("export { createIsomorphicFn as other } from \"@tanstack/react-start\";"),
            None
        );
    }

    #[test]
    fn this_sides_implementation_must_be_a_function_expression() {
        let err = |body: &str, env| rewrite_env_fns(&format!("{IMPORT}{body}"), "a.ts", env);
        let spread = "const f = createIsomorphicFn().server(() => 1).client(...impls);\n";
        assert_eq!(
            err(spread, Env::Client),
            Err("createIsomorphicFn().client(func) must be called with a function!".to_string())
        );
        // The other side's argument is never looked at.
        let server = err(spread, Env::Server).unwrap().unwrap();
        assert!(server.contains("const f = () => 1;"), "{server}");
        assert_eq!(
            err("const s = createServerOnlyFn();\n", Env::Server),
            Err("createServerOnlyFn() must be called with a function!".to_string())
        );
        let client = err("const s = createServerOnlyFn();\n", Env::Client)
            .unwrap()
            .unwrap();
        assert!(
            client.contains("can only be called on the server!"),
            "{client}"
        );
    }

    // Start's compiler resolves `startInstance.createMiddleware()` through
    // the binding to `createStart` (a Builder), so a middleware made from the
    // app's Start instance compiles like one from the factory: its
    // `.server(..)` leaves the client, and the dynamic import inside it goes
    // with it. The instance is a module variable, or an import the caller
    // found declares one.
    #[test]
    fn a_middleware_from_the_start_instance_compiles_like_the_factorys() {
        let local = [
            "import { createStart } from \"@tanstack/react-start\";",
            "export const startInstance = createStart(() => ({ requestMiddleware: [logged] }));",
            "const logged = startInstance.createMiddleware().server(async ({ next }) => {",
            "  const { record } = await import(\"./lib/monitor.server\");",
            "  record();",
            "  return next();",
            "});",
            "",
        ]
        .join("\n");
        let out = rewrite_env_fns(&local, "src/start.ts", Env::Client)
            .unwrap()
            .unwrap();
        assert!(
            out.contains("const logged = startInstance.createMiddleware()\n"),
            "{out}"
        );
        assert!(!out.contains("monitor.server"), "{out}");
        assert_eq!(out.split('\n').count(), local.split('\n').count());
        assert_eq!(
            rewrite_env_fns(&local, "src/start.ts", Env::Server).unwrap(),
            None
        );

        let imported = [
            "import { startInstance } from \"../start\";",
            "export const monitored = startInstance.createMiddleware({ type: \"function\" }).server(async ({ next }) => {",
            "  const { record } = await import(\"./monitor.server\");",
            "  record();",
            "  return next();",
            "});",
            "",
        ]
        .join("\n");
        let path = "src/lib/monitor.functions.ts";
        // Without the caller's word that `../start` declares an instance, the
        // member call is some other `createMiddleware`.
        assert_eq!(rewrite_env_fns(&imported, path, Env::Client).unwrap(), None);
        let instances = [("../start".to_string(), "startInstance".to_string())];
        let out = rewrite_env_fns_with(&imported, path, Env::Client, &[], &instances)
            .unwrap()
            .unwrap();
        assert!(
            out.contains(
                "export const monitored = startInstance.createMiddleware({ type: \"function\" })\n"
            ),
            "{out}"
        );
        assert!(!out.contains("monitor.server"), "{out}");
        // A default import of the instance, and a chain through a variable.
        let default = [
            "import start from \"../start\";",
            "const base = start.createMiddleware();",
            "export const monitored = base.server(() => 1).client(() => 2);",
            "",
        ]
        .join("\n");
        let instances = [("../start".to_string(), "default".to_string())];
        let out = rewrite_env_fns_with(&default, path, Env::Client, &[], &instances)
            .unwrap()
            .unwrap();
        assert!(
            out.contains("export const monitored = base.client(() => 2);"),
            "{out}"
        );
    }

    #[test]
    fn the_imports_called_as_an_instance_and_the_modules_declaring_one() {
        let code = [
            "import { startInstance } from \"../start\";",
            "import other from \"./other\";",
            "import { createMiddleware } from \"@tanstack/react-start\";",
            "import { unused } from \"../start\";",
            "export const a = startInstance.createMiddleware().server(() => {});",
            "export const b = other.createMiddleware().server(() => {});",
            "export const c = createMiddleware().server(() => {});",
        ]
        .join("\n");
        assert_eq!(
            instance_imports(&code, "a.ts"),
            [
                ("../start".to_string(), "startInstance".to_string()),
                ("./other".to_string(), "default".to_string())
            ]
        );
        assert!(instance_imports("export const x = createMiddleware();", "a.ts").is_empty());

        let declares =
            |code: &str, name: &str| declares_start_instance(code, "start.ts", name, &[]);
        let import = "import { createStart } from \"@tanstack/react-start\";\n";
        assert!(declares(
            &format!("{import}export const startInstance = createStart(() => ({{}}));"),
            "startInstance"
        ));
        assert!(declares(
            "import * as start from \"@tanstack/react-start\";\nconst inst = start.createStart(() => ({}));\nexport { inst as startInstance };",
            "startInstance"
        ));
        assert!(declares(
            &format!("{import}export default createStart(() => ({{}}));"),
            "default"
        ));
        assert!(declares(
            &format!("{import}const inst = createStart(() => ({{}}));\nexport default inst;"),
            "default"
        ));
        assert!(!declares(
            &format!("{import}export const startInstance = createStart(() => ({{}}));"),
            "other"
        ));
        assert!(!declares(
            "import { createStart } from \"./not-tanstack\";\nexport const startInstance = createStart(() => ({}));",
            "startInstance"
        ));
        assert!(!declares(
            "export const startInstance = { createMiddleware: () => ({}) };",
            "startInstance"
        ));
    }

    // TanStack's compiler resolves the instance by its binding, not by how
    // the source is laid out: `unwrapExpression` sees through parentheses and
    // TypeScript's wrappers, `resolveBindingKind` through an alias, and a call
    // on `createStart(..)` itself is a Builder.
    #[test]
    fn the_start_instance_is_found_however_the_chain_is_written() {
        let server =
            ".server(async ({ next }) => { await import(\"./x.server\"); return next(); })";
        let instances = [("../start".to_string(), "startInstance".to_string())];
        for (label, body) in [
            (
                "a line break before the call",
                format!("export const m = startInstance\n  .createMiddleware({{ type: \"function\" }})\n  .middleware([a])\n  {server};\n"),
            ),
            (
                "parentheses",
                format!("export const m = (startInstance).createMiddleware(){server};\n"),
            ),
            (
                "a non-null assertion",
                format!("export const m = startInstance!.createMiddleware(){server};\n"),
            ),
            (
                "a cast",
                format!("export const m = (startInstance as any).createMiddleware(){server};\n"),
            ),
            (
                "an alias",
                format!("const s = startInstance;\nexport const m = s.createMiddleware(){server};\n"),
            ),
        ] {
            let code = format!("import {{ startInstance }} from \"../start\";\n{body}");
            assert_eq!(instance_imports(&code, "a.ts"), instances, "{label}");
            let out = rewrite_env_fns_with(&code, "a.ts", Env::Client, &[], &instances)
                .unwrap()
                .unwrap_or_else(|| panic!("{label}: left as written"));
            assert!(!out.contains("x.server"), "{label}:\n{out}");
            assert!(out.contains(".createMiddleware("), "{label}:\n{out}");
            assert_eq!(out.lines().count(), code.lines().count(), "{label}");
        }
        // An import nothing calls `createMiddleware` on is not asked about.
        assert!(instance_imports(
            "import { startInstance } from \"../start\";\nimport { createMiddleware } from \"@tanstack/react-start\";\nexport const m = createMiddleware().server(() => startInstance);\n",
            "a.ts"
        )
        .is_empty());

        let import = "import { createStart } from \"@tanstack/react-start\";\n";
        for (label, body) in [
            (
                "a cast",
                "export const startInstance = createStart(() => ({})) as any;",
            ),
            (
                "satisfies",
                "export const startInstance = createStart(() => ({})) satisfies object;",
            ),
            (
                "a non-null assertion",
                "export const startInstance = createStart(() => ({}))!;",
            ),
            (
                "an alias",
                "const s = createStart(() => ({}));\nexport const startInstance = s;",
            ),
        ] {
            let module = format!("{import}{body}");
            assert!(
                declares_start_instance(&module, "start.ts", "startInstance", &[]),
                "{label}"
            );
            let code = format!("{module}\nconst m = startInstance.createMiddleware(){server};\n");
            let out = rewrite_env_fns(&code, "start.ts", Env::Client)
                .unwrap()
                .unwrap_or_else(|| panic!("{label}: left as written"));
            assert!(!out.contains("x.server"), "{label}:\n{out}");
        }
        let inline =
            format!("{import}const m = createStart(() => ({{}})).createMiddleware(){server};\n");
        let out = rewrite_env_fns(&inline, "start.ts", Env::Client)
            .unwrap()
            .unwrap();
        assert!(
            out.contains("const m = createStart(() => ({})).createMiddleware();"),
            "{out}"
        );

        // `createStart` from a module of the app counts once the caller found
        // it re-exports TanStack's.
        let kit = "import { createStart } from \"~/lib/kit\";\nexport const startInstance = createStart(() => ({}));";
        assert!(!declares_start_instance(
            kit,
            "start.ts",
            "startInstance",
            &[]
        ));
        let reexported = foreign_factory_imports(kit, "start.ts");
        assert_eq!(
            reexported,
            [("~/lib/kit".to_string(), "createStart".to_string())]
        );
        assert!(declares_start_instance(
            kit,
            "start.ts",
            "startInstance",
            &reexported
        ));
    }

    // A middleware is followed through the wrappers the instance is
    // (TanStack's `unwrapExpression` on a binding's initializer and on what a
    // link is called on), for the factory and the instance alike.
    #[test]
    fn a_middleware_chain_is_followed_through_typescript_wrappers() {
        let server = ".server(() => import(\"./x.server\"))";
        let instances = [("../start".to_string(), "startInstance".to_string())];
        for (import, root) in [
            (
                "import { createMiddleware } from \"@tanstack/react-start\";\n",
                "createMiddleware()",
            ),
            (
                "import { startInstance } from \"../start\";\n",
                "startInstance.createMiddleware()",
            ),
        ] {
            for (label, body, kept) in [
                (
                    "a cast variable",
                    format!("const base = {root} as any;\nexport const m = base{server};\n"),
                    "export const m = base;".to_string(),
                ),
                (
                    "a non-null variable",
                    format!("const base = {root};\nexport const m = base!{server};\n"),
                    "export const m = base!;".to_string(),
                ),
                (
                    "a cast chain",
                    format!("export const m = ({root} as any){server};\n"),
                    format!("export const m = ({root} as any);"),
                ),
                (
                    "a satisfied variable of a variable",
                    format!("const a = {root};\nconst base = (a satisfies object).middleware([]);\nexport const m = base{server};\n"),
                    "export const m = base;".to_string(),
                ),
            ] {
                let code = format!("{import}{body}");
                let out = rewrite_env_fns_with(&code, "a.ts", Env::Client, &[], &instances)
                    .unwrap()
                    .unwrap_or_else(|| panic!("{root}, {label}: left as written"));
                assert!(!out.contains("x.server"), "{root}, {label}:\n{out}");
                assert!(out.contains(&kept), "{root}, {label}:\n{out}");
                assert_eq!(out.lines().count(), code.lines().count(), "{label}");
            }
        }
    }

    // An optional chain is an OptionalCallExpression to TanStack's compiler,
    // never a candidate: it stays as written.
    #[test]
    fn an_optional_chain_is_left_as_written() {
        let instances = [("../start".to_string(), "startInstance".to_string())];
        for code in [
            "import { startInstance } from \"../start\";\nexport const m = startInstance?.createMiddleware().server(() => 1);\n",
            "import { startInstance } from \"../start\";\nexport const m = startInstance.createMiddleware()?.server(() => 1);\n",
            "import { createMiddleware } from \"@tanstack/react-start\";\nexport const m = createMiddleware()?.middleware([]).server(() => 1);\n",
            "import * as start from \"@tanstack/react-start\";\nexport const m = start?.createMiddleware().server(() => 1);\n",
        ] {
            assert_eq!(
                rewrite_env_fns_with(code, "a.ts", Env::Client, &[], &instances),
                Ok(None),
                "{code}"
            );
        }
        assert!(instance_imports(
            "import { startInstance } from \"../start\";\nexport const m = startInstance?.createMiddleware().server(() => 1);\n",
            "a.ts"
        )
        .is_empty());
    }

    // Only an import `createMiddleware` is called on, itself or through its
    // aliases, is asked about: its module is read and parsed for the answer.
    #[test]
    fn only_an_import_called_as_an_instance_is_asked_about() {
        let code = [
            "import { startInstance } from \"../start\";",
            "import { config } from \"./config\";",
            "import other from \"./other\";",
            "import { createMiddleware } from \"@tanstack/react-start\";",
            "const settings = config;",
            "const a = startInstance;",
            "const b = a as any;",
            "export const m = b.createMiddleware().server(() => settings);",
            "export const n = createMiddleware().server(() => other);",
        ]
        .join("\n");
        assert_eq!(
            instance_imports(&code, "a.ts"),
            [("../start".to_string(), "startInstance".to_string())]
        );
        // The factory called by its name is no member call.
        let plain = "import { helper } from \"./helper\";\nimport { createMiddleware } from \"@tanstack/react-start\";\nconst h = helper;\nexport const n = createMiddleware().server(() => h);\n";
        assert!(instance_imports(plain, "a.ts").is_empty());
    }

    #[test]
    fn only_a_call_inside_a_kept_implementation_takes_another_pass() {
        let flat = "const a = createIsomorphicFn().server(() => 1).client(() => createServerOnlyFn(() => 2));\nconst b = createClientOnlyFn(() => 3);\n";
        assert_eq!(passes(|| drop(rewrite(flat, Env::Server))), 1);
        let nested = "const a = createIsomorphicFn().client(() => 1).server(() => createServerOnlyFn(() => 2));\n";
        let mut out = String::new();
        assert_eq!(passes(|| out = rewrite(nested, Env::Server)), 2);
        assert!(out.contains("const a = () => () => 2;"), "{out}");
    }

    // Start resolves `iso.server(s).client(c)` through the binding
    // (compiler.js `resolveCalleeKind` -> `resolveIdentifierKind`, by name
    // over the module's top-level declarations, an alias or a `let`
    // included). Its client output for the first module is
    // `import { createServerOnlyFn } from "@tanstack/react-start";` and
    // `export const x = () => "c";`, `iso` and its factory gone; the
    // server's is `export const x = () => "s";`. An exported `iso` stays as
    // written (`export const iso = createIsomorphicFn();`).
    #[test]
    fn an_isomorphic_chain_on_a_module_variable_compiles_through_the_binding() {
        let code = "import { createIsomorphicFn, createServerOnlyFn } from \"@tanstack/react-start\";\nconst iso = createIsomorphicFn();\nexport const x = iso.server(() => \"s\").client(() => \"c\");\n";
        let client = rewrite_env_fns(code, "a.ts", Env::Client).unwrap().unwrap();
        assert!(
            client.starts_with("import { createServerOnlyFn } from \"@tanstack/react-start\";\n"),
            "{client}"
        );
        assert!(client.contains("export const x = () => \"c\";"), "{client}");
        assert!(
            !client.contains("iso") && !client.contains("\"s\""),
            "{client}"
        );
        assert_eq!(client.lines().count(), code.lines().count(), "{client}");
        let server = rewrite_env_fns(code, "a.ts", Env::Server).unwrap().unwrap();
        assert!(server.contains("export const x = () => \"s\";"), "{server}");
        assert!(
            !server.contains("createIsomorphicFn") && !server.contains("\"c\""),
            "{server}"
        );
        let aliased = "import { createIsomorphicFn } from \"@tanstack/react-start\";\nlet iso = createIsomorphicFn();\nconst iso2 = iso;\nexport const x = iso2.server(() => \"s\").client(() => \"c\");\n";
        let client = rewrite_env_fns(aliased, "a.ts", Env::Client)
            .unwrap()
            .unwrap();
        assert!(client.contains("export const x = () => \"c\";"), "{client}");
        assert!(!client.contains("iso"), "{client}");
        let exported = "import { createIsomorphicFn } from \"@tanstack/react-start\";\nexport const iso = createIsomorphicFn();\nexport const x = iso.server(() => \"s\").client(() => \"c\");\n";
        let client = rewrite_env_fns(exported, "a.ts", Env::Client)
            .unwrap()
            .unwrap();
        assert_eq!(
            client,
            "import { createIsomorphicFn } from \"@tanstack/react-start\";\nexport const iso = createIsomorphicFn();\nexport const x = () => \"c\";\n"
        );
    }

    // Start's methodChain walk follows the chain's own calls only. For
    // `const base = createIsomorphicFn().server(() => "s"); export const x =
    // base.client(() => "c"); export const y = base;` its client output is
    // `const base = () => {};`, `export const x = () => "c";`, `export const
    // y = base;`, and the server's `const base = () => "s";`, `export const
    // x = () => {};` (no `.server` link in `x`'s own chain). Under a wrapper
    // (`(iso as any).server(() => "s")!.client(() => "c")`) the walk stops
    // too: the client gets `() => "c"`, the server `() => {}`.
    #[test]
    fn only_a_chains_own_links_count_through_a_binding_or_a_wrapper() {
        let partial = "import { createIsomorphicFn } from \"@tanstack/react-start\";\nconst base = createIsomorphicFn().server(() => \"s\");\nexport const x = base.client(() => \"c\");\nexport const y = base;\n";
        let client = rewrite_env_fns(partial, "a.ts", Env::Client)
            .unwrap()
            .unwrap();
        assert!(
            client.contains(
                "\nconst base = () => {};\nexport const x = () => \"c\";\nexport const y = base;\n"
            ),
            "{client}"
        );
        let server = rewrite_env_fns(partial, "a.ts", Env::Server)
            .unwrap()
            .unwrap();
        assert!(
            server.contains(
                "\nconst base = () => \"s\";\nexport const x = () => {};\nexport const y = base;\n"
            ),
            "{server}"
        );
        let wrapped = "import { createIsomorphicFn } from \"@tanstack/react-start\";\nconst iso = createIsomorphicFn() as any;\nexport const x = (iso as any).server(() => \"s\")!.client(() => \"c\");\n";
        let client = rewrite_env_fns(wrapped, "a.ts", Env::Client)
            .unwrap()
            .unwrap();
        assert!(client.contains("export const x = () => \"c\";"), "{client}");
        let server = rewrite_env_fns(wrapped, "a.ts", Env::Server)
            .unwrap()
            .unwrap();
        assert!(server.contains("export const x = () => {};"), "{server}");
    }

    // A method chain is a candidate anywhere; Start's client output:
    // `export function f() {\n  return () => "c";\n}`.
    #[test]
    fn a_chain_on_a_module_variable_compiles_inside_a_function_too() {
        let code = "import { createIsomorphicFn } from \"@tanstack/react-start\";\nconst iso = createIsomorphicFn();\nexport function f() { return iso.server(() => \"s\").client(() => \"c\"); }\n";
        let client = rewrite_env_fns(code, "a.ts", Env::Client).unwrap().unwrap();
        assert!(
            client.contains("export function f() { return () => \"c\"; }"),
            "{client}"
        );
        assert!(!client.contains("iso"), "{client}");
    }

    // Start's candidates are the `.server(` / `.client(` calls: a bare
    // `createIsomorphicFn()` is left as written, its import with it (client
    // output: `import { createIsomorphicFn } from "@tanstack/react-start";`,
    // `export const fn = createIsomorphicFn();`, `export const g = () => {};`),
    // and a module with nothing else is unchanged.
    #[test]
    fn a_bare_isomorphic_factory_call_stays_with_its_import() {
        let code = "import { createIsomorphicFn } from \"@tanstack/react-start\";\nexport const fn = createIsomorphicFn();\nexport const g = createIsomorphicFn().server(() => 1);\nexport function f() { return createIsomorphicFn(); }\n";
        let client = rewrite_env_fns(code, "a.ts", Env::Client).unwrap().unwrap();
        assert_eq!(
            client,
            "import { createIsomorphicFn } from \"@tanstack/react-start\";\nexport const fn = createIsomorphicFn();\nexport const g = () => {};\nexport function f() { return createIsomorphicFn(); }\n"
        );
        assert_eq!(
            rewrite_env_fns(
                "import { createIsomorphicFn } from \"@tanstack/react-start\";\nexport const fn = createIsomorphicFn();\n",
                "a.ts",
                Env::Client
            ),
            Ok(None)
        );
    }

    // Start finds a direct call anywhere by its callee's name
    // (`isNestedDirectCallCandidate`), and any simple call initializing a
    // module variable (`isTopLevelDirectCallCandidate`), resolving the
    // binding after. So for `import { createServerOnlyFn as so,
    // createClientOnlyFn }` its client output keeps `export function f() {
    // return so(() => 1)(); }` and `export const h = () => so(() => 2);` as
    // written, the import of `so` too, while `export const g = so(() => 2);`
    // becomes the throwing stub and `export default createClientOnlyFn(() =>
    // 3);` becomes `export default () => 3;`. A namespace member carries the
    // factory's name: `S.createServerOnlyFn(() => 1)()` in a function
    // compiles to `(() => {\n  throw new Error(..);\n})()`.
    #[test]
    fn a_renamed_env_only_import_compiles_at_module_level_only() {
        let code = "import { createServerOnlyFn as so, createClientOnlyFn, createIsomorphicFn as iso } from \"@tanstack/react-start\";\nexport function f() { return so(() => 1)(); }\nexport const g = so(() => 2);\nexport default createClientOnlyFn(() => 3);\nexport const h = () => so(() => 2);\nexport function k() { return iso().client(() => 1); }\n";
        let client = rewrite_env_fns(code, "a.ts", Env::Client).unwrap().unwrap();
        assert!(
            client.starts_with(
                "import { createServerOnlyFn as so } from \"@tanstack/react-start\";\n"
            ),
            "{client}"
        );
        for expected in [
            "export function f() { return so(() => 1)(); }",
            "export const g = () => { throw new Error(\"createServerOnlyFn() functions can only be called on the server!\"); };",
            "export default () => 3;",
            "export const h = () => so(() => 2);",
            "export function k() { return () => 1; }",
        ] {
            assert!(client.contains(expected), "{expected}:\n{client}");
        }
        let ns = "import * as S from \"@tanstack/react-start\";\nexport function f() { return S.createServerOnlyFn(() => 1)(); }\n";
        let client = rewrite_env_fns(ns, "a.ts", Env::Client).unwrap().unwrap();
        assert!(
            client.contains("export function f() { return (() => { throw new Error("),
            "{client}"
        );
        assert!(!client.contains("import * as S"), "{client}");
    }

    // Babel's generator parenthesizes the replacement under a TypeScript
    // wrapper and in a class's `extends`. Start's client output: `export
    // const c = (() => {\n  throw new Error(..);\n})!;`, `export const d =
    // (() => {..}) as any;`, `export const e = (() => 2) satisfies
    // Function;`, `export const a = <any> (() => {..});`, `class K extends
    // (() => {..}) {}`, `export const b = (() => 2)!;`, and bare where no
    // parentheses are needed: `export const h = [() => 3];`, `const i = x ??
    // (() => 4);`.
    #[test]
    fn a_replacement_under_a_typescript_wrapper_or_extends_is_parenthesized() {
        let stub = "(() => { throw new Error(\"createServerOnlyFn() functions can only be called on the server!\"); })";
        let body = "export const c = createServerOnlyFn(fn)!;\nexport const d = createServerOnlyFn(() => 1) as any;\nexport const e = createIsomorphicFn().client(() => 2) satisfies Function;\nexport const a = <any>createServerOnlyFn(() => 1);\nclass K extends createServerOnlyFn(() => 1) {}\nexport const b = createIsomorphicFn().client(() => 2)!;\nexport const h = [createIsomorphicFn().client(() => 3)];\nconst i = x ?? createIsomorphicFn().client(() => 4);\n";
        let client = rewrite(body, Env::Client);
        for expected in [
            format!("export const c = {stub}!;"),
            format!("export const d = {stub} as any;"),
            "export const e = (() => 2) satisfies Function;".to_string(),
            format!("export const a = <any>{stub};"),
            format!("class K extends {stub} {{}}"),
            "export const b = (() => 2)!;".to_string(),
            "export const h = [() => 3];".to_string(),
            "const i = x ?? (() => 4);".to_string(),
        ] {
            assert!(client.contains(&expected), "{expected}:\n{client}");
        }
        let server = rewrite(body, Env::Server);
        assert!(
            server.contains("export const d = (() => 1) as any;"),
            "{server}"
        );
    }

    // The compiler's methodChain keeps the innermost link of each name, so
    // a repeated side is the first one written. Start's output for
    // `export const twiceServer = createIsomorphicFn().server(() => 'a').server(() => 'b')`
    // is `export const twiceServer = () => 'a';` on the server and
    // `export const twiceServer = () => {};` on the client; oj kept `'b'`.
    #[test]
    fn repeated_isomorphic_links_keep_the_innermost() {
        let body = "export const twiceServer = createIsomorphicFn().server(() => 'a').server(() => 'b');\nexport const twiceClient = createIsomorphicFn().client(() => 'c').server(() => 's').client(() => 'd');\n";
        let server = rewrite(body, Env::Server);
        assert!(
            server.contains("export const twiceServer = () => 'a';"),
            "{server}"
        );
        assert!(
            server.contains("export const twiceClient = () => 's';"),
            "{server}"
        );
        let client = rewrite(body, Env::Client);
        assert!(
            client.contains("export const twiceServer = () => {};"),
            "{client}"
        );
        assert!(
            client.contains("export const twiceClient = () => 'c';"),
            "{client}"
        );
    }

    // `resolveBindingKind` carries a factory's kind through an alias (an
    // initializer that is an identifier), so `so(f)` compiles where
    // `createServerOnlyFn(f)` does, and the alias goes with the import once
    // nothing else reads them. Start's output for
    //   const so = createServerOnlyFn
    //   export const viaAlias = so(() => 'alias')
    // is `export const viaAlias = () => 'alias';` on the server and
    // `export const viaAlias = () => { throw new Error("createServerOnlyFn()
    // functions can only be called on the server!"); };` on the client, the
    // import and `so` gone from both (here the import's other names, never
    // read, are no candidates and stay); oj left the call and both bindings.
    // Inside a function the alias is no candidate (Start's nested candidates
    // go by the factory's name), so `so(f)` there stays, and `so` with it.
    #[test]
    fn an_alias_of_an_env_only_factory_compiles_and_goes() {
        let body = "const so = createServerOnlyFn;\nconst so2 = so;\nexport const viaAlias = so(() => 'alias');\nexport const viaAlias2 = so2(() => 'alias2');\n";
        let server = rewrite(body, Env::Server);
        assert!(
            server.contains("export const viaAlias = () => 'alias';"),
            "{server}"
        );
        assert!(
            server.contains("export const viaAlias2 = () => 'alias2';"),
            "{server}"
        );
        assert!(
            !server.contains("const so")
                && server.contains("import { createIsomorphicFn, createClientOnlyFn } from"),
            "{server}"
        );
        let client = rewrite(body, Env::Client);
        assert!(
            client.contains("export const viaAlias = () => { throw new Error(\"createServerOnlyFn() functions can only be called on the server!\"); };"),
            "{client}"
        );
        assert!(
            !client.contains("const so")
                && client.contains("import { createIsomorphicFn, createClientOnlyFn } from"),
            "{client}"
        );
        let nested =
            "const so = createServerOnlyFn;\nexport function f() {\n  return so(() => 1);\n}\n";
        assert_eq!(
            rewrite_env_fns(&format!("{IMPORT}{nested}"), "a.ts", Env::Server).unwrap(),
            None
        );
    }
}
