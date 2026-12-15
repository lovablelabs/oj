// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::collections::HashSet;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, AssignmentExpression, AssignmentOperator, AssignmentTarget, CallExpression,
    Expression, ObjectExpression, ObjectPropertyKind, PropertyKey, Statement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_codegen::Codegen;
use oxc_minifier::{CompressOptions, Compressor};
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use oxc_transformer_plugins::{ReplaceGlobalDefines, ReplaceGlobalDefinesConfig};

use crate::{CompileError, CompileOutput};

/// A dependency file: ESM goes through the normal compile with `env`'s
/// defines (so `process.env.NODE_ENV` is replaced), CJS is wrapped. `stylex`
/// compiles a dependency the StyleX plugin reaches (one kept out of the
/// pre-bundle), in either module format.
pub fn compile_dep(
    path: &Path,
    url: &str,
    source_text: &str,
    resolve: &mut dyn FnMut(&str) -> Option<String>,
    env: Option<std::sync::Arc<crate::ImportMetaEnv>>,
    stylex: Option<&std::sync::Arc<oj_stylex::plugin::StylexPlugin>>,
) -> Result<CompileOutput, CompileError> {
    if has_module_syntax(path, source_text) {
        let opts = crate::CompileOptions {
            refresh: false,
            sourcemap: false,
            env,
            stylex: stylex.cloned(),
            ..crate::CompileOptions::dev()
        };
        return crate::compile_module(path, source_text, &opts, Some(resolve));
    }
    // Babel compiles `require` forms too; the wrap follows the compile.
    let compiled = match stylex {
        Some(plugin) if plugin.handles(&path.to_string_lossy(), source_text) => plugin
            .transform_source(path, source_text)
            .map_err(|message| CompileError::Transform {
                path: path.to_path_buf(),
                message,
            })?,
        _ => None,
    };
    let Some(compiled) = compiled else {
        return wrap_cjs(path, url, source_text, resolve);
    };
    let mut out = wrap_cjs(path, url, &compiled.code, resolve)?;
    out.stylex_rules = compiled.rules;
    Ok(out)
}

pub fn has_module_syntax_pub(path: &Path, source_text: &str) -> bool {
    has_module_syntax(path, source_text)
}

/// Whether `source_text` reads as CommonJS: it parses as a module with no
/// import or export, or only as a script (sloppy-mode code a module parse
/// refuses: a reserved word as a binding, `with`, an octal literal). One
/// that parses as neither (JSX or Flow shipped in a `.js` file) is not known
/// to be, where [`has_module_syntax_pub`] says "no module syntax" for it.
pub fn is_commonjs_source(source_text: &str) -> bool {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source_text, SourceType::mjs()).parse();
    if !parsed.fatal_error {
        return !parsed.program.body.iter().any(is_module_statement);
    }
    // `import` and `export` are diagnostics a script parse recovers from,
    // so the recovered body is asked too.
    let allocator = Allocator::default();
    let script = Parser::new(&allocator, source_text, SourceType::cjs()).parse();
    !script.fatal_error && !script.program.body.iter().any(is_module_statement)
}

#[derive(Debug)]
pub struct CjsFactoryAnalysis {
    pub body: String,
    pub requires: Vec<String>,
    /// Statically-detected `exports.X = ...` / `module.exports = { X }` names,
    /// used to re-export a bundled package entry's members as ESM named exports.
    pub named_exports: Vec<String>,
    /// `require()`d specifiers that are re-export sources (`module.exports =
    /// require("./x")` / `__exportStar`), so a bundler can pull their names too.
    pub reexport_requires: Vec<String>,
}

pub fn analyze_for_factory(
    path: &Path,
    source_text: &str,
) -> Result<CjsFactoryAnalysis, CompileError> {
    let LoweredCjs { body, analysis } = lower_and_analyze(path, source_text)?;
    let mut requires = analysis.requires;
    requires.extend(analysis.reexport_requires.iter().cloned());
    Ok(CjsFactoryAnalysis {
        body,
        requires: dedup_in_order(requires),
        named_exports: analysis.named_exports,
        reexport_requires: analysis.reexport_requires,
    })
}

/// Drops repeated entries, keeping the first occurrence of each.
fn dedup_in_order(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|s| seen.insert(s.clone()))
        .collect()
}

fn has_module_syntax(_path: &Path, source_text: &str) -> bool {
    // An import or export declaration spells its keyword out, so a source
    // with neither word (most CommonJS) is spared the parse; one with the
    // word in a comment or a string still goes to the parse, which decides.
    if !crate::scan(&crate::F_IMPORT, source_text) && !crate::scan(&crate::F_EXPORT, source_text) {
        return false;
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source_text, SourceType::mjs()).parse();
    !parsed.fatal_error && parsed.program.body.iter().any(is_module_statement)
}

fn is_module_statement(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::ImportDeclaration(_)
            | Statement::ExportDeclaration(_)
            | Statement::ExportNamedDeclaration(_)
            | Statement::ExportFromDeclaration(_)
            | Statement::ExportAllDeclaration(_)
            | Statement::ExportDefaultDeclaration(_)
    )
}

/// A CJS module after NODE_ENV folding and DCE, plus what it requires/exports.
struct LoweredCjs {
    body: String,
    analysis: CjsAnalyzer,
}

fn lower_and_analyze(path: &Path, source_text: &str) -> Result<LoweredCjs, CompileError> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source_text, SourceType::cjs()).parse();
    if parsed.fatal_error {
        let message = parsed
            .diagnostics
            .into_iter()
            .map(|d| format!("{d:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(CompileError::Parse {
            path: path.to_path_buf(),
            message,
        });
    }
    let mut program = parsed.program;

    let scoping = SemanticBuilder::new()
        .build(&program)
        .semantic
        .into_scoping();
    let config = ReplaceGlobalDefinesConfig::new(&[("process.env.NODE_ENV", "'development'")])
        .expect("static define config");
    let _ = ReplaceGlobalDefines::new(&allocator, config).build(scoping, &mut program);

    Compressor::new(&allocator).dead_code_elimination(&mut program, CompressOptions::dce());

    let mut analysis = CjsAnalyzer::default();
    analysis.visit_program(&program);

    Ok(LoweredCjs {
        body: Codegen::new().build(&program).code,
        analysis,
    })
}

pub fn wrap_cjs(
    path: &Path,
    url: &str,
    source_text: &str,
    resolve: &mut dyn FnMut(&str) -> Option<String>,
) -> Result<CompileOutput, CompileError> {
    let LoweredCjs { body, analysis } = lower_and_analyze(path, source_text)?;

    let mut out = String::new();
    let mut resolved_imports: Vec<String> = Vec::new();
    let deps = import_requires(
        &dedup_in_order(analysis.requires.clone()),
        resolve,
        &mut out,
        &mut resolved_imports,
    );
    if analysis.has_dynamic_require {
        out.push_str(&format!(
            "console.warn(\"[oj] {url} contains dynamic require(); calls will throw\");\n"
        ));
    }
    out.push_str(&wrapper(url, &deps, &body));

    for spec in &analysis.reexport_requires {
        if let Some(dep_url) = resolve(spec) {
            out.push_str(&format!("export * from {dep_url:?};\n"));
            if !resolved_imports.contains(&dep_url) {
                resolved_imports.push(dep_url);
            }
        }
    }
    push_named_exports(&analysis.named_exports, &mut out);

    Ok(CompileOutput {
        code: out,
        map_json: None,
        imports: resolved_imports,
        dynamic_imports: Vec::new(),
        import_bindings: Vec::new(),
        is_refresh_boundary: false,
        hot_accept: None,
        stylex_rules: Vec::new(),
    })
}

/// Emits one namespace import per resolvable require into `out` and returns
/// the `__oj_deps` table entries. Unresolved specifiers get no import; the
/// runtime `require` throws for them.
///
/// Namespace import, not `{ __cjs_exports }`: a required dep may be genuine
/// ESM (e.g. an aliased polyfill) with no __cjs_exports. __oj_cjs_interop
/// unwraps oj-compiled CJS to its module.exports and passes ESM through.
fn import_requires(
    requires: &[String],
    resolve: &mut dyn FnMut(&str) -> Option<String>,
    out: &mut String,
    resolved_imports: &mut Vec<String>,
) -> String {
    let mut deps = String::new();
    for (i, spec) in requires.iter().enumerate() {
        if let Some(dep_url) = resolve(spec) {
            out.push_str(&format!("import * as __oj_ns_{i} from {dep_url:?};\n"));
            deps.push_str(&format!("  {spec:?}: __oj_cjs_interop(__oj_ns_{i}),\n"));
            resolved_imports.push(dep_url);
        }
    }
    deps
}

/// The CommonJS environment (`module`, `exports`, `require`, `__filename`,
/// `__dirname`) around `body`, with `__cjs_exports` and default exports.
fn wrapper(url: &str, deps: &str, body: &str) -> String {
    format!(
        r#"function __oj_cjs_interop(ns) {{
  return ns && Object.prototype.hasOwnProperty.call(ns, "__cjs_exports") ? ns.__cjs_exports : ns;
}}
const __oj_deps = {{
{deps}}};
const module = {{ exports: {{}} }};
var exports = module.exports;
function require(id) {{
  if (Object.prototype.hasOwnProperty.call(__oj_deps, id)) return __oj_deps[id];
  throw new Error("[oj] unresolved require(" + JSON.stringify(id) + ") in {url}");
}}
const __filename = {url:?};
const __dirname = {dirname:?};
(function () {{
{body}
}}).call(module.exports);
export const __cjs_exports = module.exports;
export default (module.exports && module.exports.__esModule) ? module.exports["default"] : module.exports;
"#,
        dirname = url.rsplit_once('/').map(|(d, _)| d).unwrap_or(""),
    )
}

fn push_named_exports(names: &[String], out: &mut String) {
    let mut seen = HashSet::new();
    for (i, name) in names
        .iter()
        .filter(|n| is_valid_export_name(n) && seen.insert(n.as_str()))
        .enumerate()
    {
        out.push_str(&format!(
            "const __oj_export_{i} = module.exports[{name:?}];\nexport {{ __oj_export_{i} as {name} }};\n"
        ));
    }
}

// The simple name a callee ultimately invokes, unwrapping member access and the
// `(0, obj.method)` sequence form emitted by transpilers.
fn call_name<'a>(expr: &'a Expression) -> Option<&'a str> {
    match expr {
        Expression::Identifier(id) => Some(id.name.as_str()),
        Expression::StaticMemberExpression(m) => Some(m.property.name.as_str()),
        Expression::ParenthesizedExpression(p) => call_name(&p.expression),
        Expression::SequenceExpression(s) => s.expressions.last().and_then(call_name),
        _ => None,
    }
}

fn is_export_star_helper(callee: &Expression) -> bool {
    matches!(
        call_name(callee),
        Some("__exportStar" | "__export" | "_export_star" | "__reExport")
    )
}

fn is_valid_export_name(name: &str) -> bool {
    if name == "default" || name == "__cjs_exports" || name.starts_with("__oj_") {
        return false;
    }
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

#[derive(Default)]
struct CjsAnalyzer {
    requires: Vec<String>,
    named_exports: Vec<String>,
    reexport_requires: Vec<String>,
    has_dynamic_require: bool,
}

fn require_specifier<'a>(call: &'a CallExpression) -> Option<&'a str> {
    let Expression::Identifier(callee) = &call.callee else {
        return None;
    };
    if callee.name != "require" || call.arguments.len() != 1 {
        return None;
    }
    match call.arguments[0].as_expression() {
        Some(Expression::StringLiteral(s)) => Some(crate::lit_str(s.value)),
        _ => None,
    }
}

fn is_exports_expression(expr: &Expression) -> bool {
    match expr {
        Expression::Identifier(id) => id.name == "exports",
        Expression::StaticMemberExpression(member) => {
            matches!(&member.object, Expression::Identifier(id) if id.name == "module")
                && member.property.name == "exports"
        }
        _ => false,
    }
}

impl<'a> Visit<'a> for CjsAnalyzer {
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Expression::Identifier(callee) = &it.callee {
            if callee.name == "require" {
                match require_specifier(it) {
                    Some(spec) => self.requires.push(spec.to_string()),
                    None => self.has_dynamic_require = true,
                }
            }
        }
        // TypeScript/tslib/swc compile `export * from "x"` to a helper call
        // (`__exportStar(require("x"), exports)`, `(0, tslib_1.__exportStar)(...)`);
        // without this a re-exporting barrel exposes no named exports.
        if is_export_star_helper(&it.callee) {
            if let Some(Expression::CallExpression(inner)) =
                it.arguments.first().and_then(|a| a.as_expression())
            {
                if let Some(spec) = require_specifier(inner) {
                    self.reexport_requires.push(spec.to_string());
                }
            }
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if it.operator == AssignmentOperator::Assign {
            match &it.left {
                AssignmentTarget::StaticMemberExpression(member)
                    if is_exports_expression(&member.object) =>
                {
                    self.named_exports.push(member.property.name.to_string());
                }
                AssignmentTarget::StaticMemberExpression(member)
                    if member.property.name == "exports"
                        && matches!(&member.object, Expression::Identifier(id) if id.name == "module") =>
                {
                    self.collect_module_exports_value(&it.right);
                }
                _ => {}
            }
        }
        walk::walk_assignment_expression(self, it);
    }
}

impl CjsAnalyzer {
    fn collect_module_exports_value(&mut self, value: &Expression) {
        match value {
            Expression::CallExpression(call) => {
                if let Some(spec) = require_specifier(call) {
                    self.reexport_requires.push(spec.to_string());
                }
            }
            Expression::ObjectExpression(obj) => {
                for prop in &obj.properties {
                    // A method or accessor (`foo() {}`, `get foo() {}`) names an
                    // export like a value does (oxc 0.162 keeps them apart).
                    let key = match prop {
                        ObjectPropertyKind::ObjectProperty(p) => &p.key,
                        ObjectPropertyKind::MethodProperty(m) => &m.key,
                        ObjectPropertyKind::SpreadProperty(_) => continue,
                    };
                    match key {
                        PropertyKey::StaticIdentifier(id) => {
                            self.named_exports.push(id.name.to_string());
                        }
                        PropertyKey::StaticStringLiteral(s) | PropertyKey::StringLiteral(s) => {
                            self.named_exports.push(crate::lit_str(s.value).to_string());
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

/// What a CommonJS module puts on `module.exports`, read without running it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CjsExportNames {
    /// `exports.X =`, `module.exports.X =`, `Object.defineProperty(exports, "X")`
    /// and the keys of a `module.exports = { ... }` literal.
    pub names: Vec<String>,
    /// Specifiers of `module.exports = require("x")` and `__exportStar(require("x"))`.
    pub reexports: Vec<String>,
}

/// The names a CommonJS module exports when `process.env.NODE_ENV` is
/// `node_env`, the way Node's cjs-module-lexer reads them plus NODE_ENV
/// branch folding. None whenever the names could differ from the keys
/// `require` returns: a source that does not parse, a `module.exports`
/// assigned anything but an object literal or a `require()`, assigned twice or
/// under a branch NODE_ENV does not decide, or mixed with `exports.X`; an
/// `exports.X` only under such a branch (an `if`, `?:`, `&&`/`||`, `switch`,
/// loop, `try`, logical assignment or optional chain), or inside a function
/// that is not called on the spot, or in a scope that can `return` early; an
/// `__esModule` marker (whose `default` a consumer unwraps); a `delete`; and
/// `exports` handed to a call other than `Object.defineProperty` with a
/// literal key and an enumerable descriptor (`Object.assign`, a `forEach`
/// copy loop).
pub fn cjs_export_names(source_text: &str, node_env: &str) -> Option<CjsExportNames> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source_text, SourceType::cjs()).parse();
    if parsed.fatal_error {
        return None;
    }
    let mut reader = ExportNameReader {
        node_env,
        out: CjsExportNames::default(),
        opaque: false,
        assignments: 0,
        undecided: 0,
        member_names: false,
        branch_names: HashSet::new(),
        sure_names: HashSet::new(),
        scopes: vec![Scope {
            inline: true,
            ..Scope::default()
        }],
        inline: HashSet::new(),
    };
    reader.visit_program(&parsed.program);
    let program = reader.scopes.pop().unwrap_or_default();
    if reader.opaque
        || (program.returns && program.exports)
        || !reader.branch_names.is_subset(&reader.sure_names)
        || reader.assignments > 1
        || (reader.assignments == 1 && reader.member_names)
        || reader.out.names.iter().any(|n| n == "__esModule")
    {
        return None;
    }
    let mut out = reader.out;
    out.names = dedup_in_order(out.names);
    out.reexports = dedup_in_order(out.reexports);
    Some(out)
}

struct ExportNameReader<'e> {
    node_env: &'e str,
    out: CjsExportNames,
    opaque: bool,
    /// `module.exports =` assignments seen.
    assignments: u32,
    /// Branches entered whose test NODE_ENV does not decide.
    undecided: u32,
    /// A name came from `exports.X =` or `Object.defineProperty(exports, ..)`.
    member_names: bool,
    /// Names set only under an undecided branch, and those set regardless:
    /// a branch's name is certain only when it is also set outside one.
    branch_names: HashSet<String>,
    sure_names: HashSet<String>,
    /// The function bodies being read, innermost last; the program first.
    scopes: Vec<Scope>,
    /// Starts of function expressions called where they are defined.
    inline: HashSet<u32>,
}

#[derive(Default)]
struct Scope {
    /// Called on the spot (an IIFE) or the program itself: its body runs.
    inline: bool,
    returns: bool,
    exports: bool,
}

/// The function a call runs where it is defined: `(function () {})()`,
/// `(() => {})()` and `(function () {}).call(this)`.
fn inline_callee(callee: &Expression) -> Option<u32> {
    let callee = match callee.without_parentheses() {
        Expression::StaticMemberExpression(m)
            if m.property.name == "call" || m.property.name == "apply" =>
        {
            m.object.without_parentheses()
        }
        other => other,
    };
    match callee {
        Expression::FunctionExpression(f) => Some(f.span.start),
        Expression::ArrowFunctionExpression(a) => Some(a.span.start),
        _ => None,
    }
}

/// A property descriptor literal with `enumerable: true`, so `Object.keys`
/// (and `require`'s consumers) see the property.
fn enumerable(descriptor: &ObjectExpression) -> bool {
    descriptor.properties.iter().any(|prop| {
        matches!(prop, ObjectPropertyKind::ObjectProperty(p)
            if matches!(&p.key, PropertyKey::StaticIdentifier(id) if id.name == "enumerable")
                && matches!(&p.value, Expression::BooleanLiteral(b) if b.value))
    })
}

fn is_node_env(expr: &Expression) -> bool {
    let Expression::StaticMemberExpression(env) = expr.without_parentheses() else {
        return false;
    };
    let Expression::StaticMemberExpression(process) = &env.object else {
        return false;
    };
    env.property.name == "NODE_ENV"
        && process.property.name == "env"
        && matches!(&process.object, Expression::Identifier(id) if id.name == "process")
}

impl ExportNameReader<'_> {
    /// A branch test decided by NODE_ENV alone: comparisons of
    /// `process.env.NODE_ENV` with a string, negated or combined.
    fn fold(&self, test: &Expression) -> Option<bool> {
        use oxc_syntax::operator::{BinaryOperator, LogicalOperator, UnaryOperator};
        match test.without_parentheses() {
            Expression::BinaryExpression(b) => {
                let literal = |e: &Expression| match e.without_parentheses() {
                    Expression::StringLiteral(s) => Some(crate::lit_str(s.value).to_string()),
                    Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
                        .quasis
                        .first()
                        .and_then(|q| q.value.cooked)
                        .map(|c| crate::lit_str(c).to_string()),
                    _ => None,
                };
                let other = if is_node_env(&b.left) {
                    literal(&b.right)?
                } else if is_node_env(&b.right) {
                    literal(&b.left)?
                } else {
                    return None;
                };
                let equal = other == self.node_env;
                match b.operator {
                    BinaryOperator::StrictEquality | BinaryOperator::Equality => Some(equal),
                    BinaryOperator::StrictInequality | BinaryOperator::Inequality => Some(!equal),
                    _ => None,
                }
            }
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::LogicalNot => {
                self.fold(&u.argument).map(|v| !v)
            }
            Expression::LogicalExpression(l) => {
                let (left, right) = (self.fold(&l.left), self.fold(&l.right));
                match l.operator {
                    LogicalOperator::And => match (left, right) {
                        (Some(false), _) | (_, Some(false)) => Some(false),
                        (Some(true), Some(true)) => Some(true),
                        _ => None,
                    },
                    LogicalOperator::Or => match (left, right) {
                        (Some(true), _) | (_, Some(true)) => Some(true),
                        (Some(false), Some(false)) => Some(false),
                        _ => None,
                    },
                    LogicalOperator::Coalesce => None,
                }
            }
            _ => None,
        }
    }

    /// A property of the exports object names an export when its key is a
    /// plain identifier or string; any other key makes the object opaque.
    fn export_name(&mut self, key: &PropertyKey) {
        match key {
            PropertyKey::StaticIdentifier(id) => self.out.names.push(id.name.to_string()),
            PropertyKey::StaticStringLiteral(s) | PropertyKey::StringLiteral(s) => {
                self.out.names.push(crate::lit_str(s.value).to_string())
            }
            _ => self.opaque = true,
        }
    }

    fn reexport(&mut self, value: &Expression) -> bool {
        match value.without_parentheses() {
            Expression::CallExpression(call) => match require_specifier(call) {
                Some(spec) => {
                    self.out.reexports.push(spec.to_string());
                    true
                }
                None => false,
            },
            _ => false,
        }
    }

    fn member_name(&mut self, name: String) {
        self.exports_here();
        // Only running it shows whether the branch adds the name.
        if self.undecided > 0 {
            self.branch_names.insert(name.clone());
        } else {
            self.sure_names.insert(name.clone());
        }
        self.member_names = true;
        self.out.names.push(name);
    }

    /// The current scope sets exports: a function only defined, not run, may
    /// never set them.
    fn exports_here(&mut self) {
        if self.scopes.iter().any(|scope| !scope.inline) {
            self.opaque = true;
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.exports = true;
        }
    }

    fn undecided<T>(&mut self, visit: impl FnOnce(&mut Self) -> T) -> T {
        self.undecided += 1;
        let out = visit(self);
        self.undecided -= 1;
        out
    }

    fn scope(&mut self, start: u32, visit: impl FnOnce(&mut Self)) {
        self.scopes.push(Scope {
            inline: self.inline.contains(&start),
            ..Scope::default()
        });
        visit(self);
        let scope = self.scopes.pop().unwrap_or_default();
        // A return can skip the exports after it.
        if scope.returns && scope.exports {
            self.opaque = true;
        }
    }

    fn module_exports_value(&mut self, value: &Expression) {
        self.exports_here();
        self.assignments += 1;
        if self.undecided > 0 {
            self.opaque = true;
        }
        if self.reexport(value) {
            return;
        }
        let Expression::ObjectExpression(obj) = value.without_parentheses() else {
            self.opaque = true;
            return;
        };
        for prop in &obj.properties {
            match prop {
                // A method (`foo() {}`) names an export like a value does.
                ObjectPropertyKind::ObjectProperty(p) => self.export_name(&p.key),
                ObjectPropertyKind::MethodProperty(m) => self.export_name(&m.key),
                ObjectPropertyKind::SpreadProperty(spread) => {
                    if !self.reexport(&spread.argument) {
                        self.opaque = true;
                    }
                }
            }
        }
    }
}

impl<'a> Visit<'a> for ExportNameReader<'_> {
    fn visit_if_statement(&mut self, it: &oxc_ast::ast::IfStatement<'a>) {
        match self.fold(&it.test) {
            Some(true) => self.visit_statement(&it.consequent),
            Some(false) => {
                if let Some(alt) = &it.alternate {
                    self.visit_statement(alt);
                }
            }
            None => self.undecided(|r| walk::walk_if_statement(r, it)),
        }
    }

    fn visit_conditional_expression(&mut self, it: &oxc_ast::ast::ConditionalExpression<'a>) {
        match self.fold(&it.test) {
            Some(true) => self.visit_expression(&it.consequent),
            Some(false) => self.visit_expression(&it.alternate),
            None => self.undecided(|r| walk::walk_conditional_expression(r, it)),
        }
    }

    fn visit_logical_expression(&mut self, it: &oxc_ast::ast::LogicalExpression<'a>) {
        use oxc_syntax::operator::LogicalOperator;
        let left = self.fold(&it.left);
        let skip_right = matches!(
            (left, it.operator),
            (Some(false), LogicalOperator::And) | (Some(true), LogicalOperator::Or)
        );
        self.visit_expression(&it.left);
        if !skip_right {
            let undecided = left.is_none();
            self.undecided += u32::from(undecided);
            self.visit_expression(&it.right);
            self.undecided -= u32::from(undecided);
        }
    }

    fn visit_switch_statement(&mut self, it: &oxc_ast::ast::SwitchStatement<'a>) {
        self.undecided(|r| walk::walk_switch_statement(r, it));
    }

    fn visit_try_statement(&mut self, it: &oxc_ast::ast::TryStatement<'a>) {
        self.undecided(|r| walk::walk_try_statement(r, it));
    }

    fn visit_for_statement(&mut self, it: &oxc_ast::ast::ForStatement<'a>) {
        self.undecided(|r| walk::walk_for_statement(r, it));
    }

    fn visit_for_in_statement(&mut self, it: &oxc_ast::ast::ForInStatement<'a>) {
        self.undecided(|r| walk::walk_for_in_statement(r, it));
    }

    fn visit_for_of_statement(&mut self, it: &oxc_ast::ast::ForOfStatement<'a>) {
        self.undecided(|r| walk::walk_for_of_statement(r, it));
    }

    fn visit_while_statement(&mut self, it: &oxc_ast::ast::WhileStatement<'a>) {
        self.undecided(|r| walk::walk_while_statement(r, it));
    }

    fn visit_do_while_statement(&mut self, it: &oxc_ast::ast::DoWhileStatement<'a>) {
        self.undecided(|r| walk::walk_do_while_statement(r, it));
    }

    fn visit_chain_expression(&mut self, it: &oxc_ast::ast::ChainExpression<'a>) {
        self.undecided(|r| walk::walk_chain_expression(r, it));
    }

    fn visit_return_statement(&mut self, it: &oxc_ast::ast::ReturnStatement<'a>) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.returns = true;
        }
        walk::walk_return_statement(self, it);
    }

    fn visit_function(
        &mut self,
        it: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        self.scope(it.span.start, |r| walk::walk_function(r, it, flags));
    }

    fn visit_arrow_function_expression(&mut self, it: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        self.scope(it.span.start, |r| {
            walk::walk_arrow_function_expression(r, it)
        });
    }

    fn visit_unary_expression(&mut self, it: &oxc_ast::ast::UnaryExpression<'a>) {
        if it.operator == oxc_syntax::operator::UnaryOperator::Delete {
            if let Some(member) = it.argument.as_member_expression() {
                if is_exports_expression(member.object()) {
                    self.opaque = true;
                }
            }
        }
        walk::walk_unary_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Some(start) = inline_callee(&it.callee) {
            self.inline.insert(start);
        }
        let star = is_export_star_helper(&it.callee);
        if star {
            if let Some(Expression::CallExpression(inner)) =
                it.arguments.first().and_then(|a| a.as_expression())
            {
                if let Some(spec) = require_specifier(inner) {
                    self.out.reexports.push(spec.to_string());
                }
            }
        }
        let define = matches!(&it.callee, Expression::StaticMemberExpression(callee)
            if callee.property.name == "defineProperty"
                && matches!(&callee.object, Expression::Identifier(id) if id.name == "Object"));
        for (index, arg) in it.arguments.iter().enumerate() {
            if !arg.as_expression().is_some_and(is_exports_expression) {
                continue;
            }
            // `__exportStar(require("x"), exports)` copies x's names, read above.
            if star && index == 1 {
                continue;
            }
            let args = it.arguments.as_slice();
            match (define, index, args.get(1), args.get(2)) {
                (
                    true,
                    0,
                    Some(Argument::StringLiteral(key)),
                    Some(Argument::ObjectExpression(descriptor)),
                ) if enumerable(descriptor) => {
                    self.member_name(crate::lit_str(key.value).to_string());
                }
                _ => self.opaque = true,
            }
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if it.operator == AssignmentOperator::Assign {
            match &it.left {
                AssignmentTarget::StaticMemberExpression(member)
                    if is_exports_expression(&member.object) =>
                {
                    self.member_name(member.property.name.to_string());
                }
                AssignmentTarget::ComputedMemberExpression(member)
                    if is_exports_expression(&member.object) =>
                {
                    if let Expression::StringLiteral(s) = &member.expression {
                        self.member_name(crate::lit_str(s.value).to_string());
                    } else {
                        self.opaque = true;
                    }
                }
                AssignmentTarget::StaticMemberExpression(member)
                    if member.property.name == "exports"
                        && matches!(&member.object, Expression::Identifier(id) if id.name == "module") =>
                {
                    self.module_exports_value(&it.right);
                }
                _ => {}
            }
        }
        // `a ||= b` runs b only sometimes.
        if it.operator.is_logical() {
            self.undecided(|r| walk::walk_assignment_expression(r, it));
        } else {
            walk::walk_assignment_expression(self, it);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn module_syntax_is_decided_by_the_parse_once_a_keyword_appears() {
        let path = Path::new("/node_modules/dep/index.js");
        assert!(!has_module_syntax(
            path,
            "const a = require(\"b\");\nmodule.exports = a;\n"
        ));
        assert!(!has_module_syntax(
            path,
            "// import nothing\nexports.a = 1;\n"
        ));
        assert!(!has_module_syntax(path, "const s = \"export default\";\n"));
        assert!(has_module_syntax(path, "export const a = 1;\n"));
        assert!(has_module_syntax(path, "import a from \"b\";\n"));
    }

    #[test]
    fn ts_compiled_export_star_helper_becomes_a_reexport() {
        // TypeScript compiles `export * from "./primitives"` to a standalone
        // `__exportStar(require("./primitives"), exports)` call, and tslib to
        // `(0, tslib_1.__exportStar)(require("./primitives"), exports)`. Both
        // must surface as `export * from` or a barrel like @sniptt/guards loses
        // its named exports.
        let src = r#"
"use strict";
Object.defineProperty(exports, "__esModule", { value: true });
var tslib_1 = require("tslib");
__exportStar(require("./guards/primitives"), exports);
(0, tslib_1.__exportStar)(require("./guards/convenience"), exports);
"#;
        let mut resolve = |spec: &str| -> Option<String> {
            Some(format!(
                "/node_modules/@sniptt/guards/build/{}.js",
                spec.trim_start_matches("./")
            ))
        };
        let out = wrap_cjs(
            Path::new("index.js"),
            "/node_modules/@sniptt/guards/build/index.js",
            src,
            &mut resolve,
        )
        .unwrap();
        assert!(
            out.code.contains(
                r#"export * from "/node_modules/@sniptt/guards/build/guards/primitives.js""#
            ),
            "plain __exportStar(require()) must re-export:\n{}",
            out.code
        );
        assert!(
            out.code.contains(
                r#"export * from "/node_modules/@sniptt/guards/build/guards/convenience.js""#
            ),
            "tslib (0, tslib_1.__exportStar)(require()) must re-export:\n{}",
            out.code
        );
    }

    #[test]
    fn required_dep_is_namespace_imported_and_interopped() {
        // A required dep may be genuine ESM (e.g. an aliased polyfill) with no
        // __cjs_exports; the require must go through a namespace import and the
        // interop helper, never `import { __cjs_exports }` (which throws when
        // the dep is ESM).
        let src = r#"
"use strict";
var path = require("path");
module.exports = { join: path.join };
"#;
        let mut resolve = |_spec: &str| -> Option<String> {
            Some("/node_modules/rpnp/polyfills/path.js".to_string())
        };
        let out = wrap_cjs(
            Path::new("m.js"),
            "/node_modules/pkg/m.js",
            src,
            &mut resolve,
        )
        .unwrap();
        assert!(
            out.code
                .contains(r#"import * as __oj_ns_0 from "/node_modules/rpnp/polyfills/path.js""#),
            "require target must be namespace-imported:\n{}",
            out.code
        );
        assert!(
            out.code.contains("function __oj_cjs_interop(ns)")
                && out.code.contains("__oj_cjs_interop(__oj_ns_0)"),
            "require value must pass through the interop helper:\n{}",
            out.code
        );
        assert!(
            !out.code.contains("{ __cjs_exports as"),
            "must not import __cjs_exports by name from a possibly-ESM dep:\n{}",
            out.code
        );
    }

    #[test]
    fn node_env_branch_becomes_single_star_reexport() {
        let src = r#"
'use strict';
if (process.env.NODE_ENV === 'production') {
  module.exports = require('./cjs/react.production.js');
} else {
  module.exports = require('./cjs/react.development.js');
}
"#;
        let mut resolve = |spec: &str| -> Option<String> {
            Some(format!(
                "/node_modules/react{}",
                spec.trim_start_matches('.')
            ))
        };
        let out = wrap_cjs(
            Path::new("index.js"),
            "/node_modules/react/index.js",
            src,
            &mut resolve,
        )
        .unwrap();
        assert!(
            !out.code.contains("production.js"),
            "production branch must be DCE'd:\n{}",
            out.code
        );
        assert!(out
            .code
            .contains(r#"export * from "/node_modules/react/cjs/react.development.js""#));
        assert!(out.imports.iter().all(|i| !i.contains("production")));
    }

    #[test]
    fn detects_named_exports_at_depth_and_wraps_body() {
        let src = r#"
'use strict';
(function () {
  function useState(x) { return [x, function () {}]; }
  exports.useState = useState;
  exports.version = "19.0.0";
  module.exports.Children = {};
})();
"#;
        let mut resolve = |_: &str| None;
        let out = wrap_cjs(Path::new("dev.js"), "/n/react/dev.js", src, &mut resolve).unwrap();
        for expected in [
            "export { __oj_export_0 as useState }",
            "as version }",
            "as Children }",
            "export const __cjs_exports = module.exports;",
            "export default",
        ] {
            assert!(
                out.code.contains(expected),
                "missing {expected:?}:\n{}",
                out.code
            );
        }
    }

    #[test]
    fn requires_become_static_imports_of_wrappers() {
        let src = r#"
var react = require('react');
var scheduler = require('scheduler');
exports.render = function () { return react && scheduler; };
"#;
        let mut resolve = |spec: &str| Some(format!("/node_modules/{spec}/index.js"));
        let out = wrap_cjs(Path::new("x.js"), "/n/x.js", src, &mut resolve).unwrap();
        assert!(out
            .code
            .contains(r#"import * as __oj_ns_0 from "/node_modules/react/index.js""#));
        assert!(out
            .code
            .contains(r#""scheduler": __oj_cjs_interop(__oj_ns_1)"#));
        assert_eq!(out.imports.len(), 2);
    }

    #[test]
    fn fake_esm_default_honors_esmodule_flag() {
        let src = r#"
exports.__esModule = true;
exports.default = function Thing() {};
exports.named = 1;
"#;
        let mut resolve = |_: &str| None;
        let out = wrap_cjs(Path::new("f.js"), "/n/f.js", src, &mut resolve).unwrap();
        assert!(out
            .code
            .contains(r#"__esModule) ? module.exports["default"] : module.exports"#));
        assert!(out.code.contains("as named }"), "{}", out.code);
    }

    #[test]
    fn object_literal_module_exports_yield_named_exports() {
        let src = r#"module.exports = { alpha: 1, "beta": 2, [computed]: 3, gamma() {}, get delta() { return 1; }, "eps-ilon"() {} };"#;
        let mut resolve = |_: &str| None;
        let out = wrap_cjs(Path::new("o.js"), "/n/o.js", src, &mut resolve).unwrap();
        assert!(out.code.contains("as alpha }"), "{}", out.code);
        assert!(out.code.contains("as beta }"), "{}", out.code);
        assert!(!out.code.contains("computed }"), "computed keys skipped");
        // Methods and accessors name exports too (oxc 0.162 parses them as
        // `MethodProperty`, apart from the values).
        assert!(out.code.contains("as gamma }"), "{}", out.code);
        assert!(out.code.contains("as delta }"), "{}", out.code);
        assert!(!out.code.contains("eps-ilon }"), "a key that is no identifier is skipped: {}", out.code);
    }

    #[test]
    fn dynamic_require_warns_loud_instead_of_breaking() {
        let src = r#"var x = require(someVar); exports.x = x;"#;
        let mut resolve = |_: &str| None;
        let out = wrap_cjs(Path::new("d.js"), "/n/d.js", src, &mut resolve).unwrap();
        assert!(out.code.contains("dynamic require"), "{}", out.code);
    }

    #[test]
    fn esm_deps_bypass_the_cjs_wrapper() {
        let src = r#"export const x = 1;"#;
        let mut resolve = |_: &str| None;
        let out = compile_dep(Path::new("m.js"), "/n/m.js", src, &mut resolve, None, None).unwrap();
        assert!(out.code.contains("export const x = 1"));
        assert!(!out.code.contains("__cjs_exports"));
    }

    #[test]
    fn has_module_syntax_detects_only_statement_import_export() {
        let p = Path::new("x.js");
        assert!(has_module_syntax_pub(p, "import x from 'y';"));
        assert!(has_module_syntax_pub(p, "export const a = 1;"));
        assert!(has_module_syntax_pub(p, "export { a } from './m';"));
        assert!(has_module_syntax_pub(p, "export * from './m';"));
        assert!(has_module_syntax_pub(p, "export default 1;"));
        assert!(!has_module_syntax_pub(p, "module.exports = { a: 1 };"));
        assert!(is_commonjs_source("module.exports = { a: 1 };"));
        assert!(!is_commonjs_source("export const a = 1;"));
        // An ES module that only parses as JSX is not CommonJS.
        let jsx = "import React from 'react';\nexport const A = () => <p />;\n";
        assert!(!has_module_syntax_pub(p, jsx) && !is_commonjs_source(jsx));
        // Sloppy-mode CommonJS that is fatal to a module parse (`await` as
        // an identifier) is judged by a script parse.
        for sloppy in [
            "module.exports = await;\n",
            "var await = 1;\nmodule.exports = await;\n",
        ] {
            let allocator = Allocator::default();
            assert!(
                Parser::new(&allocator, sloppy, SourceType::mjs())
                    .parse()
                    .fatal_error,
                "{sloppy}"
            );
            assert!(is_commonjs_source(sloppy), "{sloppy}");
        }
        // A script parse recovers from `export`: such a file is no CommonJS.
        assert!(!is_commonjs_source(
            "var await = 1;\nexport const a = await;\n"
        ));
        assert!(!has_module_syntax_pub(p, "const x = require('y');"));
        assert!(!has_module_syntax_pub(p, "const p = import('y');"));
    }

    #[test]
    fn is_valid_export_name_filters_reserved_and_internal() {
        for ok in ["foo", "_bar", "$x", "a1_$", "React"] {
            assert!(is_valid_export_name(ok), "{ok} should be valid");
        }
        for bad in [
            "default",
            "__cjs_exports",
            "__oj_glob_0",
            "1foo",
            "foo-bar",
            "",
            "a.b",
        ] {
            assert!(!is_valid_export_name(bad), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn unresolved_require_is_omitted_and_guarded_at_runtime() {
        let src =
            r#"var missing = require('./gone'); exports.use = function () { return missing; };"#;
        let mut resolve = |_: &str| None;
        let out = wrap_cjs(Path::new("u.js"), "/n/u.js", src, &mut resolve).unwrap();
        assert!(
            !out.code.contains("__oj_dep_0"),
            "unresolved dep must not import: {}",
            out.code
        );
        assert!(
            out.imports.is_empty(),
            "unresolved dep is not an edge: {:?}",
            out.imports
        );
        assert!(
            out.code.contains("unresolved require("),
            "runtime guard present: {}",
            out.code
        );
    }

    #[test]
    fn duplicate_requires_dedupe_to_one_import() {
        let src = r#"var a = require('dep'); var b = require('dep'); exports.x = function () { return a || b; };"#;
        let mut resolve = |spec: &str| Some(format!("/node_modules/{spec}/index.js"));
        let out = wrap_cjs(Path::new("d.js"), "/n/d.js", src, &mut resolve).unwrap();
        assert_eq!(out.imports, vec!["/node_modules/dep/index.js".to_string()]);
        assert!(out.code.contains("__oj_ns_0"));
        assert!(
            !out.code.contains("__oj_ns_1"),
            "second require must dedupe: {}",
            out.code
        );
    }

    #[test]
    fn invalid_identifier_export_keys_are_dropped() {
        let src = r#"module.exports = { good: 1, "bad-name": 2, "with space": 3 };"#;
        let mut resolve = |_: &str| None;
        let out = wrap_cjs(Path::new("k.js"), "/n/k.js", src, &mut resolve).unwrap();
        assert!(
            out.code.contains("as good }"),
            "valid key exported: {}",
            out.code
        );
        assert!(
            !out.code.contains("as bad-name"),
            "hyphenated key not exported: {}",
            out.code
        );
        assert!(
            !out.code.contains("as with space"),
            "spaced key not exported: {}",
            out.code
        );
        assert!(
            !out.code.contains("__oj_export_1"),
            "only the valid key exported: {}",
            out.code
        );
        assert!(out.code.contains("export default"), "{}", out.code);
    }

    #[test]
    fn wrapper_injects_filename_and_dirname_from_url() {
        let src = r#"exports.here = __dirname; exports.file = __filename;"#;
        let mut resolve = |_: &str| None;
        let out = wrap_cjs(
            Path::new("x.js"),
            "/node_modules/pkg/sub/x.js",
            src,
            &mut resolve,
        )
        .unwrap();
        assert!(
            out.code
                .contains(r#"const __filename = "/node_modules/pkg/sub/x.js""#),
            "{}",
            out.code
        );
        assert!(
            out.code
                .contains(r#"const __dirname = "/node_modules/pkg/sub""#),
            "{}",
            out.code
        );
    }

    #[test]
    fn export_names_fold_node_env_and_follow_reexports() {
        let entry = "if (process.env.NODE_ENV === `production`) {\n  module.exports = require('./a.prod.js');\n} else {\n  module.exports = require('./a.dev.js');\n}\n";
        let read = cjs_export_names(entry, "production").unwrap();
        assert_eq!(read.reexports, ["./a.prod.js"]);
        assert!(read.names.is_empty());

        let dev = "'production' !== process.env.NODE_ENV && (function () {\n  exports.a = 1;\n  Object.defineProperty(exports, 'b', { enumerable: true, get: function () { return 2; } });\n  __exportStar(require('./c'), exports);\n})();\n";
        let read = cjs_export_names(dev, "development").unwrap();
        assert_eq!(read.names, ["a", "b"]);
        assert_eq!(read.reexports, ["./c"]);
        assert!(cjs_export_names(dev, "production")
            .unwrap()
            .names
            .is_empty());
    }

    /// Shapes whose `require` keys a static read would get wrong: missing
    /// names (copy loops, Object.assign) or names `require` does not have.
    #[test]
    fn export_names_decline_what_only_running_shows() {
        let declined = [
            // A Babel `export *` copy loop.
            "var _x = require('./x');\nObject.keys(_x).forEach(function (k) { Object.defineProperty(exports, k, { enumerable: true, get: function () { return _x[k]; } }); });\nexports.own = 1;\n",
            "module.exports = require('./a');\nObject.assign(module.exports, { extra: 1 });\n",
            "Object.defineProperties(exports, { a: { enumerable: true, value: 1 } });\n",
            "Object.defineProperty(exports, 'hidden', { value: 1 });\n",
            "Object.defineProperty(exports, '__esModule', { value: true });\nexports.default = { a: 1, b: 2 };\nexports.helper = 1;\n",
            "exports.stale = 1;\nmodule.exports = { fresh: 1 };\n",
            "module.exports = { a: 1 };\nmodule.exports = { b: 1 };\n",
            "if (typeof window !== 'undefined') module.exports = require('./browser');\nelse module.exports = require('./node');\n",
            "exports.a = 1;\nexports.b = 2;\ndelete exports.b;\n",
            "var k = 'a';\nexports[k] = 1;\n",
            // Names a branch only sometimes adds.
            "if (typeof window !== 'undefined') exports.browserOnly = 1;\nexports.always = 1;\n",
            "exports.a = 1;\nhasFeature() && Object.defineProperty(exports, 'b', { enumerable: true, value: 2 });\n",
            "exports.a = typeof Symbol === 'function' ? (exports.b = 1) : 0;\n",
            "try { exports.t = require('optional'); } catch (e) {}\nexports.a = 1;\n",
            "switch (typeof window) { case 'undefined': exports.s = 1; break; default: exports.c = 1; }\n",
            "for (var i = 0; i < n; i++) { exports.loop = 1; }\n",
            "while (more()) { exports.w = 1; }\n",
            "g.x ||= (exports.la = 1);\n",
            "cb?.(exports.oc = 1);\n",
            // A return can skip what follows it.
            "if (typeof window === 'undefined') return;\nexports.browserOnly = 1;\n",
            "(function () {\n  if (typeof window === 'undefined') return;\n  exports.b = 1;\n})();\n",
            // A function that is defined, not run where it stands.
            "function init() { exports.late = 1; }\nif (typeof window !== 'undefined') init();\nexports.a = 1;\n",
        ];
        for source in declined {
            assert_eq!(cjs_export_names(source, "development"), None, "{source}");
        }
        // Folded to production, the early return runs before `devOnly`.
        let dev_only = "if (process.env.NODE_ENV === 'production') return;\nexports.devOnly = 1;\n";
        assert_eq!(cjs_export_names(dev_only, "production"), None);
    }

    /// What the stricter rules still read: a branch re-setting a name set
    /// regardless (TypeScript's `exports.a = void 0`), returns in nested
    /// helpers, and IIFEs however they are called.
    #[test]
    fn export_names_read_names_set_regardless_of_branches() {
        let read = |source: &str| cjs_export_names(source, "development").map(|r| r.names);
        assert_eq!(
            read("exports.a = void 0;\nif (typeof x === 'function') { exports.a = x; } else { exports.a = y; }\n"),
            Some(vec!["a".to_string()])
        );
        assert_eq!(
            read("(function () {\n  function helper() { return 1; }\n  exports.a = helper;\n}).call(this);\n!(() => { exports.b = () => { return 2; }; })();\n"),
            Some(vec!["a".to_string(), "b".to_string()])
        );
    }
}
