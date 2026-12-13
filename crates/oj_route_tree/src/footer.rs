// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The lines a config adds around the tree (`routeTreeFileHeader`,
//! `routeTreeFileFooter`), as statements the formatter prints: the package
//! runs Prettier over the whole file, so a footer's imports and `declare
//! module` block come out in the config's quote and semicolon style too.
//! A comment is printed as it is (Prettier keeps one); imports of named
//! bindings and a `declare module` holding one interface of plain members
//! (Start's footer) become the printer's forms; anything else is not
//! recognized, and the caller decides between printing it verbatim and
//! declining.

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ImportDeclarationSpecifier, ImportOrExportKind, ModuleExportName, PropertyKey, Statement,
    TSSignature,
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
    if program.body.is_empty() {
        // Comments only (or nothing): Prettier leaves them as they are.
        return Some(stmt(Stmt::Verbatim(text.to_string())));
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
                if p.computed || p.optional || p.readonly {
                    return None;
                }
                let key = match &p.key {
                    PropertyKey::StaticIdentifier(id) => id.name.to_string(),
                    PropertyKey::StringLiteral(s) => js_str(s.value),
                    _ => return None,
                };
                let ty = p.type_annotation.as_ref()?.type_annotation.span();
                let ty = &text[ty.start as usize..ty.end as usize];
                // A type the printer would have to reformat (a literal in
                // quotes, a type spread over lines) is not one it knows.
                if ty.contains(['\n', '\'', '"', '`']) {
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
}
