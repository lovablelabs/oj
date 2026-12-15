// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The lines a config adds around the tree (`routeTreeFileHeader`,
//! `routeTreeFileFooter`), as statements the formatter prints: the package
//! runs Prettier over the whole file, so a footer's imports and `declare
//! module` block come out in the config's quote and semicolon style too.
//! A comment is printed as Prettier prints one (at the margin, its stray
//! blank lines gone); imports of named bindings and a `declare module`
//! holding one interface of plain members (Start's footer) become the
//! printer's forms; anything else is not recognized, and the caller decides
//! between printing it verbatim and declining.

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Comment, ImportDeclarationSpecifier, ImportOrExportKind, ModuleExportName, PropertyKey,
    Statement, TSSignature,
};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};

use crate::emit::{Item, Stmt, TypeRef, stmt};
use crate::transform::js_str;

/// The text's statements as items, `None` when the text is not recognized.
pub fn items(text: &str) -> Option<Vec<Item>> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, SourceType::ts()).parse();
    if parsed.fatal_error || parsed.diagnostics.errors().next().is_some() {
        return None;
    }
    let program = &parsed.program;
    // A directive (`'use client'`) is no statement to oxc: the printer has
    // no form for one, and a text of directives only is not a file of
    // comments.
    if !program.directives.is_empty() {
        return None;
    }
    if program.body.is_empty() {
        return Some(comments(text, &program.comments));
    }
    if !program.comments.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    let mut prev_end = None;
    for s in &program.body {
        let span = s.span();
        if let Some(end) = prev_end {
            // Prettier keeps one blank line where the source has any.
            let between = &text[end..span.start as usize];
            out.push(Item::Nl(if between.matches('\n').count() > 1 {
                2
            } else {
                1
            }));
        }
        prev_end = Some(span.end as usize);
        out.push(Item::Stmt(statement(s, text)?));
    }
    Some(out)
}

/// Comments only (or nothing), the way Prettier prints a file of them: each
/// at the margin, a line comment's end trimmed, line endings as `\n`, two
/// on one line a space apart, one blank line at most between two and none
/// before the first or after the last. A stray newline in the entry and a
/// blank entry print nothing.
fn comments(text: &str, comments: &[Comment]) -> Vec<Item> {
    let mut out = String::new();
    let mut prev_end = None;
    for c in comments {
        let (start, end) = (c.span.start as usize, c.span.end as usize);
        if let Some(prev) = prev_end {
            let between = &text[prev..start];
            out.push_str(match between.matches('\n').count() {
                0 => " ",
                1 => "\n",
                _ => "\n\n",
            });
        }
        prev_end = Some(end);
        let raw = text[start..end].replace("\r\n", "\n").replace('\r', "\n");
        if c.is_line() {
            out.push_str(raw.trim_end());
        } else {
            out.push_str(&block_comment(&raw));
        }
    }
    if out.is_empty() {
        Vec::new()
    } else {
        stmt(Stmt::Verbatim(out))
    }
}

/// A block comment as Prettier prints one: as it is, unless every line
/// after the first starts with `*` (the JSDoc shape), when those lines are
/// set one space in.
fn block_comment(raw: &str) -> String {
    let value = &raw[2..raw.len() - 2];
    let lines: Vec<&str> = value.split('\n').collect();
    let last = lines.len() - 1;
    let indentable = last > 0
        && lines[1..].iter().enumerate().all(|(i, l)| {
            let l = l.trim_start();
            l.starts_with('*') || (i + 1 == last && l.is_empty())
        });
    if !indentable {
        return raw.to_string();
    }
    let mut out = String::from("/*");
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            out.push_str("\n ");
        }
        out.push_str(if i == 0 {
            l.trim_end()
        } else if i < last {
            l.trim()
        } else {
            l.trim_start()
        });
    }
    out.push_str("*/");
    out
}

/// A member type Prettier prints as written: names, dots, type arguments,
/// array and tuple brackets, a space only after a comma or a word (`typeof
/// x`), and a space after every comma. An object type, a union, a function
/// type or a literal in quotes comes out respaced.
fn printed_as_written(ty: &str) -> bool {
    let mut prev = None;
    for c in ty.chars() {
        let ok = match (prev, c) {
            (Some(','), c) => c == ' ',
            (Some(' '), c) => c.is_ascii_alphanumeric() || c == '_' || c == '$',
            (p, ' ') => p.is_some_and(|p: char| p.is_ascii_alphanumeric()),
            (_, ',' | '_' | '$' | '.' | '<' | '>' | '[' | ']') => true,
            (_, c) => c.is_ascii_alphanumeric(),
        };
        if !ok {
            return false;
        }
        prev = Some(c);
    }
    true
}

fn statement(s: &Statement<'_>, text: &str) -> Option<Stmt> {
    match s {
        Statement::ImportDeclaration(d) => {
            if d.with_clause.is_some() || d.phase.is_some() {
                return None;
            }
            let mut specifiers = Vec::new();
            for spec in d.specifiers.as_deref()? {
                let ImportDeclarationSpecifier::ImportSpecifier(spec) = spec else {
                    return None;
                };
                if spec.import_kind != ImportOrExportKind::Value {
                    return None;
                }
                let imported = match &spec.imported {
                    ModuleExportName::IdentifierName(i) => i.name.to_string(),
                    ModuleExportName::IdentifierReference(i) => i.name.to_string(),
                    ModuleExportName::StringLiteral(_) => return None,
                };
                let local = spec.local.name.as_str();
                let local = (local != imported).then(|| local.to_string());
                specifiers.push((imported, local));
            }
            if specifiers.is_empty() {
                return None;
            }
            Some(Stmt::Import {
                type_only: d.import_kind == ImportOrExportKind::Type,
                specifiers,
                source: js_str(d.source.value),
            })
        }
        Statement::TSExternalModuleDeclaration(m) => {
            if !m.declare {
                return None;
            }
            let module = &m.id;
            let block = m.body.as_ref()?;
            if !block.directives.is_empty() || block.body.len() != 1 {
                return None;
            }
            let Statement::TSInterfaceDeclaration(i) = &block.body[0] else {
                return None;
            };
            if i.declare || !i.extends.is_empty() || i.type_parameters.is_some() {
                return None;
            }
            let mut members = Vec::new();
            for member in &i.body.body {
                let TSSignature::TSPropertySignature(p) = member else {
                    return None;
                };
                if p.key.is_computed() || p.optional || p.readonly {
                    return None;
                }
                let (key, key_width) = match &p.key {
                    PropertyKey::StaticIdentifier(id) => (id.name.to_string(), id.name.len()),
                    PropertyKey::StaticStringLiteral(s) => {
                        let key = js_str(s.value);
                        let width = key.len() + 2;
                        (key, width)
                    }
                    _ => return None,
                };
                let ty = p.type_annotation.as_ref()?.type_annotation.span();
                let ty = &text[ty.start as usize..ty.end as usize];
                // A type Prettier would respace or break (an object type, a
                // literal in quotes, a member past 80 columns) is not one
                // the printer knows; one Prettier already spells this way
                // goes through as written.
                let width = 4 + key_width + 2 + ty.len() + 1;
                if !printed_as_written(ty) || width > 80 {
                    return None;
                }
                members.push((key, TypeRef::Name(ty.to_string())));
            }
            Some(Stmt::ModuleInterface {
                module: js_str(module.value),
                name: i.id.name.to_string(),
                members,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, QuoteStyle};
    use crate::format::render;
    use serde_json::Map;

    const START_FOOTER: &str = "import type { getRouter } from './router'\nimport type { createStart } from '@tanstack/react-start'\ndeclare module '@tanstack/react-start' {\n  interface Register {\n    ssr: true\n    router: Awaited<ReturnType<typeof getRouter>>\n  }\n}";

    fn config(quote: QuoteStyle, semicolons: bool) -> Config {
        let mut c = Config::from_merged(&Map::new(), "/app").unwrap();
        c.quote_style = quote;
        c.semicolons = semicolons;
        c
    }

    #[test]
    fn the_start_footer_follows_the_style() {
        let items = items(START_FOOTER).expect("recognized");
        assert_eq!(
            render(&items, &config(QuoteStyle::Single, false)),
            format!("{START_FOOTER}\n")
        );
        assert_eq!(
            render(&items, &config(QuoteStyle::Double, true)),
            "import type { getRouter } from \"./router\";\nimport type { createStart } from \"@tanstack/react-start\";\ndeclare module \"@tanstack/react-start\" {\n  interface Register {\n    ssr: true;\n    router: Awaited<ReturnType<typeof getRouter>>;\n  }\n}\n"
        );
    }

    #[test]
    fn comments_stay_and_a_blank_line_is_kept() {
        let c = config(QuoteStyle::Double, true);
        assert_eq!(
            render(&items("/* eslint-disable */").unwrap(), &c),
            "/* eslint-disable */\n"
        );
        assert_eq!(
            render(
                &items("import { a as b } from 'x'\n\nimport { c } from 'y'").unwrap(),
                &c
            ),
            "import { a as b } from \"x\";\n\nimport { c } from \"y\";\n"
        );
    }

    #[test]
    fn what_the_printer_has_no_form_for_is_not_recognized() {
        assert!(items("export const x = 1").is_none());
        assert!(items("import x from 'y'").is_none());
        assert!(items("declare module 'm' { interface A { k: 'lit' } }").is_none());
        assert!(items("// note\nimport { a } from 'x'").is_none());
        assert!(items("not valid ts (").is_none());
    }

    /// A directive is no statement to the parser; a text of them is not a
    /// file of comments that prints nothing.
    #[test]
    fn a_directive_is_not_recognized() {
        assert!(items("'use client'").is_none());
        assert!(items("\"use strict\";").is_none());
        assert!(items("'use client'\nimport { a } from 'x'").is_none());
        assert!(items("// a\n'use client'").is_none());
    }

    /// A member type goes through only as Prettier would print it: an
    /// object type, a union, a comma without its space and a member past
    /// 80 columns come out of Prettier respaced or broken.
    #[test]
    fn member_types_prettier_would_reshape_are_not_recognized() {
        let module =
            |members: &str| format!("declare module 'm' {{ interface A {{ {members} }} }}");
        assert!(items(&module("r: Awaited<ReturnType<typeof getRouter>>")).is_some());
        assert!(
            items(&module(
                "ssr: true\n    list: readonly string[]\n    t: [A, B.C]"
            ))
            .is_some()
        );
        assert!(items(&module("opts: {a:number}")).is_none());
        assert!(items(&module("opts: { a: number }")).is_none());
        assert!(items(&module("u: 'x'|'y'")).is_none());
        assert!(items(&module("g: Map<string,number>")).is_none());
        assert!(items(&module("g: Map< string, number >")).is_none());
        assert!(items(&module("f: () => void")).is_none());
        assert!(
            items(&module(
                "long: Record<AVeryLongTypeNameNumberOne, AVeryLongTypeNameNumberTwoAndThree>"
            ))
            .is_none()
        );
    }

    /// Comment entries print the way Prettier prints a file of comments:
    /// at the margin, trailing spaces gone, one blank line at most between
    /// two and none around, CRLF as LF, JSDoc lines set one space in; a
    /// blank entry prints nothing.
    #[test]
    fn comment_entries_print_as_prettier_prints_them() {
        let c = config(QuoteStyle::Double, true);
        let printed = |text: &str| render(&items(text).unwrap(), &c);
        assert_eq!(printed("// app\n"), "// app\n");
        assert_eq!(printed("\n// app"), "// app\n");
        assert_eq!(printed("\n\n// a\n\n"), "// a\n");
        assert_eq!(printed("// a\n\n\n// b"), "// a\n\n// b\n");
        assert_eq!(printed("// a   \n   // b\t"), "// a\n// b\n");
        assert_eq!(printed("// a\r\n\r\n\r\n// b\r\n"), "// a\n\n// b\n");
        assert_eq!(
            printed("/* a */   \n\n   /* b\n   c */"),
            "/* a */\n\n/* b\n   c */\n"
        );
        assert_eq!(printed("/** x\n     * y\n */"), "/** x\n * y\n */\n");
        assert_eq!(printed("/** x\n     * y\n     */"), "/** x\n * y\n */\n");
        assert_eq!(
            printed("/* a */   // b\n\n/* c */ /* d */"),
            "/* a */ // b\n\n/* c */ /* d */\n"
        );
        assert!(items("").unwrap().is_empty());
        assert!(items("\n").unwrap().is_empty());
        assert!(items("  \n\t").unwrap().is_empty());
    }
}
