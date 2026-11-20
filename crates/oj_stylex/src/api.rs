//! Public transform surface (design-core.md §3): the memchr pre-gate, the
//! splice compile (CLI/harness/rolldown), and the AST compile (oj dev path).

use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::Program;
use oxc_parser::Parser;
use oxc_span::SourceType;

use crate::errors::StylexError;
use crate::eval::value::JsObjectMap;
use crate::imports::{ImportTable, scan_imports};
use crate::module_resolution::FsProvider;
use crate::options::ResolvedOptions;
use crate::rules::StylexRule;
use crate::state::CompileState;
use crate::transform::ast_backend::apply_plan;
use crate::transform::visitor::{Emit, transform_module};

pub struct FileContext<'s> {
    /// Absolute path the source pretends to live at.
    pub filename: &'s Path,
    pub source_text: &'s str,
    /// process.cwd() equivalent; pins `$$css` debug-string derivation.
    pub cwd: &'s Path,
}

#[derive(Debug)]
pub struct SourceCompileResult {
    pub code: String,
    pub map: Option<String>,
    pub rules: Vec<StylexRule>,
    pub modified: bool,
    /// (var name, compiled namespaces) per create call, pre-DCE, in order.
    pub create_objects: Vec<(Option<String>, std::sync::Arc<JsObjectMap>)>,
}

/// What [`transform_source_in_with_map`] renders into `SourceCompileResult::map`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapMode {
    Off,
    /// Mappings and `sources` only; the consumer supplies `sourcesContent`.
    Mappings,
    WithContent,
}

/// A splice compile's generated-to-original positions: its sourcemap before
/// any serialization.
#[derive(Debug)]
pub struct SourceMappings {
    filename: String,
    tokens: Box<[oxc_sourcemap::Token]>,
}

impl SourceMappings {
    /// The v3 sourcemap over these positions, inlining `source_text` (the
    /// original) when given.
    pub fn to_sourcemap<'a>(
        &'a self,
        source_text: Option<&'a str>,
    ) -> oxc_sourcemap::SourceMap<'a> {
        oxc_sourcemap::SourceMap::new(
            Some(self.filename.as_str().into()),
            Vec::new(),
            None,
            vec![self.filename.as_str().into()],
            vec![source_text.map(Into::into)],
            self.tokens.clone(),
            None,
        )
    }
}

pub fn might_contain_stylex(source: &str, options: &ResolvedOptions) -> bool {
    options.pre_gate().scan(source).is_some()
}

/// `None` = pre-gate skip (the file cannot reference any stylex import source).
pub fn transform_source(
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
) -> Result<Option<SourceCompileResult>, StylexError> {
    let allocator = Allocator::default();
    transform_source_in(&allocator, ctx, options, fs)
}

/// [`transform_source`] parsing into the caller's arena (reusable across jobs
/// via `reset()` — nothing in the result borrows it).
pub fn transform_source_in(
    allocator: &Allocator,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
) -> Result<Option<SourceCompileResult>, StylexError> {
    transform_source_mapped_in(allocator, ctx, options, fs, false)
}

/// [`transform_source_in`] that also builds a v3 sourcemap; emitted text is
/// byte-identical either way, so the map stays opt-in.
pub fn transform_source_mapped_in(
    allocator: &Allocator,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
    want_map: bool,
) -> Result<Option<SourceCompileResult>, StylexError> {
    let mode = if want_map {
        MapMode::WithContent
    } else {
        MapMode::Off
    };
    transform_source_in_with_map(allocator, ctx, options, fs, mode)
}

/// [`transform_source_mapped_in`] with the map's content policy chosen by the caller.
pub fn transform_source_in_with_map(
    allocator: &Allocator,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
    map_mode: MapMode,
) -> Result<Option<SourceCompileResult>, StylexError> {
    let want_mappings = map_mode != MapMode::Off;
    let Some((mut result, mappings)) =
        transform_source_with_mappings(allocator, ctx, options, fs, want_mappings)?
    else {
        return Ok(None);
    };
    result.map = mappings.map(|mappings| {
        mappings
            .to_sourcemap((map_mode == MapMode::WithContent).then_some(ctx.source_text))
            .to_json_string()
    });
    Ok(Some(result))
}

/// [`transform_source_in`] with the splice positions left unserialized
/// (`SourceCompileResult::map` stays `None`): a consumer that composes maps
/// reads them without a JSON round trip.
pub fn transform_source_with_mappings(
    allocator: &Allocator,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
    want_mappings: bool,
) -> Result<Option<(SourceCompileResult, Option<SourceMappings>)>, StylexError> {
    let Some(sx_hit) = options.pre_gate().scan(ctx.source_text) else {
        return Ok(None);
    };
    let program = {
        let _t = crate::timings::start(crate::timings::Stage::Parse);
        parse_program(allocator, ctx.source_text, &ctx.filename.to_string_lossy())?
    };
    splice_parsed(&program, sx_hit, ctx, options, fs, want_mappings).map(Some)
}

/// [`transform_source_with_mappings`] over the caller's parse: `program` must
/// be what [`parse_program`] makes of `ctx.source_text`.
pub fn transform_parsed_source(
    program: &Program<'_>,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
    want_mappings: bool,
) -> Result<Option<(SourceCompileResult, Option<SourceMappings>)>, StylexError> {
    let Some(sx_hit) = options.pre_gate().scan(ctx.source_text) else {
        return Ok(None);
    };
    splice_parsed(program, sx_hit, ctx, options, fs, want_mappings).map(Some)
}

fn splice_parsed(
    program: &Program<'_>,
    sx_hit: bool,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
    want_mappings: bool,
) -> Result<(SourceCompileResult, Option<SourceMappings>), StylexError> {
    let Some(imports) = scan_unless_dormant(program, sx_hit, options)? else {
        return Ok((
            SourceCompileResult {
                code: ctx.source_text.to_string(),
                map: None,
                rules: Vec::new(),
                modified: false,
                create_objects: Vec::new(),
            },
            None,
        ));
    };
    let filename = ctx.filename.to_string_lossy().replace('\\', "/");
    let filename_for_map = want_mappings.then(|| filename.clone());
    let mut state = CompileState::build_with_imports(
        program,
        options,
        Some(filename),
        ctx.cwd.to_string_lossy().replace('\\', "/"),
        imports,
    );
    let out = {
        let _t = crate::timings::start(crate::timings::Stage::Transform);
        transform_module(
            program,
            ctx.source_text,
            &mut state,
            fs,
            Emit::Splice,
            want_mappings,
        )?
    };
    let mappings = out.splice_map.as_ref().map(|map| SourceMappings {
        filename: filename_for_map.unwrap_or_default(),
        tokens: map
            .tokens
            .iter()
            .map(|&(dst_line, dst_col, src_line, src_col)| {
                oxc_sourcemap::Token::new(dst_line, dst_col, src_line, src_col, Some(0), None)
            })
            .collect(),
    });
    Ok((
        SourceCompileResult {
            code: out.code,
            map: None,
            rules: state.rules,
            modified: out.modified,
            create_objects: out.create_objects,
        },
        mappings,
    ))
}

/// [`transform_source`] that also returns the fs-dependency log the cache
/// needs (crate::cache); recording costs one package.json read per hit dir.
pub fn transform_source_with_dep_log(
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
) -> Result<(Option<SourceCompileResult>, crate::cache::DepLog), StylexError> {
    let allocator = Allocator::default();
    transform_source_with_dep_log_in(&allocator, ctx, options, fs)
}

/// [`transform_source_with_dep_log`] in the caller's arena (see
/// [`transform_source_in`]).
pub fn transform_source_with_dep_log_in(
    allocator: &Allocator,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
) -> Result<(Option<SourceCompileResult>, crate::cache::DepLog), StylexError> {
    let recorder = crate::cache::RecordingFs::new(fs, ctx.cwd);
    let result = transform_source_in(allocator, ctx, options, &recorder)?;
    Ok((result, recorder.into_log()))
}

/// AST-backend result: rules plus whether the caller's program was mutated
/// (for a rules-only compile, whether the full compile would rewrite it for
/// anything but a `rewriteAliases` import source).
#[derive(Debug, Default)]
pub struct CompileResult {
    pub modified: bool,
    pub rules: Vec<StylexRule>,
    /// (var name, compiled namespaces) per create call, pre-DCE, in order.
    pub create_objects: Vec<(Option<String>, std::sync::Arc<JsObjectMap>)>,
}

/// oj dev path: mutates the caller's AST in place; the program must be the
/// parse of `ctx.source_text` (synthesized-node spans point into it).
pub fn transform_program<'a>(
    allocator: &'a Allocator,
    program: &mut Program<'a>,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
) -> Result<CompileResult, StylexError> {
    match options.pre_gate().scan(ctx.source_text) {
        Some(sx_hit) => compile_program(allocator, program, sx_hit, ctx, options, fs),
        None => Ok(CompileResult::default()),
    }
}

/// [`transform_program`] of a source the pre-gate let through, its scan
/// having found `sx_hit`.
pub(crate) fn compile_program<'a>(
    allocator: &'a Allocator,
    program: &mut Program<'a>,
    sx_hit: bool,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
) -> Result<CompileResult, StylexError> {
    let Some(imports) = scan_unless_dormant(program, sx_hit, options)? else {
        return Ok(CompileResult {
            modified: false,
            rules: Vec::new(),
            create_objects: Vec::new(),
        });
    };
    let filename = ctx.filename.to_string_lossy().replace('\\', "/");
    let cwd = ctx.cwd.to_string_lossy().replace('\\', "/");
    // Read-only analysis at a shorter reborrow (the AST is covariant over
    // the arena lifetime) yields an owned plan; the mutation follows.
    let (plan, modified, rules, create_objects) = {
        let program_ref: &Program<'_> = &*program;
        let mut state =
            CompileState::build_with_imports(program_ref, options, Some(filename), cwd, imports);
        let out = {
            let _t = crate::timings::start(crate::timings::Stage::Transform);
            transform_module(
                program_ref,
                ctx.source_text,
                &mut state,
                fs,
                Emit::Plan,
                false,
            )?
        };
        (out.plan, out.modified, state.rules, out.create_objects)
    };
    {
        let _t = crate::timings::start(crate::timings::Stage::ApplyPlan);
        apply_plan(allocator, program, plan)?;
    }
    Ok(CompileResult {
        modified,
        rules,
        create_objects,
    })
}

/// [`transform_source_in`] for callers that read only the rules: `rules`,
/// `create_objects` and the error are the full compile's, and nothing that
/// only shapes its output JS runs. `modified` is the full compile's but for
/// the `rewriteAliases` import rewrites, which are not worked out: a file
/// whose only rewrite is one reports `false`. `None` = pre-gate skip.
pub fn transform_source_rules_in(
    allocator: &Allocator,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
) -> Result<Option<CompileResult>, StylexError> {
    let Some(sx_hit) = options.pre_gate().scan(ctx.source_text) else {
        return Ok(None);
    };
    let filename = ctx.filename.to_string_lossy().replace('\\', "/");
    let program = {
        let _t = crate::timings::start(crate::timings::Stage::Parse);
        parse_program(allocator, ctx.source_text, &filename)?
    };
    compile_rules(&program, sx_hit, ctx, options, fs).map(Some)
}

/// [`transform_program`] for callers that read only the rules, as
/// [`transform_source_rules_in`] is to [`transform_source_in`]; the program
/// stays as parsed.
pub fn transform_program_rules(
    program: &Program<'_>,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
) -> Result<CompileResult, StylexError> {
    match options.pre_gate().scan(ctx.source_text) {
        Some(sx_hit) => compile_rules(program, sx_hit, ctx, options, fs),
        None => Ok(CompileResult::default()),
    }
}

/// [`transform_program_rules`] of a source the pre-gate let through, its
/// scan having found `sx_hit`.
pub(crate) fn compile_rules(
    program: &Program<'_>,
    sx_hit: bool,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
) -> Result<CompileResult, StylexError> {
    let Some(imports) = scan_unless_dormant(program, sx_hit, options)? else {
        return Ok(CompileResult::default());
    };
    let filename = ctx.filename.to_string_lossy().replace('\\', "/");
    let cwd = ctx.cwd.to_string_lossy().replace('\\', "/");
    let mut state =
        CompileState::build_with_imports(program, options, Some(filename), cwd, imports);
    let out = {
        let _t = crate::timings::start(crate::timings::Stage::Transform);
        transform_module(
            program,
            ctx.source_text,
            &mut state,
            fs,
            Emit::RulesOnly,
            false,
        )?
    };
    Ok(CompileResult {
        modified: out.modified,
        rules: state.rules,
        create_objects: out.create_objects,
    })
}

/// [`transform_program`] with the cache's fs-dependency log, mirroring
/// [`transform_source_with_dep_log`].
pub fn transform_program_with_dep_log<'a>(
    allocator: &'a Allocator,
    program: &mut Program<'a>,
    ctx: &FileContext<'_>,
    options: &ResolvedOptions,
    fs: &dyn FsProvider,
) -> Result<(CompileResult, crate::cache::DepLog), StylexError> {
    let recorder = crate::cache::RecordingFs::new(fs, ctx.cwd);
    let result = transform_program(allocator, program, ctx, options, &recorder)?;
    Ok((result, recorder.into_log()))
}

// Dormant (`None`): no stylex binding, no possible sx prop (it compiles with no
// import at all), and no `rewriteAliases` (rewrites imports with no binding).
fn scan_unless_dormant(
    program: &Program<'_>,
    sx_hit: bool,
    options: &ResolvedOptions,
) -> Result<Option<ImportTable>, StylexError> {
    let _t = crate::timings::start(crate::timings::Stage::ImportScan);
    let imports = scan_imports(program, options)?;
    Ok((options.rewrite_aliases || sx_hit || !imports.is_dormant()).then_some(imports))
}

// The oracle parses every file with the typescript+jsx plugins regardless of
// extension (`input.js` with `f<T>(0)` is a generic call, not comparisons).
pub fn parse_program<'a>(
    allocator: &'a Allocator,
    source: &'a str,
    _filename: &str,
) -> Result<Program<'a>, StylexError> {
    let ret = Parser::new(allocator, source, SourceType::tsx()).parse();
    if !ret.fatal_error && !ret.diagnostics.has_errors() {
        return Ok(ret.program);
    }
    let detail = ret
        .diagnostics
        .errors()
        .next()
        .map(|d| d.message.to_string())
        .unwrap_or_else(|| "unknown parse error".to_string());
    Err(StylexError::parse_error(&detail))
}

/// The module printed as @stylexjs/unplugin prints it. Vite runs the
/// plugin's `babel.transformAsync` over every module that imports StyleX
/// and hands on babel's print, and @babel/generator writes an expression's
/// parentheses only where the grammar needs them: a source's
/// `cond ? ((...a) => x) : y` loses the arrow's, so Vite's own transform
/// after it sees none. oj's compiler splices the source and keeps them, and
/// oxc's parser marks a parenthesized function (`pife`), so every later
/// print kept them, through esbuild's minify to the chunk (Lovable's
/// drawer). Parsed as TSX, as the compiler parses; the map, reprinted text
/// to `source`, as JSON.
pub fn reprint_as_babel(source: &str, filename: &str) -> Result<(String, String), StylexError> {
    use oxc_ast::ast::{ArrowFunctionExpression, Function};
    use oxc_ast_visit::{VisitMut, walk_mut};
    use oxc_codegen::{Codegen, CodegenOptions};
    use oxc_parser::ParseOptions;
    use oxc_syntax::scope::ScopeFlags;

    struct ClearPife;
    impl<'a> VisitMut<'a> for ClearPife {
        fn visit_function(&mut self, it: &mut Function<'a>, flags: ScopeFlags) {
            it.pife = false;
            walk_mut::walk_function(self, it, flags);
        }
        fn visit_arrow_function_expression(&mut self, it: &mut ArrowFunctionExpression<'a>) {
            it.pife = false;
            walk_mut::walk_arrow_function_expression(self, it);
        }
    }

    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, source, SourceType::tsx())
        .with_options(ParseOptions {
            preserve_parens: false,
            ..ParseOptions::default()
        })
        .parse();
    if ret.fatal_error || ret.diagnostics.has_errors() {
        let detail = ret
            .diagnostics
            .errors()
            .next()
            .map(|d| d.message.to_string())
            .unwrap_or_else(|| "unknown parse error".to_string());
        return Err(StylexError::parse_error(&detail));
    }
    let mut program = ret.program;
    ClearPife.visit_program(&mut program);
    let out = Codegen::new()
        .with_options(CodegenOptions {
            source_map_path: Some(std::path::PathBuf::from(filename)),
            ..CodegenOptions::default()
        })
        .build(&program);
    let map = out.map.map(|m| m.to_json_string()).unwrap_or_default();
    Ok((out.code, map))
}

#[cfg(test)]
mod reprint_tests {
    use super::reprint_as_babel;

    #[test]
    fn source_parentheses_around_functions_go_as_babel_drops_them() {
        let (code, map) = reprint_as_babel(
            "const r = typeof c === \"function\" ? ((...a: unknown[]) => <>{a}</>) : <>{c}</>;\nconst f = (function () {})();\nconst g = (() => 1)();\nconst h = (x) => ({ x });\n",
            "/app/src/p.tsx",
        )
        .unwrap();
        assert!(!code.contains("((...a"), "{code}");
        // Parentheses the grammar needs stay; a function expression called
        // in an initializer needs none (babel prints `function() {}()` too).
        assert!(code.contains("function() {}()"), "{code}");
        assert!(code.contains("(() => 1)()"), "{code}");
        assert!(code.contains("({ x })"), "{code}");
        assert!(map.contains("\"mappings\""), "{map}");
    }
}
