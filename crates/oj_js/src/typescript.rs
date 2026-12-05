// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! TypeScript modules of the app's own that the engine loads (a plugins
//! module's `.ts` helper), with their types stripped, as Node 24 loads them.
//! node_modules is left to the npm loader, which refuses TypeScript there as
//! Node does.

use std::path::Path;

use oxc_allocator::Allocator;
use oxc_codegen::Codegen;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use oxc_transformer::TransformOptions;
use oxc_transformer::Transformer;

/// Whether `path` is a `.ts` or `.mts` module outside node_modules.
pub(crate) fn is_own_typescript(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts" | "mts")
    ) && !path.components().any(|c| c.as_os_str() == "node_modules")
}

/// `source` with its types stripped (enums and namespaces lowered too, which
/// Node's own stripping refuses), as JavaScript.
pub(crate) fn strip_types(path: &Path, source: &str) -> Result<String, String> {
    let source_type = SourceType::from_path(path)
        .unwrap_or_else(|_| SourceType::ts())
        .with_module(true);
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return Err(messages(path, &parsed.diagnostics));
    }
    let mut program = parsed.program;
    let semantic = SemanticBuilder::new()
        .with_enum_eval(true)
        .with_check_syntax_error(true)
        .build(&program);
    if !semantic.diagnostics.is_empty() {
        return Err(messages(path, &semantic.diagnostics));
    }
    let scoping = semantic.semantic.into_scoping();
    let options = TransformOptions::default();
    let transformed =
        Transformer::new(&allocator, path, &options).build_with_scoping(scoping, &mut program);
    if !transformed.diagnostics.is_empty() {
        return Err(messages(path, &transformed.diagnostics));
    }
    Ok(Codegen::new().build(&program).code)
}

fn messages<D: std::fmt::Display>(path: &Path, diagnostics: &[D]) -> String {
    let lines: Vec<String> = diagnostics.iter().map(|d| d.to_string()).collect();
    format!("{}: {}", path.display(), lines.join("; "))
}
