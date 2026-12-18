use crate::env::{defines_for, ImportMetaEnv};
use crate::hot::lex_hot_accept;
use crate::rewrite::rewrite_module_specifiers;
use crate::scan::{export_names, scan, F_IMPORT_META_GLOB, F_IMPORT_PAREN};
use crate::sourcemap::{compose_input_maps, map_json_to_data_url, InputMap};
use crate::{glob, tsconfig};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingIdentifier, IdentifierName, IdentifierReference, LabelIdentifier, PrivateIdentifier,
    Program, Statement, TSExternalModuleDeclaration, TSGlobalDeclaration, TSModuleBlock,
    TSNamespaceDeclaration,
};
use oxc_ast_visit::{walk, Visit};
use oxc_codegen::{Codegen, CodegenOptions, CodegenReturn};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::{SourceType, Span};
use oxc_transformer::{JsxRuntime, ReactRefreshOptions, TransformOptions, Transformer};
use oxc_transformer_plugins::ReplaceGlobalDefines;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub type ImportRewriter<'r> = dyn FnMut(&str) -> Option<String> + 'r;

pub const COMPILE_STACK_SIZE: usize = 16 * 1024 * 1024;

pub(crate) fn detect_refresh_registrations(program: &Program) -> bool {
    use oxc_ast::ast::{CallExpression, Expression};
    use oxc_ast_visit::{walk, Visit};

    struct Detector {
        found: bool,
    }
    impl<'a> Visit<'a> for Detector {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if self.found {
                return;
            }
            if let Expression::Identifier(id) = &call.callee {
                if id.name == "$RefreshReg$" {
                    self.found = true;
                    return;
                }
            }
            walk::walk_call_expression(self, call);
        }
    }
    let mut detector = Detector { found: false };
    detector.visit_program(program);
    detector.found
}

/// JSX compile settings: Vite's `oxc.jsx` (what `@vitejs/plugin-react` sets from
/// its `jsxRuntime`/`jsxImportSource` options) or the older `esbuild.jsx*` form.
/// A file's own `@jsx`, `@jsxRuntime`, `@jsxImportSource` and `@jsxFrag` pragma
/// comments still win, since oxc applies them on top of these.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JsxConfig {
    /// `"classic"` emits `pragma(...)` calls; anything else is the automatic runtime.
    pub runtime: Option<String>,
    /// Package the automatic runtime is imported from (default `react`).
    pub import_source: Option<String>,
    /// Classic-runtime element factory (default `React.createElement`).
    pub pragma: Option<String>,
    /// Classic-runtime fragment (default `React.Fragment`).
    pub pragma_frag: Option<String>,
}

impl JsxConfig {
    pub fn is_classic(&self) -> bool {
        self.runtime.as_deref() == Some("classic")
    }
}

#[derive(Debug, Clone)]
pub struct CompileOptions {
    pub dev: bool,
    pub refresh: bool,
    pub sourcemap: bool,
    pub ssr: bool,
    pub jsx: JsxConfig,
    /// Class-field semantics ([[Set]] when true), decided by the caller so a
    /// cache key from the original path and a compile on a synthetic one
    /// (`x.svg` -> `x.svg.tsx`) agree; `None` consults the nearest tsconfig.
    pub class_field_set_semantics: Option<bool>,
    /// TypeScript's `verbatimModuleSyntax`, decided by the caller for the
    /// same reason; `None` consults the nearest tsconfig.
    pub verbatim_module_syntax: Option<bool>,
    /// The dev server's defines; `None` uses the mode-derived fallback.
    pub env: Option<Arc<ImportMetaEnv>>,
    /// The app root (Vite's `config.root`) that `/`-led `import.meta.glob`
    /// patterns resolve against; `None` leaves them matching nothing.
    pub root: Option<PathBuf>,
    /// The app's string `resolve.alias` entries (find, replacement), which an
    /// aliased `import.meta.glob("@/x/*.ts")` pattern resolves through.
    pub alias: Arc<[(String, String)]>,
    /// What a glob pattern no alias takes maps to, from its importer: tsconfig
    /// `paths` with `resolve.tsconfigPaths` (Vite's resolve plugin).
    pub glob_paths: Option<GlobPaths>,
    /// The config's `@stylexjs/unplugin`, run on the parsed source before any
    /// other transform (the plugin is `enforce: 'pre'`).
    pub stylex: Option<Arc<oj_stylex::plugin::StylexPlugin>>,
    /// Tag every JSX element with its source (a development serve for an
    /// editor; see [`crate::source_tags`]).
    pub source_tags: Option<Arc<crate::source_tags::SourceTags>>,
}

/// A glob pattern's mapping from its importing file (see
/// [`CompileOptions::glob_paths`]).
#[derive(Clone)]
pub struct GlobPaths(pub Arc<GlobPathsFn>);

/// `(importer, pattern)` to the mapped pattern.
pub type GlobPathsFn = dyn Fn(&Path, &str) -> Option<String> + Send + Sync;

impl std::fmt::Debug for GlobPaths {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GlobPaths")
    }
}

impl CompileOptions {
    pub fn dev() -> Self {
        Self {
            dev: true,
            refresh: true,
            sourcemap: true,
            ssr: false,
            jsx: JsxConfig::default(),
            class_field_set_semantics: None,
            verbatim_module_syntax: None,
            env: None,
            root: None,
            alias: Arc::from([]),
            glob_paths: None,
            stylex: None,
            source_tags: None,
        }
    }

    pub fn prod() -> Self {
        Self {
            dev: false,
            refresh: false,
            sourcemap: true,
            ssr: false,
            jsx: JsxConfig::default(),
            class_field_set_semantics: None,
            verbatim_module_syntax: None,
            env: None,
            root: None,
            alias: Arc::from([]),
            glob_paths: None,
            stylex: None,
            source_tags: None,
        }
    }
}

#[derive(Debug)]
pub struct CompileOutput {
    pub code: String,
    /// The sourcemap as raw JSON; the data URL is built at serve time, as
    /// Vite's genSourceMapUrl does. Raw JSON is 25% smaller than base64 in
    /// every cache that holds the module.
    pub map_json: Option<String>,
    pub imports: Vec<String>,
    pub dynamic_imports: Vec<String>,
    /// Per import (rewritten specifier), the binding names this module uses
    /// from it: named/default imports and re-exports by name, `*` for
    /// namespace and dynamic imports (Vite's `importedBindings`).
    pub import_bindings: Vec<(String, Vec<String>)>,
    pub is_refresh_boundary: bool,
    /// `Some` when the module references `import.meta.hot` (it needs a hot
    /// context injected); what its `accept` calls declared.
    pub hot_accept: Option<HotAccept>,
    /// The StyleX rules this module compiled to (empty without the plugin).
    pub stylex_rules: Vec<oj_stylex::rules::StylexRule>,
}

/// The `import.meta.hot.accept(...)` forms a module uses (Vite's
/// `lexAcceptedHmrDeps`): `accept()` / `accept(cb)` make it self-accepting,
/// `accept('./dep', cb)` / `accept(['./a', './b'], cb)` make it the boundary for
/// updates of those dependencies (specifiers already rewritten to served urls).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HotAccept {
    pub self_accepting: bool,
    pub deps: Vec<String>,
    /// `acceptExports([...names], cb)`: the module is a boundary only for
    /// updates its importers reach through these exports (Vite's
    /// `acceptedHmrExports`); an importer using any other export propagates
    /// past it.
    pub accepted_exports: Option<Vec<String>>,
}

impl CompileOutput {
    pub fn code_with_inline_map(&self) -> String {
        match self.map_data_url() {
            Some(url) => format!("{}\n//# sourceMappingURL={}\n", self.code, url),
            None => self.code.clone(),
        }
    }

    /// The inline `data:` form of [`CompileOutput::map_json`].
    pub fn map_data_url(&self) -> Option<String> {
        self.map_json.as_deref().map(map_json_to_data_url)
    }

    pub fn has_refresh_registrations(&self) -> bool {
        self.is_refresh_boundary
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CompileError {
    #[error("unsupported file type: {0}")]
    UnsupportedFileType(PathBuf),
    #[error("parse error in {path}:\n{message}")]
    Parse { path: PathBuf, message: String },
    #[error("transform error in {path}:\n{message}")]
    Transform { path: PathBuf, message: String },
}

pub fn compile(
    path: &Path,
    source_text: &str,
    opts: &CompileOptions,
) -> Result<CompileOutput, CompileError> {
    compile_module(path, source_text, opts, None)
}

pub fn compile_module(
    path: &Path,
    source_text: &str,
    opts: &CompileOptions,
    rewriter: Option<&mut ImportRewriter>,
) -> Result<CompileOutput, CompileError> {
    compile_module_with_maps(path, source_text, opts, rewriter, &[])
}

pub fn compile_module_with_maps(
    path: &Path,
    source_text: &str,
    opts: &CompileOptions,
    rewriter: Option<&mut ImportRewriter>,
    input_maps: &[String],
) -> Result<CompileOutput, CompileError> {
    let input_maps: Vec<InputMap> = input_maps.iter().map(|m| InputMap::Json(m)).collect();
    compile_module_with_input_maps(path, source_text, opts, rewriter, &input_maps)
}

/// [`compile_module_with_maps`] over maps in either form (see [`InputMap`]).
pub fn compile_module_with_input_maps(
    path: &Path,
    source_text: &str,
    opts: &CompileOptions,
    rewriter: Option<&mut ImportRewriter>,
    input_maps: &[InputMap<'_>],
) -> Result<CompileOutput, CompileError> {
    compile_text(
        path,
        source_text,
        opts,
        rewriter,
        input_maps,
        opts.stylex.as_deref(),
    )
}

/// [`compile_module_with_input_maps`] with the StyleX plugin to run given
/// outright, whatever `opts.stylex` holds.
pub(crate) fn compile_text(
    path: &Path,
    source_text: &str,
    opts: &CompileOptions,
    rewriter: Option<&mut ImportRewriter>,
    input_maps: &[InputMap<'_>],
    stylex: Option<&oj_stylex::plugin::StylexPlugin>,
) -> Result<CompileOutput, CompileError> {
    let source_type = SourceType::from_path(path)
        .map_err(|_| CompileError::UnsupportedFileType(path.to_path_buf()))?;
    let allocator = Allocator::default();

    let mut program = parse(&allocator, path, source_text, source_type)?;
    if let Some(tags) = &opts.source_tags {
        crate::source_tags::apply(&allocator, &mut program, source_text, path, tags);
    }
    let stylex_rules = match stylex {
        Some(stylex) if stylex.handles(&path.to_string_lossy(), source_text) => stylex
            .transform_program(&allocator, &mut program, path, source_text)
            .map_err(|message| CompileError::Transform {
                path: path.to_path_buf(),
                message,
            })?,
        _ => Vec::new(),
    };
    let mut output = emit(
        &allocator,
        path,
        source_text,
        opts,
        &mut program,
        rewriter,
        input_maps,
    )?;
    output.stylex_rules = stylex_rules;
    Ok(output)
}

/// Everything after the parse (and StyleX, which leaves no rules here):
/// `program`, the parse of `source_text`, through oj's transforms to the
/// emitted module. `program.source_type` names the language the output is
/// validated against.
pub(crate) fn emit<'a>(
    allocator: &'a Allocator,
    path: &Path,
    source_text: &str,
    opts: &CompileOptions,
    program: &mut Program<'a>,
    mut rewriter: Option<&mut ImportRewriter>,
    input_maps: &[InputMap<'_>],
) -> Result<CompileOutput, CompileError> {
    let source_type = program.source_type;
    let check_emitted = transform(allocator, path, source_text, opts, program)?;
    let runtime_import = apply_defines(allocator, source_text, opts, program);
    let synthesized = expand_synthesized(allocator, path, opts, source_text, program);

    // A compile a dev loader imports: the browser (a rewriter maps its
    // specifiers to urls) or the SSR runner (`opts.ssr`); the build keeps
    // its attributes for the bundler.
    let served = rewriter.is_some() || opts.ssr;
    let specifiers = rewrite_module_specifiers(allocator, program, &mut rewriter, served);
    let mut hot_accept = lex_hot_accept(allocator, program, &mut rewriter);
    if let Some(h) = hot_accept.as_mut() {
        promote_full_export_accept(h, program);
    }
    let is_refresh_boundary = opts.refresh && detect_refresh_registrations(program);
    // After the specifier pass: the served module is a route, not a graph
    // node, so it stays out of `imports`.
    if let Some(url) = runtime_import {
        prepend_side_effect_import(allocator, program, &url);
    }

    let (code, map_json) = codegen(program, path, opts, synthesized, input_maps);
    validate_emitted(path, &code, source_type, check_emitted)?;
    Ok(CompileOutput {
        code,
        map_json,
        imports: specifiers.imports,
        dynamic_imports: specifiers.dynamic_imports,
        import_bindings: specifiers.bindings,
        is_refresh_boundary,
        hot_accept,
        stylex_rules: Vec::new(),
    })
}

/// Renders oxc diagnostics against the source, one per line.
macro_rules! diagnostics_message {
    ($diagnostics:expr, $source_text:expr) => {
        $diagnostics
            .into_iter()
            .map(|d| format!("{:?}", d.with_source_code($source_text.to_string())))
            .collect::<Vec<_>>()
            .join("\n")
    };
}

fn parse<'a>(
    allocator: &'a Allocator,
    path: &Path,
    source_text: &'a str,
    source_type: SourceType,
) -> Result<Program<'a>, CompileError> {
    let parsed = Parser::new(allocator, source_text, source_type).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return Err(CompileError::Parse {
            path: path.to_path_buf(),
            message: diagnostics_message!(parsed.diagnostics, source_text),
        });
    }
    Ok(parsed.program)
}

/// The emitted code parses as the JavaScript it will be consumed as: a module
/// (everything oj serves is `type="module"`), or a sloppy script for `.cjs`/
/// `.cts` sources, whose wrapper runs outside module grammar. esbuild gives
/// Vite this by rejecting the input; oxc's TS grammar leaves some early errors
/// to tsc (`++eval` in a module, `import` as a JSX tag object), and lowering
/// those produces output no JavaScript parser accepts. Serving it would trade
/// a compile error with a span for a bare browser SyntaxError, so the error
/// happens here, like under Vite. `needed` is [`emitted_check_needed`]'s
/// word on whether the input's own check left anything for this one.
fn validate_emitted(
    path: &Path,
    code: &str,
    source_type: SourceType,
    needed: bool,
) -> Result<(), CompileError> {
    // A plain JavaScript input was already parsed and checked under the same
    // grammar the output runs as; only the TypeScript/JSX lowering crosses
    // grammars, so only it can turn an accepted input into invalid output.
    if !source_type.is_typescript() && !source_type.is_jsx() || !needed {
        return Ok(());
    }
    // Everything oj serves runs as `type="module"`, so the bar is module
    // grammar (an unambiguous input with no imports would otherwise validate
    // as sloppy script and let `++eval` through). CommonJS sources are the one
    // script-world path and keep sloppy grammar.
    let grammar = if source_type.is_commonjs() {
        SourceType::cjs()
    } else {
        SourceType::mjs()
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, grammar).parse();
    // Strict-mode early errors (`++eval` in a module) live in the checker,
    // not the grammar, so the parse alone is not the browser's bar.
    let checked = if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        parsed.diagnostics
    } else {
        SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&parsed.program)
            .diagnostics
    };
    if !checked.is_empty() {
        return Err(CompileError::Parse {
            path: path.to_path_buf(),
            message: format!(
                "the compiled output is not valid JavaScript (the source uses a construct TypeScript would reject):\n{}",
                diagnostics_message!(checked, code)
            ),
        });
    }
    Ok(())
}

/// One module's TypeScript strip and JSX transform on its way through a
/// bundler, with React Fast Refresh registration in dev where plugin-react
/// would add it: what Vite's oxc plugin does for a bundled environment. The
/// JavaScript out and its source map JSON.
pub fn transform_for_bundle(
    path: &Path,
    source_text: &str,
    jsx: &JsxConfig,
    dev: bool,
) -> Result<(String, Option<String>), CompileError> {
    let (code, map) = transform_for_bundle_map(path, source_text, jsx, dev)?;
    Ok((
        code,
        map.map(|map| {
            let mut json = map.to_json_string();
            json.shrink_to_fit();
            json
        }),
    ))
}

/// `transform_for_bundle` with the map as oxc's own value: a bundler plugin
/// hands rolldown a `SourceMap`, so the JSON print and its re-parse are
/// skipped (the owned map copies the source text once, where the JSON copied
/// and escaped it and the parse copied it back).
pub fn transform_for_bundle_map(
    path: &Path,
    source_text: &str,
    jsx: &JsxConfig,
    dev: bool,
) -> Result<(String, Option<oxc_sourcemap::SourceMap<'static>>), CompileError> {
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let opts = CompileOptions {
        dev,
        refresh: dev,
        sourcemap: true,
        jsx: jsx.clone(),
        ..CompileOptions::prod()
    };
    let allocator = Allocator::default();
    let mut program = parse(&allocator, path, source_text, source_type)?;
    let check_emitted = transform(&allocator, path, source_text, &opts, &mut program)?;
    let codegen_options = CodegenOptions {
        source_map_path: Some(path.to_path_buf()),
        ..CodegenOptions::default()
    };
    let CodegenReturn { code, map, .. } =
        Codegen::new().with_options(codegen_options).build(&program);
    validate_emitted(path, &code, source_type, check_emitted)?;
    Ok((code, map.map(oxc_sourcemap::SourceMap::into_owned)))
}

/// TypeScript strip, JSX and (dev) React Refresh instrumentation. Returns
/// whether the emitted code must be checked again ([`emitted_check_needed`]).
fn transform<'a>(
    allocator: &'a Allocator,
    path: &Path,
    source_text: &str,
    opts: &CompileOptions,
    program: &mut Program<'a>,
) -> Result<bool, CompileError> {
    // oxc's TS enum transform panics without enum evaluation. Syntax checking
    // catches the early errors the grammar alone does not (a private field
    // outside a class, a duplicate binding): esbuild rejects these, and
    // emitting them produces output the browser's parser then refuses.
    let semantic = SemanticBuilder::new()
        .with_excess_capacity(2.0)
        .with_enum_eval(true)
        .with_check_syntax_error(true)
        .build(program);
    if !semantic.diagnostics.is_empty() {
        return Err(CompileError::Parse {
            path: path.to_path_buf(),
            message: diagnostics_message!(semantic.diagnostics, source_text),
        });
    }
    let check_emitted = emitted_check_needed(source_text, program, semantic.semantic.scoping());
    let scoping = semantic.semantic.into_scoping();
    let transform_ret =
        Transformer::new(allocator, path, &transform_options(path, source_text, opts))
            .build_with_scoping(scoping, program);
    if !transform_ret.diagnostics.is_empty() {
        return Err(CompileError::Transform {
            path: path.to_path_buf(),
            message: diagnostics_message!(transform_ret.diagnostics, source_text),
        });
    }
    Ok(check_emitted)
}

/// Whether the JavaScript lowered from `program` has to be parsed and checked
/// again (`validate_emitted`): the input was just checked by the same
/// checker, so only what that check could not see is left for the output's.
///
/// A TypeScript file with no import or export is read as a script, and the
/// output runs as a module: every strict-mode rule (`++eval`, `var let`, a
/// legacy octal) is still to be applied, so such a file is always checked.
/// A module (and a `.cts`, sloppy on both sides) was checked under the
/// output's grammar already, and what remains is where the TypeScript and
/// JSX grammars are looser. An identifier escape in a TypeScript module
/// that is not a `.cts` gets the check back: the parser can drop an invalid
/// one's diagnostic when it backs out of a type-argument attempt (`a<\e<<b`
/// lowers to `a <  << b`). The checker leaves a name declared twice (an
/// overload, a merged namespace) and an export of a name nothing declares
/// to tsc, and the TypeScript parser allows `import` and `export` below the
/// top level (it permits them in namespaces), so a file with any of these
/// gets the check back. JSX accepts a reserved word as a tag's object,
/// which lowers to a member expression no parser accepts (`<import.x />`),
/// two `__proto__` attributes on one element, which lower to the one
/// duplicate key an object literal rejects, and an attribute string is
/// exempt from the octal-escape rule the lowered object literal is not.
fn emitted_check_needed(source_text: &str, program: &Program<'_>, scoping: &Scoping) -> bool {
    use oxc_ast::ast::ModuleExportName;
    use oxc_semantic::SymbolFlags;

    let source_type = program.source_type;
    if !source_type.is_typescript() && !source_type.is_jsx() {
        return false;
    }
    if source_type.is_script() {
        return true;
    }
    let typescript_module = source_type.is_typescript() && !source_type.is_commonjs();
    if typescript_module && IdentifierEscape::find(source_text, program) {
        return true;
    }
    let declares = SymbolFlags::Value | SymbolFlags::Import;
    let redeclared = scoping.symbol_ids().any(|id| {
        scoping
            .symbol_redeclarations(id)
            .iter()
            .filter(|r| r.flags.intersects(declares))
            .nth(1)
            .is_some()
    });
    if redeclared {
        return true;
    }
    let unresolved_export = program.body.iter().any(|stmt| match stmt {
        Statement::ExportNamedDeclaration(decl) => {
            decl.specifiers.iter().any(|spec| match &spec.local {
                // A specifier that refers to a type is dropped with it by
                // the lowering; one that refers to nothing stays, and names
                // nothing in the output.
                ModuleExportName::IdentifierReference(ident) => {
                    let reference = scoping.get_reference(ident.reference_id());
                    reference.symbol_id().is_none_or(|symbol| {
                        !reference.is_type() && !scoping.symbol_flags(symbol).intersects(declares)
                    })
                }
                _ => false,
            })
        }
        _ => false,
    });
    if unresolved_export {
        return true;
    }
    if source_type.is_typescript() && NestedModuleDeclaration::find(program) {
        return true;
    }
    source_type.is_jsx()
        && (jsx_reserved_tag_object(source_text)
            || has_backslash_digit(source_text)
            || source_text.contains("__proto__"))
}

/// Finds an identifier written with an escape, whose source text is not
/// its name.
struct IdentifierEscape<'s> {
    source: &'s str,
    found: bool,
}

impl<'s> IdentifierEscape<'s> {
    fn find(source_text: &'s str, program: &Program<'_>) -> bool {
        if memchr::memchr(b'\\', source_text.as_bytes()).is_none() {
            return false;
        }
        let mut finder = Self {
            source: source_text,
            found: false,
        };
        finder.visit_program(program);
        finder.found
    }

    fn check(&mut self, span: Span, name: &str) {
        if span.source_text(self.source) != name {
            self.found = true;
        }
    }
}

impl<'a> Visit<'a> for IdentifierEscape<'_> {
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if !self.found {
            walk::walk_statement(self, statement);
        }
    }

    fn visit_identifier_name(&mut self, it: &IdentifierName<'a>) {
        self.check(it.span, &it.name);
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        self.check(it.span, &it.name);
    }

    fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
        self.check(it.span, &it.name);
    }

    fn visit_label_identifier(&mut self, it: &LabelIdentifier<'a>) {
        self.check(it.span, &it.name);
    }

    fn visit_private_identifier(&mut self, it: &PrivateIdentifier<'a>) {
        self.check(Span::new(it.span.start + 1, it.span.end), &it.name);
    }
}

/// Finds an `import` or `export` declaration below the top level that the
/// lowering leaves in place, where the TypeScript parser allows one and
/// module grammar does not (`{ export {} }`). In a namespace, an exported
/// declaration lowers to a property assignment; any other module
/// declaration there stays (`export { x }`). An ambient block is dropped.
struct NestedModuleDeclaration {
    found: bool,
}

impl NestedModuleDeclaration {
    fn find(program: &Program<'_>) -> bool {
        let mut finder = Self { found: false };
        for statement in &program.body {
            walk::walk_statement(&mut finder, statement);
        }
        finder.found
    }
}

impl<'a> Visit<'a> for NestedModuleDeclaration {
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if self.found {
            return;
        }
        if statement.is_module_declaration() {
            self.found = true;
            return;
        }
        walk::walk_statement(self, statement);
    }

    fn visit_ts_namespace_declaration(&mut self, declaration: &TSNamespaceDeclaration<'a>) {
        if !declaration.declare {
            walk::walk_ts_namespace_declaration(self, declaration);
        }
    }

    fn visit_ts_external_module_declaration(
        &mut self,
        declaration: &TSExternalModuleDeclaration<'a>,
    ) {
        if !declaration.declare {
            walk::walk_ts_external_module_declaration(self, declaration);
        }
    }

    fn visit_ts_global_declaration(&mut self, declaration: &TSGlobalDeclaration<'a>) {
        if !declaration.declare {
            walk::walk_ts_global_declaration(self, declaration);
        }
    }

    fn visit_ts_module_block(&mut self, block: &TSModuleBlock<'a>) {
        for statement in &block.body {
            if matches!(statement, Statement::ExportDeclaration(_)) {
                walk::walk_statement(self, statement);
            } else {
                self.visit_statement(statement);
            }
        }
    }
}

/// A tag written `<word.` where `word` is a reserved word; `this`, `null`,
/// `true` and `false` read as expressions and are left out.
fn jsx_reserved_tag_object(source: &str) -> bool {
    const RESERVED: &[&str] = &[
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "debugger",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "finally",
        "for",
        "function",
        "if",
        "implements",
        "import",
        "in",
        "instanceof",
        "interface",
        "let",
        "new",
        "package",
        "private",
        "protected",
        "public",
        "return",
        "static",
        "super",
        "switch",
        "throw",
        "try",
        "typeof",
        "var",
        "void",
        "while",
        "with",
        "yield",
    ];
    let is_name = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    // The whitespace JSX allows around the name is JavaScript's, Unicode
    // spaces included (`<\u{a0}import.x />`), so it is trimmed as such.
    memchr::memchr_iter(b'<', source.as_bytes()).any(|at| {
        let rest = source[at + 1..].trim_start();
        let name = rest.bytes().take_while(|b| is_name(*b)).count();
        if name == 0 || !RESERVED.contains(&&rest[..name]) {
            return false;
        }
        rest[name..].trim_start().starts_with('.')
    })
}

/// A `\` followed by a digit: a legacy octal escape, or a `\8`/`\9`.
fn has_backslash_digit(source: &str) -> bool {
    let bytes = source.as_bytes();
    memchr::memchr_iter(b'\\', bytes).any(|i| bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
}

fn transform_options(path: &Path, source_text: &str, opts: &CompileOptions) -> TransformOptions {
    let mut options = TransformOptions::default();
    // The dev server folds both tsconfig settings into its key; a compile
    // that fixes neither (a bundle's) reads the nearest tsconfig once for
    // the two.
    let (set_semantics, verbatim) =
        match (opts.class_field_set_semantics, opts.verbatim_module_syntax) {
            (Some(set_semantics), Some(verbatim)) => (set_semantics, verbatim),
            (set_semantics, verbatim) => {
                let (found_set, found_verbatim) = tsconfig::transform_settings(path);
                (
                    set_semantics.unwrap_or(found_set),
                    verbatim.unwrap_or(found_verbatim),
                )
            }
        };
    // Vite honors the nearest tsconfig's class-field semantics; oxc's recipe for
    // `useDefineForClassFields: false` is exactly these two flags.
    if set_semantics {
        options.assumptions.set_public_class_fields = true;
        options.typescript.remove_class_fields_without_initializer = true;
    }
    // Vite maps the tsconfig's `verbatimModuleSyntax` onto the transform's
    // `onlyRemoveTypeImports`.
    options.typescript.only_remove_type_imports = verbatim;
    let jsx = &mut options.jsx;
    jsx.jsx_plugin = true;
    if opts.jsx.is_classic() {
        jsx.runtime = JsxRuntime::Classic;
        // oxc rejects pragma/pragmaFrag under the automatic runtime.
        jsx.pragma = opts.jsx.pragma.clone();
        jsx.pragma_frag = opts.jsx.pragma_frag.clone();
    } else {
        jsx.runtime = JsxRuntime::Automatic;
        jsx.import_source = opts.jsx.import_source.clone();
    }
    jsx.development = opts.dev;
    jsx.jsx_self_plugin = opts.dev;
    jsx.jsx_source_plugin = opts.dev;
    if opts.dev && opts.refresh && refresh_applies(path, source_text, &opts.jsx) {
        jsx.refresh = Some(ReactRefreshOptions::default());
    }
    options
}

/// Vite's oxc plugin keeps refresh on only where plugin-react would: a file
/// whose path ends in `x` (`.jsx`, `.tsx`) or whose code names the JSX
/// runtime. A plain `.ts` module, such as one a worker imports, gets no
/// registrations and so no refresh glue.
fn refresh_applies(path: &Path, source_text: &str, jsx: &JsxConfig) -> bool {
    let source = jsx.import_source.as_deref().unwrap_or("react");
    path.to_string_lossy().ends_with('x')
        || source_text.contains(&format!("{source}/jsx-runtime"))
        || source_text.contains(&format!("{source}/jsx-dev-runtime"))
}

/// `import.meta.env` / `define` replacement. Runs after the transform, so
/// scoping is rebuilt: the JSX/TS passes add references without reference ids,
/// which the replacer would panic on. Returns the runtime env module the
/// output must import, when the source reads a redirected key
/// ([`RuntimeDefines`](crate::RuntimeDefines)).
fn apply_defines<'a>(
    allocator: &'a Allocator,
    source_text: &str,
    opts: &CompileOptions,
    program: &mut Program<'a>,
) -> Option<String> {
    let defines = defines_for(opts.env.as_deref(), opts.dev, opts.ssr);
    if !defines.needed_by(source_text) {
        return None;
    }
    if let Some(config) = defines.config() {
        let scoping = SemanticBuilder::new()
            .build(program)
            .semantic
            .into_scoping();
        let _ = ReplaceGlobalDefines::new(allocator, config).build(scoping, program);
    }
    defines
        .runtime_import(source_text, |global| names_global(program, global))
        .map(str::to_owned)
}

/// Whether `program` holds `globalThis.<global>`: what the replacer wrote
/// for a redirected `import.meta.env`, wherever it stands.
fn names_global(program: &Program, global: &str) -> bool {
    use oxc_ast::ast::{Expression, StaticMemberExpression};
    use oxc_ast_visit::{walk, Visit};

    struct Finder<'g> {
        global: &'g str,
        found: bool,
    }
    impl<'a> Visit<'a> for Finder<'_> {
        fn visit_static_member_expression(&mut self, member: &StaticMemberExpression<'a>) {
            if self.found {
                return;
            }
            if member.property.name == self.global {
                if let Expression::Identifier(object) = &member.object {
                    if object.name == "globalThis" {
                        self.found = true;
                        return;
                    }
                }
            }
            walk::walk_static_member_expression(self, member);
        }
    }
    let mut finder = Finder {
        global,
        found: false,
    };
    finder.visit_program(program);
    finder.found
}

/// Puts `import "<url>";` first in `program`. Its spans are emptied: the
/// statement has no origin in the source, and a span past the source's end
/// would fail the sourcemap builder.
fn prepend_side_effect_import<'a>(allocator: &'a Allocator, program: &mut Program<'a>, url: &str) {
    let src: &'a str = allocator.alloc_str(&format!("import {};", crate::json_string(url)));
    let parsed = Parser::new(allocator, src, SourceType::mjs()).parse();
    for mut stmt in parsed.program.body.into_iter().rev() {
        if let Statement::ImportDeclaration(decl) = &mut stmt {
            decl.span = oxc_span::SPAN;
            decl.source.span = oxc_span::SPAN;
        }
        program.body.insert(0, stmt);
    }
}

/// Expands `import.meta.glob`, dynamic-import-vars (``import(`./x/${v}.js`)``,
/// as the build path does) and `new URL("./asset", import.meta.url)` (to a
/// hoisted `?url` import). Returns whether any generated nodes were spliced in:
/// those have no source origin, so the module's sourcemap must be skipped.
fn expand_synthesized<'a>(
    allocator: &'a Allocator,
    path: &Path,
    opts: &CompileOptions,
    source_text: &str,
    program: &mut Program<'a>,
) -> bool {
    let dir = path.parent().unwrap_or(path);
    let mut synthesized = false;
    if scan(&F_IMPORT_META_GLOB, source_text) {
        let alias = |id: &str| {
            glob::string_alias(&opts.alias, id)
                .or_else(|| opts.glob_paths.as_ref().and_then(|g| (g.0)(path, id)))
        };
        glob::expand(allocator, path, opts.root.as_deref(), &alias, program);
        synthesized = true;
    }
    if scan(&F_IMPORT_PAREN, source_text) {
        synthesized |= glob::expand_dynamic_import_vars(allocator, dir, program, source_text);
    }
    // Vite's asset-import-meta-url applies to the client environment only
    // (`consumer === "client"`): on the server `new URL(.., import.meta.url)`
    // stays, resolved at run time against the module's own file.
    if !opts.ssr && source_text.contains("import.meta.url") {
        synthesized |= glob::expand_new_url_asset(allocator, dir, program, source_text);
    }
    synthesized
}

/// Vite's promotion (importAnalysis): an `acceptExports` list covering every
/// export the module has makes it fully self-accepting, so even a namespace or
/// dynamic importer hot-swaps through it. Vacuously true with no detectable
/// exports, as in Vite (its es-module-lexer list is empty for `export *` too).
fn promote_full_export_accept(hot: &mut HotAccept, program: &Program) {
    if let Some(accepted) = &hot.accepted_exports {
        if export_names(program).iter().all(|n| accepted.contains(n)) {
            hot.self_accepting = true;
        }
    }
}

/// Emits code and the raw JSON map, folded through any plugin `input_maps`.
fn codegen(
    program: &Program,
    path: &Path,
    opts: &CompileOptions,
    synthesized: bool,
    input_maps: &[InputMap<'_>],
) -> (String, Option<String>) {
    // Synthesized nodes carry generated-string spans; sourcemapping them panics
    // oxc's builder on out-of-range spans.
    let codegen_options = CodegenOptions {
        source_map_path: (opts.sourcemap && !synthesized).then(|| path.to_path_buf()),
        ..CodegenOptions::default()
    };
    let CodegenReturn { code, map, .. } =
        Codegen::new().with_options(codegen_options).build(program);

    let map_json = map.map(|oj_map| {
        let mut json = if input_maps.is_empty() {
            oj_map.to_json_string()
        } else {
            compose_input_maps(&oj_map, input_maps)
        };
        // to_json_string over-reserves ~4x and this String is retained per
        // module in every cache.
        json.shrink_to_fit();
        json
    });
    (code, map_json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn dev(path: &str, source: &str) -> Result<CompileOutput, CompileError> {
        compile_module(Path::new(path), source, &CompileOptions::dev(), None)
    }

    /// `emitted_check_needed` for `source` at `path`, off the parse and the
    /// semantic build the compile makes; the input must pass its own check.
    fn needs_check(path: &str, source: &str) -> bool {
        let allocator = Allocator::default();
        let source_type = SourceType::from_path(path).unwrap();
        let program = parse(&allocator, Path::new(path), source, source_type).unwrap();
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        assert!(semantic.diagnostics.is_empty(), "{source}");
        emitted_check_needed(source, &program, semantic.semantic.scoping())
    }

    // The constructs the input's own check lets through and the emitted
    // code's check is there for: each still reaches it.
    #[test]
    fn a_typescript_script_is_checked_as_the_module_it_runs_as() {
        // No import or export: the input was read as a sloppy script, and
        // every strict-mode rule is still to be applied.
        let rejected = [
            "++eval",
            "arguments = 1",
            "var let = 1",
            "var static = 1",
            "var yield = 1",
            "var implements = 1",
            "var interface = 1",
            "var package = 1",
            "var private = 1",
            "var protected = 1",
            "var public = 1",
            "var await = 1",
            "delete x",
        ];
        let strict_only = ["var a = 010", "var a = \"\\01\"", "if (a) function f() {}"];
        for source in rejected.iter().chain(&strict_only) {
            assert!(needs_check("/src/a.ts", source), "{source}");
            assert!(needs_check("/src/a.tsx", source), "{source}");
        }
        for source in rejected {
            assert!(dev("/src/a.ts", source).is_err(), "{source}");
            assert!(dev("/src/a.tsx", source).is_err(), "{source}");
        }
        assert!(dev("/src/a.ts", "with (a) {}").is_err());
        // A module was checked as one already.
        assert!(!needs_check("/src/a.ts", "export const a: number = 1;\n"));
        assert!(!needs_check(
            "/src/a.tsx",
            "export const x = <div.foo className=\"a\" />;\n"
        ));
        assert!(!needs_check(
            "/src/a.jsx",
            "export const x = <div className=\"a\" />;\n"
        ));
    }

    #[test]
    fn a_typescript_module_is_checked_for_what_the_checker_leaves_to_tsc() {
        // A name declared twice as a value, and an export of a name nothing
        // declares, are tsc's to reject in TypeScript; the lowered module
        // fails the browser's parser.
        for source in [
            "export {};\nfunction a() {}\nfunction a() {}\n",
            "export { nothing };\n",
        ] {
            assert!(needs_check("/src/a.ts", source), "{source}");
            assert!(dev("/src/a.ts", source).is_err(), "{source}");
        }
        // Overloads and a type beside a value are the declarations
        // TypeScript merges: still a compile, and only the overloads (two
        // value declarations) send it to the check.
        let overloads = "export function f(a: number): void;\nexport function f(a: unknown) {}\n";
        let type_and_value = "export type P = { n: number };\nexport const P = 1;\n";
        let interfaces = "interface I { a: 1 }\ninterface I { b: 2 }\nexport { I };\n";
        assert!(needs_check("/src/a.ts", overloads));
        assert!(!needs_check("/src/a.ts", type_and_value));
        assert!(!needs_check("/src/a.ts", interfaces));
        assert!(!needs_check(
            "/src/a.ts",
            "import { a } from \"./a\";\nexport { a };\n"
        ));
        let out = dev(
            "/src/a.ts",
            &format!("{overloads}{type_and_value}{interfaces}"),
        )
        .unwrap();
        assert!(out.code.contains("function f"), "{}", out.code);
    }

    #[test]
    fn a_jsx_tag_object_that_is_a_reserved_word_is_rejected() {
        for source in [
            "export const x = <import.met.url/>;",
            "export const x = <for.x />;",
            "export const x = < new.x />;",
            "export const x = <\u{a0}import.x\u{2003}/>;",
            "export const x = <typeof .x></typeof .x>;",
        ] {
            assert!(needs_check("/src/a.tsx", source), "{source}");
            assert!(needs_check("/src/a.jsx", source), "{source}");
            assert!(dev("/src/a.tsx", source).is_err(), "{source}");
            assert!(dev("/src/a.jsx", source).is_err(), "{source}");
        }
        assert!(!needs_check("/src/a.tsx", "export const x = <this.Foo />;"));
        assert!(dev("/src/a.tsx", "export const x = <this.Foo />;").is_ok());
        assert!(!needs_check(
            "/src/a.tsx",
            "export const x = (a: number) => a < Foo.x;"
        ));
        assert!(!needs_check(
            "/src/a.tsx",
            "export type T = Array<import(\"./a\").A>;"
        ));
    }

    #[test]
    fn a_duplicate_proto_attribute_goes_to_the_emitted_check() {
        // Two `__proto__` attributes lower to an object literal with two
        // `__proto__` keys, an early error JSX has no rule against; any
        // other attribute twice is an object literal's ordinary duplicate.
        let twice = "export const x = <a __proto__=\"1\" __proto__=\"2\" />;";
        assert!(needs_check("/src/a.tsx", twice));
        assert!(dev("/src/a.tsx", twice).is_err());
        assert!(dev("/src/a.jsx", twice).is_err());
        let once = "export const x = <a __proto__=\"1\" b=\"2\" b=\"3\" />;";
        assert!(needs_check("/src/a.tsx", once));
        assert!(dev("/src/a.tsx", once).is_ok());
        assert!(!needs_check(
            "/src/a.tsx",
            "export const x = <a b=\"2\" b=\"3\" />;"
        ));
    }

    #[test]
    fn a_jsx_attribute_octal_escape_goes_to_the_emitted_check() {
        // The checker exempts a JSX attribute's string from the strict-mode
        // octal rule; the lowered property is held to it like any literal.
        assert!(needs_check(
            "/src/a.tsx",
            "export const x = <a b=\"\\01\" />;"
        ));
        assert!(!needs_check(
            "/src/a.tsx",
            "export const x = <a b=\"\\x01\" />;"
        ));
    }

    #[test]
    fn stylex_compiles_before_typescript_and_reports_rules() {
        let plugin = oj_stylex::plugin::StylexPlugin::new(
            &serde_json::json!({}),
            Path::new("/app"),
            false,
            false,
        )
        .unwrap();
        let mut opts = CompileOptions::prod();
        opts.stylex = Some(Arc::new(plugin));
        let src = "import * as stylex from '@stylexjs/stylex';\n\
                   const styles = stylex.create({ root: { color: 'red' } });\n\
                   export const App = (p: { n: number }) => <div {...stylex.props(styles.root)} />;\n";
        let out = compile_module(Path::new("/app/src/App.tsx"), src, &opts, None).unwrap();
        assert!(!out.code.contains("stylex.create"), "{}", out.code);
        assert!(out.code.contains("x1e2nbdu"), "{}", out.code);
        assert!(!out.code.contains(": number"), "TypeScript still stripped");
        assert_eq!(out.stylex_rules.len(), 1);
        assert_eq!(&*out.stylex_rules[0].ltr, ".x1e2nbdu{color:red}");

        // Off the plugin's gate (no import source), the module is untouched.
        let plain = compile_module(
            Path::new("/app/src/b.ts"),
            "export const x = 1;\n",
            &opts,
            None,
        )
        .unwrap();
        assert!(plain.stylex_rules.is_empty());
    }

    #[test]
    fn defines_apply_after_jsx_transform_without_reference_id_panic() {
        // The JSX/TS transform introduces IdentifierReferences without
        // reference_ids, which ReplaceGlobalDefines reads: scoping must be
        // rebuilt on the transformed program or this panics.
        let src = r#"
export function App() {
  return <div className={import.meta.env.DEV ? "dev" : "prod"}>{import.meta.env.MODE}</div>;
}
"#;
        let out = compile_module(Path::new("App.tsx"), src, &CompileOptions::prod(), None).unwrap();
        assert!(
            out.code.contains("false"),
            "import.meta.env.DEV -> false: {}",
            out.code
        );
        assert!(
            out.code.contains("production"),
            "MODE -> production: {}",
            out.code
        );
    }

    #[test]
    fn enum_declarations_compile() {
        // oxc's TS enum transform panics without with_enum_eval(true).
        let src = "export enum Dir { Up, Down }\nexport const d = Dir.Up;";
        let out = compile_module(Path::new("e.ts"), src, &CompileOptions::prod(), None).unwrap();
        assert!(!out.code.is_empty(), "{}", out.code);
    }

    const APP_TSX: &str = r#"
interface Props { label: string }

export function Counter({ label }: Props) {
  const [n, setN] = React.useState<number>(0);
  return <button onClick={() => setN(n + 1)}>{label}: {n}</button>;
}

import React from "react";
"#;

    #[test]
    fn strips_types_and_uses_automatic_runtime_in_prod() {
        let out = compile(Path::new("App.tsx"), APP_TSX, &CompileOptions::prod()).unwrap();
        assert!(!out.code.contains("interface"), "types must be stripped");
        assert!(!out.code.contains("<button"), "JSX must be transformed");
        assert!(
            out.code.contains("react/jsx-runtime"),
            "prod uses the automatic runtime:\n{}",
            out.code
        );
        assert!(out.map_json.is_some());
    }

    #[test]
    fn dev_uses_jsx_dev_runtime_and_instruments_fast_refresh() {
        let out = compile(Path::new("App.tsx"), APP_TSX, &CompileOptions::dev()).unwrap();
        assert!(
            out.code.contains("react/jsx-dev-runtime"),
            "dev uses jsxDEV:\n{}",
            out.code
        );
        assert!(
            out.code.contains("$RefreshReg$"),
            "components must be registered for Fast Refresh:\n{}",
            out.code
        );
        assert!(
            out.code.contains("$RefreshSig$"),
            "hook users must be signed for Fast Refresh:\n{}",
            out.code
        );
    }

    #[test]
    fn reports_parse_errors_instead_of_panicking() {
        let err = compile(
            Path::new("Broken.tsx"),
            "const = <div>;",
            &CompileOptions::dev(),
        )
        .unwrap_err();
        assert!(matches!(err, CompileError::Parse { .. }));
    }

    #[test]
    fn dev_compile_expands_dynamic_import_vars() {
        // import(`./x/${v}.js`) must expand in dev as it does in `oj build`.
        let dir = std::env::temp_dir().join(format!("oj-dynimport-{}", std::process::id()));
        let loc = dir.join("locales");
        std::fs::create_dir_all(&loc).unwrap();
        std::fs::write(loc.join("en.json"), "{}").unwrap();
        std::fs::write(loc.join("fr.json"), "{}").unwrap();
        let src = "export const load = (l) => import(`./locales/${l}.json`);\n";
        let out = compile(&dir.join("main.js"), src, &CompileOptions::dev()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            out.code.contains("./locales/en.json"),
            "dyn-import-var must expand in dev:\n{}",
            out.code
        );
        assert!(out.code.contains("./locales/fr.json"), "{}", out.code);
        assert!(
            out.code.contains("case "),
            "expanded to a switch over matches:\n{}",
            out.code
        );
    }

    #[test]
    fn dev_compile_rewrites_new_url_import_meta_url() {
        // new URL("./x", import.meta.url) -> a hoisted ?url asset import ref.
        let src = "export const w = new URL(\"./worker.js\", import.meta.url);\n";
        let out = compile(std::path::Path::new("m.js"), src, &CompileOptions::dev()).unwrap();
        assert!(
            out.code.contains("__oj_url_0"),
            "rewritten to hoisted asset ref:\n{}",
            out.code
        );
        assert!(
            out.code.contains("worker.js?url"),
            "hoisted ?url import:\n{}",
            out.code
        );
        assert!(
            !out.code.contains("new URL(\"./worker.js\""),
            "original literal replaced:\n{}",
            out.code
        );
    }

    // The dev server's root reaches the glob expansion of every compile, SSR
    // included: Vite's toAbsoluteGlob resolves `/` patterns from
    // `config.root`, so a server module's root-absolute glob finds its file.
    #[test]
    fn a_compile_resolves_root_absolute_globs_from_its_root() {
        let root =
            std::env::temp_dir().join(format!("oj-compile-root-glob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/lib")).unwrap();
        std::fs::write(root.join("src/lib/target.server.ts"), "export const t = 1;").unwrap();
        let src = "export const load = () => import.meta.glob('/src/lib/target.server.ts')['/src/lib/target.server.ts'];\n";
        let opts = CompileOptions {
            ssr: true,
            root: Some(root.clone()),
            ..CompileOptions::dev()
        };
        let out = compile_module(&root.join("src/routes/page.ts"), src, &opts, None).unwrap();
        assert!(
            out.code.contains(
                r#""/src/lib/target.server.ts": () => import("../lib/target.server.ts")"#
            ),
            "{}",
            out.code
        );
        assert!(!out.code.contains("import.meta.glob"), "{}", out.code);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fast_refresh_only_in_dev_with_refresh_enabled() {
        let prod = compile(Path::new("C.tsx"), APP_TSX, &CompileOptions::prod()).unwrap();
        assert!(!prod.has_refresh_registrations());
        let dev_no_refresh = compile_module(
            Path::new("C.tsx"),
            APP_TSX,
            &CompileOptions {
                dev: true,
                refresh: false,
                sourcemap: false,
                ssr: false,
                jsx: JsxConfig::default(),
                class_field_set_semantics: None,
                verbatim_module_syntax: None,
                env: None,
                root: None,
                alias: Arc::from([]),
                glob_paths: None,
                stylex: None,
                source_tags: None,
            },
            None,
        )
        .unwrap();
        assert!(!dev_no_refresh.has_refresh_registrations());
        assert!(
            dev_no_refresh.code.contains("jsx-dev-runtime"),
            "dev runtime regardless of refresh"
        );
    }

    #[test]
    fn rejects_unsupported_file_types() {
        let err = compile(Path::new("styles.css"), "body{}", &CompileOptions::prod()).unwrap_err();
        assert!(
            matches!(err, CompileError::UnsupportedFileType(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn jsx_import_source_from_config_and_pragma_comment() {
        let src = "export const A = () => <div>hi</div>;\n";
        let mut opts = CompileOptions::prod();
        opts.jsx.import_source = Some("preact".into());
        let out = compile_module(Path::new("A.tsx"), src, &opts, None).unwrap();
        assert!(
            out.imports.iter().any(|i| i == "preact/jsx-runtime"),
            "{:?}",
            out.imports
        );
        assert!(!out.code.contains("\"react/jsx-runtime\""), "{}", out.code);

        // Dev uses the dev runtime of the same source.
        let mut dev = CompileOptions::dev();
        dev.jsx.import_source = Some("@emotion/react".into());
        let out = compile_module(Path::new("A.tsx"), src, &dev, None).unwrap();
        assert!(
            out.imports
                .iter()
                .any(|i| i == "@emotion/react/jsx-dev-runtime"),
            "{:?}",
            out.imports
        );

        // A file pragma wins over the config (oxc reads leading comments).
        let pragma = format!("/** @jsxImportSource solid-js */\n{src}");
        let out = compile_module(Path::new("A.tsx"), &pragma, &opts, None).unwrap();
        assert!(
            out.imports.iter().any(|i| i == "solid-js/jsx-runtime"),
            "{:?}",
            out.imports
        );
    }

    #[test]
    fn classic_runtime_uses_configured_pragma() {
        let src = "import { h, Fragment } from 'preact';\nexport const A = () => <><b>x</b></>;\n";
        let mut opts = CompileOptions::prod();
        opts.jsx = JsxConfig {
            runtime: Some("classic".into()),
            import_source: None,
            pragma: Some("h".into()),
            pragma_frag: Some("Fragment".into()),
        };
        let out = compile_module(Path::new("A.tsx"), src, &opts, None).unwrap();
        assert!(out.code.contains("h(Fragment"), "{}", out.code);
        assert!(out.code.contains("h(\"b\""), "{}", out.code);
        assert!(
            !out.imports.iter().any(|i| i.contains("jsx-runtime")),
            "{:?}",
            out.imports
        );
    }

    #[test]
    fn sourcemap_toggle_and_inline_map_helper() {
        let no_map = compile_module(
            Path::new("a.ts"),
            "export const x = 1;",
            &CompileOptions {
                dev: false,
                refresh: false,
                sourcemap: false,
                ssr: false,
                jsx: JsxConfig::default(),
                class_field_set_semantics: None,
                verbatim_module_syntax: None,
                env: None,
                root: None,
                alias: Arc::from([]),
                glob_paths: None,
                stylex: None,
                source_tags: None,
            },
            None,
        )
        .unwrap();
        assert!(no_map.map_json.is_none());
        assert_eq!(no_map.code_with_inline_map(), no_map.code);

        let with_map = compile(
            Path::new("a.ts"),
            "export const x = 1;",
            &CompileOptions::prod(),
        )
        .unwrap();
        assert!(with_map.map_json.is_some());
        assert!(with_map
            .code_with_inline_map()
            .contains("sourceMappingURL="));
    }
}
