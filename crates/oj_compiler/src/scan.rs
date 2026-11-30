use crate::bundle;
use memchr::memmem::Finder;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, ImportExpression, Program, Statement, StringLiteral};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::{SourceType, Span};
use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

// SIMD substring finders (memchr), built once: cheap gates before expensive
// transforms, shared with `bundle.rs`.
pub(crate) static F_IMPORT_META_ENV: LazyLock<Finder<'static>> =
    LazyLock::new(|| Finder::new("import.meta.env"));

pub(crate) static F_IMPORT_META_GLOB: LazyLock<Finder<'static>> =
    LazyLock::new(|| Finder::new("import.meta.glob"));

pub(crate) static F_IMPORT_PAREN: LazyLock<Finder<'static>> =
    LazyLock::new(|| Finder::new("import("));

pub(crate) static F_IMPORT: LazyLock<Finder<'static>> = LazyLock::new(|| Finder::new("import"));

pub(crate) static F_EXPORT: LazyLock<Finder<'static>> = LazyLock::new(|| Finder::new("export"));

/// True if `source` contains the needle, via the SIMD memmem finder.
pub(crate) fn scan(finder: &Finder<'static>, source: &str) -> bool {
    finder.find(source.as_bytes()).is_some()
}

/// Appends `s` as a JSON string literal, escaped as serde_json prints one
/// (the two delimiters and the control characters, nothing else), without
/// the `Value` such a print used to go through.
pub(crate) fn push_json_string(out: &mut String, s: &str) {
    out.reserve(s.len() + 2);
    out.push('"');
    let mut plain = 0;
    for (i, byte) in s.bytes().enumerate() {
        let escape: &str = match byte {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x08 => "\\b",
            0x0c => "\\f",
            0..=0x1f => "",
            _ => continue,
        };
        out.push_str(&s[plain..i]);
        if escape.is_empty() {
            out.push_str("\\u00");
            out.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
            out.push(char::from(b"0123456789abcdef"[usize::from(byte & 0xf)]));
        } else {
            out.push_str(escape);
        }
        plain = i + 1;
    }
    out.push_str(&s[plain..]);
    out.push('"');
}

/// `s` as a JSON string literal (see [`push_json_string`]).
pub(crate) fn json_string(s: &str) -> String {
    let mut out = String::new();
    push_json_string(&mut out, s);
    out
}

/// Runs `f` on the parsed module; empty when the path has no JS/TS type or the
/// parser panicked (recoverable syntax errors still yield a program).
fn with_program<T: Default>(source_text: &str, path: &Path, f: impl FnOnce(&Program) -> T) -> T {
    let Ok(source_type) = SourceType::from_path(path) else {
        return T::default();
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source_text, source_type).parse();
    if parsed.fatal_error {
        return T::default();
    }
    f(&parsed.program)
}

pub fn exports(source_text: &str, path: &Path) -> Vec<String> {
    with_program(source_text, path, export_names)
}

pub(crate) fn export_names(program: &Program<'_>) -> Vec<String> {
    let mut names = Vec::new();
    for stmt in &program.body {
        match stmt {
            Statement::ExportDeclaration(decl) => {
                names.extend(bundle::binding_names(&decl.declaration));
            }
            Statement::ExportNamedDeclaration(decl) => {
                names.extend(
                    decl.specifiers
                        .iter()
                        .map(|s| bundle::export_name(&s.exported)),
                );
            }
            Statement::ExportFromDeclaration(decl) => {
                names.extend(
                    decl.specifiers
                        .iter()
                        .map(|s| bundle::export_name(&s.exported)),
                );
            }
            Statement::ExportAllDeclaration(decl) => {
                if let Some(exported) = &decl.exported {
                    names.push(bundle::export_name(exported));
                }
            }
            Statement::ExportDefaultDeclaration(_) => names.push("default".to_string()),
            _ => {}
        }
    }
    names
}

/// Static import/export-from specifiers, in source order (deduped). Used to
/// pre-resolve a module's imports before a plugin transform so a plugin's
/// `this.resolve` is a local lookup instead of a per-import host round-trip.
pub fn imports(source_text: &str, path: &Path) -> Vec<String> {
    with_program(source_text, path, |program| {
        let mut seen = HashSet::new();
        program
            .body
            .iter()
            .filter_map(|stmt| match stmt {
                Statement::ImportDeclaration(decl) => Some(crate::lit_str(decl.source.value)),
                Statement::ExportAllDeclaration(decl) => Some(crate::lit_str(decl.source.value)),
                _ => None,
            })
            .filter(|s| seen.insert(*s))
            .map(str::to_string)
            .collect()
    })
}

/// The specifier rewrites one parse found: byte spans of the quoted literals
/// (quotes included) and the replacement specifier for each, kept instead of
/// the rewritten file so a caller can memoize the parse without retaining the
/// output bytes ([`SpecifierEdits::apply`] is a linear splice). The spans are
/// offsets into the EXACT source the parse saw; apply to anything else and
/// the splice lands mid-token, so a memo must key on the source bytes.
#[derive(Debug, PartialEq)]
pub struct SpecifierEdits(Vec<(u32, u32, String)>);

impl SpecifierEdits {
    /// Splices the replacements over `source_text`'s literals, every other
    /// byte kept: a pre-bundled dep is too large to reprint per request.
    pub fn apply(&self, source_text: &str) -> String {
        let mut out = String::with_capacity(source_text.len() + self.0.len() * 16);
        let mut last = 0;
        for (start, end, spec) in &self.0 {
            out.push_str(&source_text[last..*start as usize]);
            push_json_string(&mut out, spec);
            last = *end as usize;
        }
        out.push_str(&source_text[last..]);
        out
    }
}

/// Finds every static import/export-from source and string-literal dynamic
/// `import()` specifier that `rewrite` answers for, as splice-ready
/// [`SpecifierEdits`]. `None` when nothing matched or the source does not
/// parse.
pub fn specifier_edits(
    source_text: &str,
    path: &Path,
    mut rewrite: impl FnMut(&str) -> Option<String>,
) -> Option<SpecifierEdits> {
    let mut edits = with_program(source_text, path, |program| {
        let mut found = EditCollector {
            rewrite: &mut rewrite,
            edits: Vec::new(),
        };
        for stmt in &program.body {
            match stmt {
                Statement::ImportDeclaration(decl) => found.literal(&decl.source),
                Statement::ExportFromDeclaration(decl) => found.literal(&decl.source),
                Statement::ExportAllDeclaration(decl) => found.literal(&decl.source),
                _ => {}
            }
        }
        if scan(&F_IMPORT_PAREN, source_text) {
            found.visit_program(program);
        }
        found.edits
    });
    if edits.is_empty() {
        return None;
    }
    edits.sort_unstable_by_key(|(span, _)| span.start);
    Some(SpecifierEdits(
        edits
            .into_iter()
            .map(|(span, spec)| (span.start, span.end, spec))
            .collect(),
    ))
}

/// [`specifier_edits`] applied in place: the one-shot form.
pub fn rewrite_specifiers(
    source_text: &str,
    path: &Path,
    rewrite: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    Some(specifier_edits(source_text, path, rewrite)?.apply(source_text))
}

struct EditCollector<'r> {
    rewrite: &'r mut dyn FnMut(&str) -> Option<String>,
    edits: Vec<(Span, String)>,
}

impl EditCollector<'_> {
    fn literal(&mut self, lit: &StringLiteral) {
        if let Some(spec) = (self.rewrite)(crate::lit_str(lit.value)) {
            self.edits.push((lit.span, spec));
        }
    }
}

impl<'a> Visit<'a> for EditCollector<'_> {
    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        match &it.source {
            Expression::StringLiteral(lit) => self.literal(lit),
            // A template literal without a substitution is a literal
            // specifier (Vite's importAnalysis, `templateLiteralRE`).
            Expression::TemplateLiteral(tpl) if tpl.expressions.is_empty() => {
                let cooked = tpl.quasis.first().and_then(|q| q.value.cooked);
                if let Some(spec) = cooked.and_then(|c| (self.rewrite)(crate::lit_str(c))) {
                    self.edits.push((tpl.span, spec));
                }
            }
            _ => {}
        }
        walk::walk_import_expression(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn a_json_string_is_escaped_as_serde_json_prints_one() {
        for s in [
            "",
            "plain",
            "quote \" slash \\ tab \t nl \n cr \r bs \u{8} ff \u{c}",
            "controls \u{0}\u{1}\u{1f} del \u{7f} sep \u{2028} é 日本 \u{1F600}",
            "/@fs/C:\\path\\to\\x.js?v=1&t=\"2\"",
        ] {
            assert_eq!(
                json_string(s),
                serde_json::Value::String(s.to_string()).to_string()
            );
        }
        let edits = SpecifierEdits(vec![(14, 19, "a\"\n".to_string())]);
        assert_eq!(
            edits.apply("import a from 'dep';"),
            "import a from \"a\\\"\\n\";"
        );
    }

    /// A template literal without a substitution is a literal specifier;
    /// one with a substitution is not.
    #[test]
    fn a_no_substitution_template_literal_is_rewritten_as_a_literal() {
        let out = rewrite_specifiers(
            "const a = import(`dep`);\nconst b = import(`dep-${x}`);\nconst c = import(\"dep\");\n",
            Path::new("/src/a.js"),
            |spec| (spec == "dep").then(|| "/@deps/dep.mjs".to_string()),
        );
        assert_eq!(
            out.as_deref(),
            Some("const a = import(\"/@deps/dep.mjs\");\nconst b = import(`dep-${x}`);\nconst c = import(\"/@deps/dep.mjs\");\n")
        );
    }

    #[test]
    fn imports_collects_static_specifiers_deduped() {
        let src = r#"
            import { a } from "react";
            import b from "./b";
            import "react";
            export * from "./c";
            const x = await import("./dynamic");
        "#;
        let got = imports(src, Path::new("m.tsx"));
        assert_eq!(
            got,
            vec!["react".to_string(), "./b".to_string(), "./c".to_string()]
        );
    }

    #[test]
    fn imports_empty_for_no_imports() {
        assert!(imports("export const x = 1;", Path::new("m.ts")).is_empty());
    }

    #[test]
    fn exports_lists_named_and_default() {
        let src = r#"
export const getUser = async (id) => ({ id });
export function listUsers() { return []; }
export class Thing {}
const x = 1;
export { x, x as y };
export default function () {}
"#;
        let mut names = exports(src, Path::new("api.server.ts"));
        names.sort();
        assert_eq!(
            names,
            ["Thing", "default", "getUser", "listUsers", "x", "y"]
        );
    }

    #[test]
    fn exports_handles_reexports_and_never_panics() {
        let mut local = exports(
            r#"export const a = 1; export { a as b };"#,
            Path::new("m.ts"),
        );
        local.sort();
        assert_eq!(local, ["a", "b"]);
        assert!(exports("export { = ;", Path::new("bad.ts")).is_empty());
        assert!(exports("body{}", Path::new("x.css")).is_empty());
    }

    #[test]
    fn exports_captures_reexport_from_and_namespace_star() {
        let mut names = exports(r#"export { a, b as c } from "./mod";"#, Path::new("m.ts"));
        names.sort();
        assert_eq!(names, ["a", "c"]);
        assert_eq!(
            exports(r#"export * as ns from "./mod";"#, Path::new("m.ts")),
            ["ns"]
        );
        assert!(exports(r#"export * from "./mod";"#, Path::new("m.ts")).is_empty());
        let mut mixed = exports(
            r#"export default function () {}
export { x } from "./a";
export * as z from "./b";"#,
            Path::new("m.ts"),
        );
        mixed.sort();
        assert_eq!(mixed, ["default", "x", "z"]);
    }

    #[test]
    fn rewrite_specifiers_splices_import_sources_and_nothing_else() {
        let src = concat!(
            "import { a } from \"./a.mjs\";\n",
            "export { b } from './a.mjs';\n",
            "export * from \"./a.mjs\";\n",
            "import \"./side.mjs\";\n",
            "const s = \"./a.mjs\"; // import \"./a.mjs\"\n",
            "const d = () => import(\"./a.mjs\");\n",
            "const e = (x) => import(x);\n",
        );
        let out = rewrite_specifiers(src, Path::new("chunk.mjs"), |spec| {
            (spec == "./a.mjs").then(|| "./a.mjs?v=1".to_string())
        });
        assert_eq!(
            out.as_deref(),
            Some(concat!(
                "import { a } from \"./a.mjs?v=1\";\n",
                "export { b } from \"./a.mjs?v=1\";\n",
                "export * from \"./a.mjs?v=1\";\n",
                "import \"./side.mjs\";\n",
                "const s = \"./a.mjs\"; // import \"./a.mjs\"\n",
                "const d = () => import(\"./a.mjs?v=1\");\n",
                "const e = (x) => import(x);\n",
            ))
        );
        assert!(
            rewrite_specifiers(src, Path::new("chunk.mjs"), |_| None).is_none(),
            "no edit, no copy"
        );
    }
}
