// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Vite's build import analysis, as Vite 8 runs it on rolldown: every static
//! `import()` is wrapped in `__vitePreload(() => import(...), __VITE_PRELOAD__)`
//! and imports the helper from `\0vite/preload-helper.js` (rolldown's native
//! `builtin:vite-build-import-analysis`, ported from rolldown 1.2.15), the
//! `__VITE_IS_MODERN__` flag is set in renderChunk, and once the chunks are
//! written each marker becomes the chunk's preload list (`vite:build-import-
//! analysis`'s generateBundle). The helper and the modulepreload polyfill are
//! the exact texts Vite builds them from (`vite_preload/`), so the minified
//! chunks match Vite's byte for byte.

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use arcstr::ArcStr;

use super::built_url::DepUrl;
use oxc_allocator::{Allocator, CloneIn as _, GetAllocator, TakeIn as _};
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, BindingIdentifier, BindingPattern, BindingProperty, Expression,
    FormalParameterKind, FormalParameters, FunctionBody, IdentifierName, ImportDeclaration,
    ImportDeclarationSpecifier, ImportOrExportKind, ModuleExportName, ObjectPattern, Program,
    PropertyKey, Statement, StaticMemberExpression, StringLiteral, VariableDeclaration,
    VariableDeclarationKind, VariableDeclarator,
};
use oxc_ast::builder::{AstBuilder, GetAstBuilder};
use oxc_ast_visit::{walk_js_mut, VisitJsMut};
use oxc_span::SPAN;
use oxc_syntax::scope::{ScopeFlags, ScopeId};
use rolldown_common::side_effects::HookSideEffects;
use rolldown_ecmascript_utils::{
    BindingIdentifierFactoryExt as _, BindingPatternExt as _, ExpressionFactoryExt as _,
};
use rolldown_plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookRenderChunkArgs, HookRenderChunkOutput,
    HookRenderChunkReturn, HookResolveIdArgs, HookResolveIdOutput, HookResolveIdReturn,
    HookTransformAstArgs, HookTransformAstReturn, HookTransformOutputMap, HookUsage, Plugin,
    PluginContext, SharedLoadPluginContext,
};

/// rolldown's `module-preload-polyfill.js`, which Vite 8 builds pages with.
pub(super) const MODULEPRELOAD_POLYFILL_JS: &str =
    include_str!("vite_preload/module-preload-polyfill.js");

const DETECT_SCRIPT_REL: &str = include_str!("vite_preload/detect-script-rel.js");
const PRELOAD: &str = include_str!("vite_preload/preload.js");
const IS_CSS_PRELOAD_URL: &str = include_str!("vite_preload/is-css-preload-url.js");
const PRELOAD_ONCE: &str = include_str!("vite_preload/preload-once.js");

const PRELOAD_HELPER_ID: &str = "\0vite/preload-helper.js";
pub(crate) const PRELOAD_METHOD: &str = "__vitePreload";
const PRELOAD_MARKER: &str = "__VITE_PRELOAD__";
const IS_MODERN_FLAG: &str = "__VITE_IS_MODERN__";

/// Vite's getPreloadCode: the `\0vite/preload-helper.js` module. With the
/// polyfill on, `scriptRel` is `'modulepreload'`; deps resolve against the
/// importer under a relative base and under `experimental.renderBuiltUrl`
/// (`relative_base`: the deps might be relative to the chunk), else
/// against `base`.
pub(crate) fn preload_code(base: &str, polyfill: bool, relative_base: bool) -> String {
    let script_rel = if polyfill {
        "'modulepreload'".to_string()
    } else {
        format!("/* @__PURE__ */ ({DETECT_SCRIPT_REL})()")
    };
    let assets_url = if relative_base {
        "function(dep, importerUrl) { return new URL(dep, importerUrl).href }".to_string()
    } else {
        format!(
            "function(dep) {{ return {}+dep }}",
            serde_json::Value::String(base.to_string())
        )
    };
    format!(
        "const scriptRel = {script_rel};const assetsURL = {assets_url};const seen = {{}};const failedCssLinks = {{}};const isCssPreloadUrl = {IS_CSS_PRELOAD_URL};const preloadOnce = {PRELOAD_ONCE};export const {PRELOAD_METHOD} = {PRELOAD}"
    )
}

/// The client build's import analysis: the helper module, the `import()`
/// rewrite and the modern flag.
#[derive(Debug)]
pub(crate) struct BuildImportAnalysisPlugin {
    pub preload_code: ArcStr,
    /// Whether each preload call passes `import.meta.url` for the helper
    /// to resolve the deps against: under a relative base, and under
    /// `experimental.renderBuiltUrl` (Vite: `renderBuiltUrl || isRelativeBase`).
    pub is_relative_base: bool,
    /// The build's plugin host, when it has one. A host that hosts a
    /// renderChunk (a plugin's own, esbuild's minify) sets the modern flag
    /// itself, where Vite's build import analysis does: after the app's
    /// plugins' renderChunk (a plugin hashing the chunk there sees the flag
    /// unset, as under Vite) and before esbuild's; this plugin sets it
    /// otherwise.
    pub host: Option<Arc<oj_server::plugins::PluginHost>>,
    pub host_renders: tokio::sync::OnceCell<bool>,
}

impl Plugin for BuildImportAnalysisPlugin {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:build-import-analysis")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load | HookUsage::TransformAst | HookUsage::RenderChunk
    }

    async fn resolve_id(
        &self,
        _ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        Ok(
            (args.specifier == PRELOAD_HELPER_ID).then(|| HookResolveIdOutput {
                id: args.specifier.into(),
                ..Default::default()
            }),
        )
    }

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        // With an empty map, as Vite's helper comes: a chunk's map names the
        // app's code, not the helper's.
        Ok((args.id == PRELOAD_HELPER_ID).then(|| HookLoadOutput {
            code: self.preload_code.clone(),
            side_effects: Some(HookSideEffects::False),
            map: crate::build::vite_asset_map(),
            ..Default::default()
        }))
    }

    async fn transform_ast(
        &self,
        ctx: &PluginContext,
        args: HookTransformAstArgs<'_>,
    ) -> HookTransformAstReturn {
        let mut ast = args.ast;
        let is_modern = ctx.options().format.is_esm();
        // The program alone changes: its source and allocator stay, which is
        // what the accessor asks of its caller.
        unsafe { ast.program_cell_mut() }.with_mut(|fields| {
            let mut visitor = ImportAnalysisVisitor {
                ast_builder: AstBuilder::new(fields.allocator),
                scope_stack: Vec::new(),
                has_inserted_helper: false,
                need_prepend_helper: false,
                is_relative_base: self.is_relative_base,
                is_modern,
                marker_module_id: args.stable_id,
                marker_index: 0,
            };
            visitor.visit_program(fields.program);
        });
        Ok(ast)
    }

    /// The modern flag set, as Vite's build import analysis sets it in its
    /// renderChunk: `true` under es output, padded to the flag's length so
    /// the chunk's mappings hold, and `map: null`, which adds nothing to the
    /// chunk's sourcemap chain (importAnalysisBuild.ts, `isModernWithPadding`).
    async fn render_chunk(
        &self,
        _ctx: &PluginContext,
        args: &HookRenderChunkArgs<'_>,
    ) -> HookRenderChunkReturn {
        if !args.code.contains(IS_MODERN_FLAG) {
            return Ok(None);
        }
        if let Some(host) = &self.host {
            let hosted = self
                .host_renders
                .get_or_init(|| async { host.has_render_chunk().await })
                .await;
            if *hosted {
                return Ok(None);
            }
        }
        let modern = if args.options.format.is_esm() {
            "true"
        } else {
            "false"
        };
        let padded = format!(
            "{modern}{}",
            " ".repeat(IS_MODERN_FLAG.len() - modern.len())
        );
        Ok(Some(HookRenderChunkOutput {
            code: args.code.replace(IS_MODERN_FLAG, &padded),
            map: HookTransformOutputMap::Null,
        }))
    }
}

struct ImportAnalysisVisitor<'a, 's> {
    ast_builder: AstBuilder<'a>,
    scope_stack: Vec<ScopeFlags>,
    has_inserted_helper: bool,
    need_prepend_helper: bool,
    is_relative_base: bool,
    is_modern: bool,
    /// The module's stable id and a counter: each preload call's marker is
    /// `__VITE_PRELOAD__` plus the xxhash of `<stable id>_<index:08x>` (32
    /// hex digits), as rolldown's vite-build-import-analysis writes it, so
    /// the markers stay distinct through esbuild's minify, whose name
    /// alphabet reads the chunk's character frequencies (the digits included).
    marker_module_id: &'s str,
    marker_index: usize,
}

impl<'a, 's> GetAstBuilder<'a> for ImportAnalysisVisitor<'a, 's> {
    type Builder = AstBuilder<'a>;

    fn builder(&self) -> &AstBuilder<'a> {
        &self.ast_builder
    }
}

impl<'a, 's> GetAllocator<'a> for ImportAnalysisVisitor<'a, 's> {
    fn allocator(&self) -> &'a Allocator {
        self.ast_builder.allocator()
    }
}

impl<'a, 's> VisitJsMut<'a> for ImportAnalysisVisitor<'a, 's> {
    fn visit_program(&mut self, it: &mut Program<'a>) {
        walk_js_mut::walk_program(self, it);
        if self.need_prepend_helper && !self.has_inserted_helper {
            it.body.push(Statement::new_import_declaration(
                SPAN,
                Some(oxc_allocator::Vec::from_value_in(
                    ImportDeclarationSpecifier::new_import_specifier(
                        SPAN,
                        ModuleExportName::new_identifier_name(SPAN, PRELOAD_METHOD, self),
                        BindingIdentifier::new_id(SPAN, PRELOAD_METHOD, self),
                        ImportOrExportKind::Value,
                        self,
                    ),
                    self,
                )),
                StringLiteral::new(SPAN, PRELOAD_HELPER_ID, None, self),
                None,
                None,
                ImportOrExportKind::Value,
                self,
            ));
        }
    }

    fn visit_expression(&mut self, expr: &mut Expression<'a>) {
        let rewritten = match expr {
            Expression::CallExpression(_) => self.rewrite_call_expr(expr),
            Expression::StaticMemberExpression(member) => self.rewrite_member_expr(member),
            _ => self.rewrite_import_expr(expr),
        };
        if rewritten {
            self.need_prepend_helper = true;
            return;
        }
        walk_js_mut::walk_expression(self, expr);
    }

    fn visit_import_declaration(&mut self, it: &mut ImportDeclaration<'a>) {
        it.with_clause.take();
    }

    /// `const {foo} = await import('foo')` becomes
    /// `const {foo} = await __vitePreload(async () => { const {foo} = await import('foo'); return {foo} }, ...)`.
    fn visit_variable_declaration(&mut self, decl: &mut VariableDeclaration<'a>) {
        for decl in &mut decl.declarations {
            let awaits_import = matches!(
                &decl.init,
                Some(Expression::AwaitExpression(expr)) if is_static_import(&expr.argument)
            );
            match &decl.id {
                BindingPattern::ObjectPattern(object_pat) if awaits_import => {
                    let object_pat = object_pat.clone_in(self.ast_builder.allocator());
                    decl.init = Some(Expression::new_await_expression(
                        SPAN,
                        self.preload_destructured(object_pat, decl.init.take().unwrap()),
                        self,
                    ));
                    self.need_prepend_helper = true;
                }
                _ => walk_js_mut::walk_variable_declarator(self, decl),
            }
        }
    }

    fn visit_variable_declarator(&mut self, it: &mut VariableDeclarator<'a>) {
        if self.is_top_level() {
            if let BindingPattern::BindingIdentifier(id) = &it.id {
                self.has_inserted_helper = id.name == PRELOAD_METHOD;
            }
        }
        walk_js_mut::walk_variable_declarator(self, it);
    }

    fn enter_scope(&mut self, flags: ScopeFlags, _scope_id: &std::cell::Cell<Option<ScopeId>>) {
        self.scope_stack.push(flags);
    }

    fn leave_scope(&mut self) {
        self.scope_stack.pop();
    }
}

/// Only static urls are preloaded: `import('foo')` or `` import(`foo`) ``.
fn is_static_import(expr: &Expression<'_>) -> bool {
    matches!(
        expr,
        Expression::ImportExpression(import)
            if matches!(import.source, Expression::StringLiteral(_) | Expression::TemplateLiteral(_))
    )
}

impl<'a, 's> ImportAnalysisVisitor<'a, 's> {
    fn is_top_level(&self) -> bool {
        self.scope_stack
            .last()
            .is_some_and(|flags| flags.contains(ScopeFlags::Top))
    }

    /// `(await import('foo')).foo`
    fn rewrite_member_expr(&mut self, member_expr: &mut StaticMemberExpression<'a>) -> bool {
        let mut await_expr = &mut member_expr.object;
        while let Expression::ParenthesizedExpression(paren) = await_expr {
            await_expr = &mut paren.expression;
        }
        if !matches!(await_expr, Expression::AwaitExpression(expr) if is_static_import(&expr.argument))
        {
            return false;
        }
        let (key, value) = match member_expr.property.name.as_str() {
            key @ "default" => (key, "__vite_default__"),
            name => (name, name),
        };
        *await_expr = Expression::new_await_expression(
            SPAN,
            self.preload_destructured(
                ObjectPattern::boxed(
                    SPAN,
                    [BindingProperty::new(
                        SPAN,
                        PropertyKey::new_static_identifier(SPAN, key, self),
                        BindingPattern::new_binding_identifier(SPAN, value, self),
                        true,
                        self,
                    )],
                    None,
                    self,
                ),
                await_expr.take_in(self),
            ),
            self,
        );
        true
    }

    /// `import('foo').then(...)`: a destructuring callback preloads the
    /// import alone; any other wraps the whole `.then` chain.
    fn rewrite_call_expr(&mut self, expr: &mut Expression<'a>) -> bool {
        let Expression::CallExpression(call_expr) = expr else {
            return false;
        };
        let Expression::StaticMemberExpression(ref callee) = call_expr.callee else {
            return false;
        };
        if callee.property.name != "then" || !is_static_import(&callee.object) {
            return false;
        }
        let destructuring = call_expr.arguments.first().and_then(|arg| {
            let params = match arg {
                Argument::ArrowFunctionExpression(func) => &func.params,
                Argument::FunctionExpression(func) => &func.params,
                _ => return None,
            };
            match &params.items.first()?.pattern {
                BindingPattern::ObjectPattern(object_pat) => {
                    Some(object_pat.clone_in(self.ast_builder.allocator()))
                }
                _ => None,
            }
        });
        if let Some(object_pat) = destructuring {
            let Expression::StaticMemberExpression(callee) = &mut call_expr.callee else {
                unreachable!();
            };
            callee.object = self.preload_destructured(
                object_pat,
                Expression::new_await_expression(SPAN, callee.object.take_in(self), self),
            );
            walk_js_mut::walk_arguments(self, &mut call_expr.arguments);
            return true;
        }
        walk_js_mut::walk_arguments(self, &mut call_expr.arguments);
        let import_then = expr.take_in(self);
        *expr = self.preload_call(Argument::from(Expression::new_arrow_returning(
            import_then,
            self,
        )));
        true
    }

    /// `import('foo')`
    fn rewrite_import_expr(&mut self, expr: &mut Expression<'a>) -> bool {
        if !is_static_import(expr) {
            return false;
        }
        *expr = self.preload_call(Argument::from(Expression::new_arrow_returning(
            expr.take_in(self),
            self,
        )));
        true
    }

    fn preload_destructured(
        &mut self,
        object_pat: oxc_allocator::Box<'a, ObjectPattern<'a>>,
        await_expr: Expression<'a>,
    ) -> Expression<'a> {
        self.preload_call(Argument::new_arrow_function_expression(
            SPAN,
            true,
            None,
            FormalParameters::boxed(SPAN, FormalParameterKind::Signature, [], None, self),
            None,
            ArrowFunctionBody::FunctionBody(FunctionBody::boxed(
                SPAN,
                [],
                {
                    let mut statements = oxc_allocator::Vec::with_capacity_in(2, self);
                    statements.push(Statement::new_variable_declaration(
                        SPAN,
                        VariableDeclarationKind::Const,
                        [VariableDeclarator::new(
                            SPAN,
                            BindingPattern::ObjectPattern(
                                object_pat.clone_in(self.ast_builder.allocator()),
                            ),
                            None,
                            Some(await_expr),
                            false,
                            self,
                        )],
                        false,
                        self,
                    ));
                    statements.push(Statement::new_return_statement(
                        SPAN,
                        Some(BindingPattern::ObjectPattern(object_pat).into_expression(self)),
                        self,
                    ));
                    statements
                },
                self,
            )),
            self,
        ))
    }

    /// `__vitePreload(factory, __VITE_PRELOAD__[, import.meta.url])`: the
    /// importer's url rides along under a relative base.
    fn preload_call(&mut self, argument: Argument<'a>) -> Expression<'a> {
        let mut items = oxc_allocator::Vec::with_capacity_in(3, self);
        items.push(argument);
        items.push(Argument::from(if self.is_modern {
            let seed = format!("{}_{:08x}", self.marker_module_id, self.marker_index);
            self.marker_index += 1;
            let marker = format!(
                "{PRELOAD_MARKER}{:0>32}",
                rolldown_utils::xxhash::xxhash_with_base(seed.as_bytes(), 16)
            );
            let marker = self.ast_builder.allocator().alloc_str(&marker);
            Expression::new_identifier(SPAN, marker, self)
        } else {
            Expression::new_void_0(SPAN, self)
        }));
        if self.is_relative_base {
            items.push(Argument::new_static_member_expression(
                SPAN,
                Expression::new_import_meta(SPAN, self),
                IdentifierName::new(SPAN, "url", self),
                false,
                self,
            ));
        }
        Expression::new_call_expression(
            SPAN,
            Expression::new_identifier(SPAN, PRELOAD_METHOD, self),
            None,
            items,
            false,
            self,
        )
    }
}

/// What a chunk contributes to a preload list (Vite's collectPreloadDependencies).
pub(crate) struct Dependency<'d> {
    pub js: Option<&'d str>,
    pub imports: &'d [String],
    pub css: &'d [&'d str],
}

/// Vite's collectPreloadDependencies: the chunk, then what it imports
/// (depth-first), then its stylesheet, each once, never the importer.
fn collect_preload_dependencies<'d, 'v>(
    file: &'v str,
    owner: &'v str,
    dependency: &dyn Fn(&str) -> Option<Dependency<'d>>,
) -> Vec<&'d str>
where
    'd: 'v,
{
    fn visit<'d: 'v, 'v>(
        file: &'v str,
        dependency: &dyn Fn(&str) -> Option<Dependency<'d>>,
        visited: &mut std::collections::HashSet<&'v str>,
        out: &mut Vec<&'d str>,
    ) {
        let Some(dep) = dependency(file) else { return };
        if !visited.insert(file) {
            return;
        }
        if let Some(js) = dep.js {
            out.push(js);
        }
        for import in dep.imports {
            visit(import, dependency, visited, out);
        }
        for css in dep.css {
            out.push(css);
        }
    }
    let mut visited = std::collections::HashSet::from([owner]);
    let mut out = Vec::new();
    visit(file, dependency, &mut visited, &mut out);
    out
}

/// A dynamic `import()` in a finished chunk: where its specifier ends and its
/// static url (es-module-lexer's `e` and `n`).
struct DynamicImport {
    specifier_end: usize,
    /// The `import(...)` expression itself.
    expr: (usize, usize),
    url: Option<String>,
}

fn dynamic_imports(code: &str) -> Option<Vec<DynamicImport>> {
    use oxc_ast_visit::Visit;
    struct Collect(Vec<DynamicImport>);
    impl<'a> Visit<'a> for Collect {
        fn visit_import_expression(&mut self, it: &oxc_ast::ast::ImportExpression<'a>) {
            let url = match &it.source {
                Expression::StringLiteral(s) => s.value.as_str().map(str::to_string),
                Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
                    .quasis
                    .first()
                    .and_then(|q| q.value.cooked.and_then(|c| c.as_str()).map(str::to_string)),
                _ => None,
            };
            let span = oxc_span::GetSpan::span(&it.source);
            self.0.push(DynamicImport {
                specifier_end: span.end as usize,
                expr: (it.span.start as usize, it.span.end as usize),
                url,
            });
            oxc_ast_visit::walk::walk_import_expression(self, it);
        }
    }
    let allocator = Allocator::default();
    let parsed = oxc_parser::Parser::new(&allocator, code, oxc_span::SourceType::mjs()).parse();
    if parsed.fatal_error {
        return None;
    }
    let mut collect = Collect(Vec::new());
    collect.visit_program(&parsed.program);
    collect.0.sort_by_key(|i| i.specifier_end);
    Some(collect.0)
}

/// The length of the marker at `at`: `__VITE_PRELOAD__` and the hash the
/// transform gave it (see `preload_call`), 32 hex digits at most.
fn marker_len(code: &str, at: usize) -> usize {
    let tail = &code[at + PRELOAD_MARKER.len()..];
    let hash = tail
        .bytes()
        .take(32)
        .take_while(|b| b.is_ascii_hexdigit())
        .count();
    PRELOAD_MARKER.len() + hash
}

fn find_marker(code: &str, from: usize) -> Option<usize> {
    code.get(from..)?.find(PRELOAD_MARKER).map(|i| from + i)
}

/// Vite's matchImportsToPreloadMarkers: each import's marker is the first
/// one after its specifier that no later-opened import claimed.
fn match_markers(code: &str, imports: &[DynamicImport]) -> Vec<Option<usize>> {
    let mut out = vec![None; imports.len()];
    if imports.is_empty() {
        return out;
    }
    let mut open: Vec<usize> = Vec::new();
    let mut next = 0;
    let mut pos = find_marker(code, imports[0].specifier_end);
    while let Some(marker) = pos {
        while next < imports.len() && imports[next].specifier_end <= marker {
            open.push(next);
            next += 1;
        }
        if let Some(i) = open.pop() {
            out[i] = Some(marker);
        }
        pos = find_marker(code, marker + marker_len(code, marker));
    }
    if imports.len() == 1 && out[0].is_none() {
        out[0] = find_marker(code, 0);
    }
    out
}

/// `path.posix.join`'s normalization: `.` dropped, `..` popping a segment.
fn normalize_posix(path: &Path) -> String {
    let mut out: Vec<&str> = Vec::new();
    let path = path.to_string_lossy();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|p| *p != "..") {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            p => out.push(p),
        }
    }
    out.join("/")
}

/// An edit to the finished chunk: `[start, end)` replaced by `with`.
struct Edit {
    start: usize,
    end: usize,
    with: String,
}

/// A chunk with its markers filled: the code, the `__vite__mapDeps` table line
/// it needs (if any), and each edit as `(start, end, replacement length)` in
/// the original code, for its sourcemap.
pub(crate) struct FilledChunk {
    pub code: String,
    pub table: Option<String>,
    pub spans: Vec<(usize, usize, usize)>,
}

/// The written chunk `code` with its markers filled as Vite's generateBundle
/// fills them; None when the chunk has no marker. `dep_url` writes a
/// dependency's entry for the `__vite__mapDeps` table (see
/// [`BuiltUrls::preload_dep`](super::built_url::BuiltUrls::preload_dep)).
pub(crate) fn fill_preload_markers<'d>(
    code: &str,
    file: &str,
    dep_url: &dyn Fn(&str) -> DepUrl,
    module_preload: bool,
    dependency: &dyn Fn(&str) -> Option<Dependency<'d>>,
) -> Option<FilledChunk> {
    if !code.contains(PRELOAD_MARKER) {
        return None;
    }
    let imports = dynamic_imports(code).unwrap_or_default();
    let markers = match_markers(code, &imports);
    let mut file_deps: Vec<DepUrl> = Vec::new();
    let mut edits: Vec<Edit> = Vec::new();
    let mut rewrote: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let dir = Path::new(file).parent().unwrap_or(Path::new(""));
    for (import, marker) in imports.iter().zip(&markers) {
        // A pure CSS chunk generateBundle dropped answers with its sheets
        // alone (no `js`): the import of it becomes `Promise.resolve({})`,
        // as Vite's build import analysis rewrites it, and its sheets are
        // preloaded even when they are the only dependency.
        let mut removed_pure = false;
        let deps: Vec<String> = match &import.url {
            Some(url) => {
                // Vite: `path.posix.join(dirname(chunk.fileName), cleanUrl(url))`:
                // a string join, so a root-led url stays under the chunk's
                // directory, and the query goes.
                let clean = url.split(['?', '#']).next().unwrap_or(url);
                let normalized =
                    normalize_posix(Path::new(&format!("{}/{clean}", dir.to_string_lossy())));
                removed_pure = dependency(&normalized).is_some_and(|d| d.js.is_none());
                let mut seen = std::collections::HashSet::new();
                collect_preload_dependencies(&normalized, file, dependency)
                    .into_iter()
                    .filter(|d| seen.insert(*d))
                    .map(str::to_string)
                    .collect()
            }
            None => Vec::new(),
        };
        if removed_pure {
            // Vite's renderChunk writes it as is (`s.update(expStart, expEnd,
            // "Promise.resolve({})")`, its map following); only its
            // generateBundle fallback, for an import renderChunk did not
            // rewrite, pads it to the import's length.
            let (start, end) = import.expr;
            edits.push(Edit {
                start,
                end,
                with: "Promise.resolve({})".to_string(),
            });
        }
        let Some(marker) = *marker else { continue };
        let deps: Vec<String> = if deps.len() > 1 || (removed_pure && !deps.is_empty()) {
            if module_preload {
                deps
            } else {
                deps.into_iter().filter(|d| d.ends_with(".css")).collect()
            }
        } else {
            Vec::new()
        };
        let rendered: Vec<String> = deps
            .into_iter()
            .map(|d| {
                let url = dep_url(&d);
                match file_deps.iter().position(|x| x.url == url.url) {
                    Some(i) => i,
                    None => {
                        file_deps.push(url);
                        file_deps.len() - 1
                    }
                }
                .to_string()
            })
            .collect();
        edits.push(Edit {
            start: marker,
            end: marker + marker_len(code, marker),
            with: if rendered.is_empty() {
                "[]".to_string()
            } else {
                format!("__vite__mapDeps([{}])", rendered.join(","))
            },
        });
        rewrote.insert(marker);
    }
    let mut pos = find_marker(code, 0);
    while let Some(marker) = pos {
        if !rewrote.contains(&marker) {
            edits.push(Edit {
                start: marker,
                end: marker + marker_len(code, marker),
                with: "void 0".to_string(),
            });
        }
        pos = find_marker(code, marker + marker_len(code, marker));
    }
    edits.sort_by_key(|e| e.start);
    let mut out = String::with_capacity(code.len() + 64);
    let mut last = 0;
    let mut spans = Vec::with_capacity(edits.len());
    for e in &edits {
        out.push_str(&code[last..e.start]);
        spans.push((e.start, e.end, e.with.len()));
        out.push_str(&e.with);
        last = e.end;
    }
    out.push_str(&code[last..]);
    let map_deps = (!file_deps.is_empty()).then(|| {
        // A runtime expression stands as is, a URL quoted (Vite:
        // `fileDep.runtime ? fileDep.url : JSON.stringify(fileDep.url)`).
        let list: Vec<String> = file_deps
            .iter()
            .map(|d| {
                if d.runtime {
                    d.url.clone()
                } else {
                    serde_json::Value::String(d.url.clone()).to_string()
                }
            })
            .collect();
        format!(
            "const __vite__mapDeps=(i,m=__vite__mapDeps,d=(m.f||(m.f=[{}])))=>i.map(i=>d[i]);\n",
            list.join(",")
        )
    });
    Some(FilledChunk {
        code: out,
        table: map_deps,
        spans,
    })
}

/// The chunk's sourcemap after `fill_preload_markers`, as Vite 8.4's
/// `SourcemapEditor.generateMap` makes it: rolldown's map moved by the edits
/// ([`shift_map_for_edits`]) or, for an edit that spans lines, traced through
/// a map of the edits as 8.3 traced every one (`combineSourcemaps`,
/// [`retrace_sourcemap`]). `spans` are each edit's `(start, end, replacement
/// length)` in `code`, `inserted` the line the one-line table went in at,
/// `file` the chunk's name (the map's `file` when it has none).
pub(crate) fn shift_sourcemap(
    map_json: &str,
    code: &str,
    file: &str,
    spans: &[(usize, usize, usize)],
    inserted: Option<u32>,
    keep_debug_id: bool,
) -> Option<String> {
    shift_map_for_edits(map_json, code, file, spans, inserted)
        .or_else(|| retrace_sourcemap(map_json, code, spans, inserted, keep_debug_id))
}

/// A decoded mapping segment: `[column]`, `[column, source, line, column]`
/// or that with a name, absolute, as @jridgewell/sourcemap-codec decodes it.
type Segment = Vec<i64>;

/// Vite's `shiftSourcemapForEdits` (utils.ts): on each edited line the
/// segments move by the edits' width changes, the segments inside a replaced
/// span go but for the last, which stands at the span's end unless a segment
/// does already (`shiftSegments`); an empty line goes in where the table
/// went; and the segments `combineSourcemaps` would have left out go, with
/// the names no segment uses (`removeRedundantSegments`). The map is
/// rolldown's with `names` and `mappings` replaced (`{ ...map, names,
/// mappings }`): its keys in their order, every source it listed, its
/// `debugId`, and `file` set to the chunk's name when it had none. None
/// when an edit spans lines (the `Promise.resolve({})` of a multi-line
/// import), which Vite traces instead.
fn shift_map_for_edits(
    map_json: &str,
    code: &str,
    file: &str,
    spans: &[(usize, usize, usize)],
    inserted: Option<u32>,
) -> Option<String> {
    let mut map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(map_json).ok()?;
    let mappings = map.get("mappings")?.as_str()?.to_string();
    let names: Vec<serde_json::Value> = map
        .get("names")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    // (start column, end column, added length) per line, in UTF-16 units as
    // the JS string indexes them; Vite walks `code` by `\n` alone.
    let mut edits: Vec<(usize, usize, usize)> = spans.to_vec();
    edits.sort_by_key(|e| e.0);
    let mut by_line: std::collections::HashMap<u32, Vec<(i64, i64, i64)>> =
        std::collections::HashMap::new();
    let mut line = 0u32;
    let mut line_start = 0usize;
    let mut next_newline = code.find('\n');
    for &(start, end, new_len) in &edits {
        while let Some(at) = next_newline {
            if at >= start {
                break;
            }
            line += 1;
            line_start = at + 1;
            next_newline = code[line_start..].find('\n').map(|i| i + line_start);
        }
        if next_newline.is_some_and(|at| at < end) {
            return None;
        }
        let start_col = code[line_start..start].encode_utf16().count() as i64;
        let end_col = code[line_start..end].encode_utf16().count() as i64;
        by_line.entry(line).or_default().push((
            start_col,
            end_col,
            new_len as i64 - (end_col - start_col),
        ));
    }
    let mut lines: Vec<Vec<Segment>> = Vec::new();
    for (i, segments) in decode_mappings(&mappings).into_iter().enumerate() {
        if inserted == Some(i as u32) {
            lines.push(Vec::new());
        }
        lines.push(match by_line.get(&(i as u32)) {
            Some(edits) => shift_segments(segments, edits),
            None => segments,
        });
    }
    let names = remove_redundant_segments(&mut lines, &names);
    map.insert("names".into(), serde_json::Value::Array(names));
    map.insert(
        "mappings".into(),
        serde_json::json!(encode_mappings(&lines)),
    );
    // `map.file = originalFile || chunk.fileName`: a new key lands last.
    if !map
        .get("file")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|f| !f.is_empty())
    {
        map.insert("file".into(), serde_json::json!(file));
    }
    Some(serde_json::Value::Object(map).to_string())
}

/// Vite's `shiftSegments`: `edits` are `(start, end, added)` columns of
/// one line, by start.
fn shift_segments(segments: Vec<Segment>, edits: &[(i64, i64, i64)]) -> Vec<Segment> {
    let mut shifted: Vec<Segment> = Vec::with_capacity(segments.len());
    let mut e = 0usize;
    let mut delta = 0i64;
    // The last segment inside a replaced span, which the map used for the
    // code after the span unless another segment starts there.
    let mut inside: Option<Segment> = None;
    let pass_edit = |next_column: i64,
                     e: &mut usize,
                     delta: &mut i64,
                     inside: &mut Option<Segment>,
                     shifted: &mut Vec<Segment>| {
        let (_, end, added) = edits[*e];
        *e += 1;
        *delta += added;
        if let Some(mut segment) = inside.take() {
            if next_column != end {
                segment[0] = end + *delta;
                shifted.push(segment);
            }
        }
    };
    for mut segment in segments {
        let column = segment[0];
        while e < edits.len() && edits[e].1 <= column {
            pass_edit(column, &mut e, &mut delta, &mut inside, &mut shifted);
        }
        if e < edits.len() && edits[e].0 < column {
            inside = Some(segment);
            continue;
        }
        segment[0] = column + delta;
        shifted.push(segment);
    }
    while e < edits.len() {
        pass_edit(i64::MAX, &mut e, &mut delta, &mut inside, &mut shifted);
    }
    shifted
}

/// Vite's `removeRedundantSegments`: the segments gen-mapping's
/// `maybeAddSegment` leaves out go (a sourceless one unless it shares its
/// column or follows a sourced one; one repeating the segment kept before it
/// unless it shares its column), and the names are renumbered by first use,
/// a dropped segment's included. The used names, in that order.
fn remove_redundant_segments(
    lines: &mut [Vec<Segment>],
    names: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    let mut used: Vec<serde_json::Value> = Vec::new();
    let mut new_index: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    for line in lines.iter_mut() {
        let segments = std::mem::take(line);
        let mut kept: Vec<Segment> = Vec::with_capacity(segments.len());
        for (i, mut segment) in segments.iter().cloned().enumerate() {
            let shares_column = segments
                .get(i + 1)
                .is_some_and(|next| next[0] == segment[0]);
            let previous = kept.last();
            if segment.len() == 1 {
                if shares_column || previous.is_some_and(|p| p.len() != 1) {
                    kept.push(segment);
                }
                continue;
            }
            if segment.len() == 5 {
                let index = *new_index.entry(segment[4]).or_insert_with(|| {
                    used.push(
                        usize::try_from(segment[4])
                            .ok()
                            .and_then(|i| names.get(i))
                            .cloned()
                            .unwrap_or(serde_json::Value::Null),
                    );
                    (used.len() - 1) as i64
                });
                segment[4] = index;
            }
            if !shares_column
                && previous.is_some_and(|p| {
                    p.len() != 1
                        && p[1] == segment[1]
                        && p[2] == segment[2]
                        && p[3] == segment[3]
                        && p.get(4) == segment.get(4)
                })
            {
                continue;
            }
            kept.push(segment);
        }
        *line = kept;
    }
    used
}

const VLQ_CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// sourcemap-codec's `decode`: one list of absolute segments per line, a
/// line's segments by column; a malformed segment is skipped.
fn decode_mappings(mappings: &str) -> Vec<Vec<Segment>> {
    let (mut source, mut src_line, mut src_col, mut name) = (0i64, 0i64, 0i64, 0i64);
    mappings
        .split(';')
        .map(|line| {
            let mut column = 0i64;
            let mut segments: Vec<Segment> = Vec::new();
            for text in line.split(',').filter(|t| !t.is_empty()) {
                let mut fields = Vec::with_capacity(5);
                let (mut value, mut shift) = (0i64, 0u32);
                for &b in text.as_bytes() {
                    let Some(digit) = VLQ_CHARS.iter().position(|&c| c == b) else {
                        break;
                    };
                    let digit = digit as i64;
                    value |= (digit & 31) << shift;
                    if digit & 32 == 0 {
                        fields.push(if value & 1 == 1 {
                            -(value >> 1)
                        } else {
                            value >> 1
                        });
                        value = 0;
                        shift = 0;
                    } else {
                        shift += 5;
                    }
                }
                if fields.is_empty() {
                    continue;
                }
                column += fields[0];
                let mut segment = vec![column];
                if fields.len() >= 4 {
                    source += fields[1];
                    src_line += fields[2];
                    src_col += fields[3];
                    segment.extend([source, src_line, src_col]);
                    if fields.len() >= 5 {
                        name += fields[4];
                        segment.push(name);
                    }
                }
                segments.push(segment);
            }
            segments.sort_by_key(|s| s[0]);
            segments
        })
        .collect()
}

/// sourcemap-codec's `encode` of absolute segments.
fn encode_mappings(lines: &[Vec<Segment>]) -> String {
    fn vlq(mut value: i64, out: &mut String) {
        value = if value < 0 {
            ((-value) << 1) | 1
        } else {
            value << 1
        };
        loop {
            let mut digit = (value & 31) as usize;
            value >>= 5;
            if value > 0 {
                digit |= 32;
            }
            out.push(VLQ_CHARS[digit] as char);
            if value == 0 {
                break;
            }
        }
    }
    let mut out = String::new();
    let (mut source, mut src_line, mut src_col, mut name) = (0i64, 0i64, 0i64, 0i64);
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push(';');
        }
        let mut column = 0i64;
        for (j, segment) in line.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            vlq(segment[0] - column, &mut out);
            column = segment[0];
            if segment.len() >= 4 {
                vlq(segment[1] - source, &mut out);
                vlq(segment[2] - src_line, &mut out);
                vlq(segment[3] - src_col, &mut out);
                source = segment[1];
                src_line = segment[2];
                src_col = segment[3];
                if segment.len() == 5 {
                    vlq(segment[4] - name, &mut out);
                    name = segment[4];
                }
            }
        }
    }
    out
}

/// Vite 8.3's path, which 8.4 keeps for an edit that spans lines: each
/// replaced span's width change shifts what follows it on its line, a table
/// line inserted at `inserted` moves that line and the ones after it down
/// one, and the map is written as the JS side's remap writes it
/// ([`vite_rewritten_map_json`]).
fn retrace_sourcemap(
    map_json: &str,
    code: &str,
    spans: &[(usize, usize, usize)],
    inserted: Option<u32>,
    keep_debug_id: bool,
) -> Option<String> {
    let map = oxc_sourcemap::SourceMap::from_json_string(map_json).ok()?;
    // (line, utf16 column of the span's start and end, column delta) per edit.
    let mut shifts: Vec<(u32, u32, u32, i64)> = Vec::with_capacity(spans.len());
    for &(start, end, new_len) in spans {
        let line_start = code[..start].rfind('\n').map_or(0, |i| i + 1);
        let line = code[..start].matches('\n').count() as u32;
        let start_col = code[line_start..start].encode_utf16().count() as u32;
        let end_col = code[line_start..end].encode_utf16().count() as u32;
        let old = code[start..end].encode_utf16().count() as i64;
        shifts.push((line, start_col, end_col, new_len as i64 - old));
    }
    let mut parts = map.into_parts();
    // A marker's own segments go, and with them the segment the codegen
    // placed on the `)` closing the call after it when it only repeats the
    // position before: Vite's text rewrite leaves the replaced marker and
    // the call's close unmapped.
    let mut kept: Vec<&oxc_sourcemap::Token> = Vec::with_capacity(parts.tokens.len());
    for t in parts.tokens.iter() {
        let inside = shifts.iter().any(|&(l, start_col, end_col, _)| {
            l == t.get_dst_line() && (start_col..end_col).contains(&t.get_dst_col())
        });
        if inside {
            continue;
        }
        let closes = shifts
            .iter()
            .any(|&(l, _, end_col, _)| l == t.get_dst_line() && t.get_dst_col() == end_col);
        if closes
            && t.get_name_id().is_none()
            && kept.last().is_some_and(|k| {
                k.get_source_id() == t.get_source_id()
                    && k.get_src_line() == t.get_src_line()
                    && k.get_src_col() == t.get_src_col()
            })
        {
            continue;
        }
        kept.push(t);
    }
    let tokens: Vec<oxc_sourcemap::Token> = kept
        .into_iter()
        .map(|t| {
            let line = t.get_dst_line();
            let mut col = t.get_dst_col() as i64;
            for &(l, _, end_col, delta) in &shifts {
                if l == line && t.get_dst_col() >= end_col {
                    col += delta;
                }
            }
            oxc_sourcemap::Token::new(
                line + u32::from(inserted.is_some_and(|at| line >= at)),
                col.max(0) as u32,
                t.get_src_line(),
                t.get_src_col(),
                t.get_source_id(),
                t.get_name_id(),
            )
        })
        .collect();
    parts.tokens = tokens.into_boxed_slice();
    parts.token_chunks = None;
    // Vite puts the chunk's `debugId` back on the map it writes to the
    // `.map` file (importAnalysisBuild.ts: `map.debugId = originalDebugId`),
    // not on an inline one.
    let debug_id = keep_debug_id
        .then(|| parts.debug_id.as_ref().map(|id| id.to_string()))
        .flatten();
    Some(vite_rewritten_map_json(
        oxc_sourcemap::SourceMap::from_parts(parts),
        debug_id,
    ))
}

/// The map of a chunk Vite's import analysis rewrote in generateBundle, as
/// Vite writes it on its `combineSourcemaps` path ([`retrace_sourcemap`]):
/// not rolldown's encoding of the chunk's map (which the
/// chunks it left alone keep) but `JSON.stringify` of the map the JS side
/// remapped, with `version`, `mappings`, `names`, `ignoreList`, `sources`,
/// `sourcesContent` and `file` in that order, `names` holding the names
/// the mappings reference in order of first reference, and the stretch
/// before the first mapped position unmarked: rolldown marks a module
/// boundary with a segment without a source, and remapping keeps those
/// (and adds one where a preload marker was replaced) but emits nothing
/// ahead of the first position it traces. Remapping also adds a segment
/// only when it says something new (gen-mapping's `maybeAddSegment`): a
/// segment naming the same source position and name as the one before it
/// on the line goes, and so does a sourceless segment at a line's start or
/// after another sourceless one. Under esbuild's minify the composed map
/// carries such repeats (one at the end of a template literal, one at a
/// `for` head), and Vite's map has none. A `debug_id` goes last, where
/// Vite sets it after the remap.
fn vite_rewritten_map_json(map: oxc_sourcemap::SourceMap, debug_id: Option<String>) -> String {
    let json = map.to_json();
    // The names the mappings use, numbered by first use and each text once
    // (gen-mapping keeps names in a set): a chunk's map from rolldown lists
    // every name its codegen met, a text twice when two modules' maps
    // brought it, the remapped one only what its segments name.
    let mut parts = map.into_parts();
    let mut used: Vec<String> = Vec::new();
    let mut renumbered: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    // The sources the kept segments reference, numbered by first use
    // (gen-mapping's `put(sources, …)` as each segment is traced), so a
    // module that mapped nothing (one loaded with an empty map) is absent.
    let mut used_sources: Vec<u32> = Vec::new();
    let mut source_renumbered: std::collections::HashMap<u32, u32> =
        std::collections::HashMap::new();
    let first_sourced = parts
        .tokens
        .iter()
        .position(|t| t.get_source_id().is_some());
    // The segment kept last on the current line, for gen-mapping's rules.
    let mut last: Option<&oxc_sourcemap::Token> = None;
    let mut line = u32::MAX;
    let tokens: Vec<oxc_sourcemap::Token> = parts
        .tokens
        .iter()
        .enumerate()
        .filter(|(i, t)| t.get_source_id().is_some() || first_sourced.is_some_and(|f| *i > f))
        .filter(|(_, t)| {
            if t.get_dst_line() != line {
                line = t.get_dst_line();
                last = None;
            }
            let keep = match (t.get_source_id(), last) {
                // A sourceless segment says nothing at a line's start or
                // after a sourceless one.
                (None, None) => false,
                (None, Some(prev)) => prev.get_source_id().is_some(),
                (Some(_), None) => true,
                (Some(_), Some(prev)) => {
                    prev.get_source_id() != t.get_source_id()
                        || prev.get_src_line() != t.get_src_line()
                        || prev.get_src_col() != t.get_src_col()
                        || prev.get_name_id() != t.get_name_id()
                }
            };
            if keep {
                last = Some(t);
            }
            keep
        })
        .map(|(_, t)| {
            let name_id = t.get_name_id().map(|id| {
                *renumbered.entry(id).or_insert_with(|| {
                    let name = parts
                        .names
                        .get(id as usize)
                        .map_or_else(String::new, |n| n.to_string());
                    match used.iter().position(|n| *n == name) {
                        Some(at) => at as u32,
                        None => {
                            used.push(name);
                            (used.len() - 1) as u32
                        }
                    }
                })
            });
            let source_id = t.get_source_id().map(|id| {
                *source_renumbered.entry(id).or_insert_with(|| {
                    used_sources.push(id);
                    (used_sources.len() - 1) as u32
                })
            });
            oxc_sourcemap::Token::new(
                t.get_dst_line(),
                t.get_dst_col(),
                t.get_src_line(),
                t.get_src_col(),
                source_id,
                name_id,
            )
        })
        .collect();
    parts.tokens = tokens.into_boxed_slice();
    parts.token_chunks = None;
    parts.names = used.iter().map(|n| Cow::Owned(n.clone())).collect();
    let mappings = oxc_sourcemap::SourceMap::from_parts(parts)
        .to_json()
        .mappings;
    let mut out = serde_json::Map::new();
    out.insert("version".into(), serde_json::json!(3));
    out.insert("mappings".into(), serde_json::json!(mappings));
    out.insert("names".into(), serde_json::json!(used));
    let pick = |i: &u32| json.sources.get(*i as usize).cloned();
    let mut ignore_list: Vec<u32> = json
        .ignore_list
        .unwrap_or_default()
        .iter()
        .filter_map(|i| source_renumbered.get(i).copied())
        .collect();
    ignore_list.sort_unstable();
    out.insert("ignoreList".into(), serde_json::json!(ignore_list));
    out.insert(
        "sources".into(),
        serde_json::json!(used_sources.iter().map(pick).collect::<Vec<_>>()),
    );
    let contents = json.sources_content.unwrap_or_default();
    out.insert(
        "sourcesContent".into(),
        serde_json::json!(used_sources
            .iter()
            .map(|i| contents.get(*i as usize).cloned().flatten())
            .collect::<Vec<_>>()),
    );
    out.insert("file".into(), serde_json::json!(json.file));
    if let Some(id) = debug_id {
        out.insert("debugId".into(), serde_json::json!(id));
    }
    serde_json::Value::Object(out).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deps<'d>(
        graph: &'d [(&'d str, &'d [String], Option<&'d str>)],
    ) -> impl Fn(&str) -> Option<Dependency<'d>> + 'd {
        move |file| {
            graph
                .iter()
                .find(|(f, _, _)| *f == file)
                .map(|(f, imports, css)| Dependency {
                    js: Some(f),
                    imports,
                    css: css.as_ref().map_or(&[][..], std::slice::from_ref),
                })
        }
    }

    #[test]
    fn markers_fill_with_vites_preload_lists() {
        let bare = |d: &str| DepUrl {
            url: d.to_string(),
            runtime: false,
        };
        let from_chunk = |d: &str| DepUrl {
            url: super::super::built_url::relative_to(d, "assets/index-i.js"),
            runtime: false,
        };
        let none: Vec<String> = Vec::new();
        let util = vec!["assets/util-x.js".to_string()];
        let graph = [
            (
                "assets/lazy-a.js",
                util.as_slice(),
                Some("assets/lazy-a.css"),
            ),
            ("assets/util-x.js", none.as_slice(), None),
            ("assets/solo-b.js", none.as_slice(), None),
        ];
        let dependency = deps(&graph);
        let code = "e(()=>import(`./lazy-a.js`),__VITE_PRELOAD__);e(()=>import(`./solo-b.js`),__VITE_PRELOAD__);e(__VITE_PRELOAD__)";
        let FilledChunk {
            code: out, table, ..
        } = fill_preload_markers(code, "assets/index-i.js", &bare, true, &dependency).unwrap();
        assert_eq!(
            out,
            "e(()=>import(`./lazy-a.js`),__vite__mapDeps([0,1,2]));e(()=>import(`./solo-b.js`),[]);e(void 0)"
        );
        assert_eq!(
            table.unwrap(),
            "const __vite__mapDeps=(i,m=__vite__mapDeps,d=(m.f||(m.f=[\"assets/lazy-a.js\",\"assets/util-x.js\",\"assets/lazy-a.css\"])))=>i.map(i=>d[i]);\n"
        );
        // A relative base names deps from the importer; modulePreload false
        // keeps only the stylesheets.
        let FilledChunk {
            code: out, table, ..
        } = fill_preload_markers(code, "assets/index-i.js", &from_chunk, false, &dependency)
            .unwrap();
        assert!(
            out.starts_with("e(()=>import(`./lazy-a.js`),__vite__mapDeps([0]))"),
            "{out}"
        );
        assert!(table.unwrap().contains("[\"./lazy-a.css\"]"));
    }

    /// Vite 8.4's shift (`shiftSourcemapForEdits`): the segments after a
    /// replaced marker move by its width change, the ones inside it go but
    /// the one at its start, and a segment at its end stands where the end
    /// moved to; the map keeps rolldown's keys in their order.
    #[test]
    fn a_marker_replacement_shifts_the_segments_after_it_as_vite_does() {
        // f(__VITE_PRELOAD__);g  -> f([]);g: columns 0, 2 (the marker's
        // start), 10 (inside), 18 (the `)`), 20 (`g`).
        let code = "f(__VITE_PRELOAD__);g";
        let map = r#"{"version":3,"file":"c.js","names":[],"sources":["a.js"],"sourcesContent":["f(x);g"],"mappings":"AAAA,EAAE,QAAQ,QAAQ,EAAE"}"#;
        let out = shift_sourcemap(map, code, "c.js", &[(2, 18, 2)], None, true).unwrap();
        assert_eq!(
            out,
            r#"{"version":3,"file":"c.js","names":[],"sources":["a.js"],"sourcesContent":["f(x);g"],"mappings":"AAAA,EAAE,EAAgB,EAAE"}"#
        );
    }

    /// The table's line pushes the map down one; `names` keeps the names
    /// the segments use, by first use, and a segment repeating the one kept
    /// before it goes; a map without `file` gains the chunk's, last; the
    /// `debugId` rolldown set stays, inline or not (`{ ...map }`).
    #[test]
    fn the_table_line_the_used_names_and_the_file_follow_vites_shift() {
        let map = r#"{"version":3,"names":["a","b"],"sources":["a.js"],"sourcesContent":["x"],"mappings":"AAAAC,GAAAA,KAAK","debugId":"7f3a0000-0000-4000-8000-000000000001"}"#;
        let out = shift_sourcemap(map, "x", "c.js", &[], Some(0), false).unwrap();
        assert_eq!(
            out,
            r#"{"version":3,"names":["b"],"sources":["a.js"],"sourcesContent":["x"],"mappings":";AAAAA,QAAK","debugId":"7f3a0000-0000-4000-8000-000000000001","file":"c.js"}"#
        );
    }

    /// An edit that spans lines (a multi-line import's
    /// `Promise.resolve({})`) takes Vite's trace path: the remap's key
    /// order, and the `debugId` back on a `.map` file alone.
    #[test]
    fn an_edit_across_lines_falls_back_to_the_trace() {
        let code = "import(\n  './x.js'\n);";
        let map = r#"{"version":3,"file":"c.js","names":[],"sources":["a.js"],"sourcesContent":["a"],"mappings":"AAAA;;AAAA","debugId":"7f3a0000-0000-4000-8000-000000000001"}"#;
        let kept = shift_sourcemap(map, code, "c.js", &[(0, 21, 19)], None, true).unwrap();
        assert!(kept.starts_with(r#"{"version":3,"mappings":"#), "{kept}");
        assert!(
            kept.ends_with(r#","file":"c.js","debugId":"7f3a0000-0000-4000-8000-000000000001"}"#),
            "{kept}"
        );
        let inline = shift_sourcemap(map, code, "c.js", &[(0, 21, 19)], None, false).unwrap();
        assert!(!inline.contains("debugId"), "{inline}");
    }

    #[test]
    fn the_helper_is_vites_getpreloadcode() {
        let code = preload_code("/", true, false);
        assert!(code.starts_with(
            "const scriptRel = 'modulepreload';const assetsURL = function(dep) { return \"/\"+dep };const seen = {};const failedCssLinks = {};const isCssPreloadUrl = function isCssPreloadUrl(url) {"
        ));
        assert!(code.contains(
            ";export const __vitePreload = function preload(baseModule, deps, importerUrl) {"
        ));
        assert!(preload_code("./", false, true)
            .starts_with("const scriptRel = /* @__PURE__ */ (function detectScriptRel() {"));
    }
}
