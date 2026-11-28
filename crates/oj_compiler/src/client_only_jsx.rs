// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Start's `<ClientOnly>` pruning for the server: start-plugin-core's
//! `handleClientOnlyJSX`, which its compiler runs with the `ClientOnlyJSX`
//! lookup kind on the server alone. The children of a `<ClientOnly>` element
//! are client-only code, so on the server they go and the element closes
//! itself, its `fallback` prop the only thing it renders:
//! `<ClientOnly fallback={<L />}><Chart /></ClientOnly>` becomes
//! `<ClientOnly fallback={<L />} />`. The dead-code pass then drops what only
//! the children used (the chart's import). An element counts when its name
//! is a plain identifier the module binds by importing `ClientOnly` from
//! `@tanstack/react-router`, under any local name (`ClientOnly as CO`);
//! another export under that name (`Link as ClientOnly`) is not it, nor is
//! a `ClientOnly` from another package. Line counts are kept.

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ImportDeclarationSpecifier, JSXElement, JSXElementName, ModuleExportName, Statement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_span::SourceType;

const COMPONENT: &str = "ClientOnly";
/// The package the compiler's lookup configuration names for the React
/// framework (`@tanstack/${framework}-router`).
const PACKAGE: &str = "@tanstack/react-router";

/// `code` with every `<ClientOnly>` element's children pruned for the
/// server, and what only they used gone; None when it has none.
pub fn prune_client_only_jsx(code: &str, path: &str) -> Option<String> {
    if !code.contains(COMPONENT) {
        return None;
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type(path)).parse();
    if parsed.fatal_error {
        return None;
    }
    let names: Vec<&str> = parsed
        .program
        .body
        .iter()
        .filter_map(|statement| match statement {
            Statement::ImportDeclaration(import)
                if !import.import_kind.is_type()
                    && crate::lit_str(import.source.value) == PACKAGE =>
            {
                Some(import)
            }
            _ => None,
        })
        .flat_map(|import| import.specifiers.iter().flatten())
        .filter_map(|specifier| match specifier {
            ImportDeclarationSpecifier::ImportSpecifier(s)
                if !s.import_kind.is_type() && export_name(&s.imported) == COMPONENT =>
            {
                Some(s.local.name.as_str())
            }
            _ => None,
        })
        .collect();
    if names.is_empty() {
        return None;
    }
    let mut finder = Finder {
        names: &names,
        edits: Vec::new(),
    };
    finder.visit_program(&parsed.program);
    if finder.edits.is_empty() {
        return None;
    }
    // In source order: an element in a `fallback` prop is visited after the
    // edit of the element holding it, which starts past the prop.
    finder.edits.sort_by_key(|(start, _)| *start);
    let mut out = String::with_capacity(code.len());
    let mut step = Vec::with_capacity(finder.edits.len());
    let mut last = 0;
    for (start, end) in finder.edits {
        out.push_str(&code[last..start]);
        // The lines the children took stay, inside the tag before its `/>`:
        // after it they would be JSX text of their own, which Babel's
        // printer never writes.
        let lines = code[start..end].matches('\n').count();
        let text = if lines > 0 {
            format!("{}/>", "\n".repeat(lines))
        } else if code[..start].ends_with(char::is_whitespace) {
            "/>".to_string()
        } else {
            " />".to_string()
        };
        out.push_str(&text);
        step.push(crate::dce::Replaced {
            start,
            end,
            len: text.len(),
            moved: Vec::new(),
        });
        last = end;
    }
    out.push_str(&code[last..]);
    let mut map = crate::dce::EditMap::default();
    map.push(step);
    // The compiler's dead-code pass runs after the edit: an import only the
    // children used (the chart's) leaves the server with them.
    Some(crate::dce::drop_dead_bindings(code, out, path, &map))
}

fn source_type(path: &str) -> SourceType {
    SourceType::from_path(path.split('?').next().unwrap_or(path))
        .unwrap_or_else(|_| SourceType::tsx())
}

fn export_name<'a>(name: &'a ModuleExportName) -> &'a str {
    match name {
        ModuleExportName::IdentifierName(id) => id.name.as_str(),
        ModuleExportName::IdentifierReference(id) => id.name.as_str(),
        ModuleExportName::StringLiteral(lit) => crate::lit_str(lit.value),
    }
}

/// The `<ClientOnly>` elements with children or a closing tag, each as the
/// stretch from its opening tag's `>` to its end, which a self-closing `/>`
/// replaces. Disjoint: the children of a pruned element go with it, so an
/// element inside them needs no edit of its own (the compiler empties the
/// outer one's children, inner element and all); one inside the `fallback`
/// prop is pruned by itself.
struct Finder<'s> {
    names: &'s [&'s str],
    edits: Vec<(usize, usize)>,
}

impl<'a> Visit<'a> for Finder<'_> {
    fn visit_jsx_element(&mut self, element: &JSXElement<'a>) {
        // A component's name is a reference (`<ClientOnly>`); an intrinsic
        // element's (`<div>`) a plain identifier, never one of the imports.
        let name = match &element.opening_element.name {
            JSXElementName::IdentifierReference(name) => name.name.as_str(),
            _ => return walk::walk_jsx_element(self, element),
        };
        if !self.names.contains(&name) {
            return walk::walk_jsx_element(self, element);
        }
        if element.closing_element.is_some() || !element.children.is_empty() {
            // The `>` of the opening tag (its span ends just after it).
            let gt = element.opening_element.span.end as usize - 1;
            self.edits.push((gt, element.span.end as usize));
        }
        walk::walk_jsx_opening_element(self, &element.opening_element);
    }
}

#[cfg(test)]
mod tests {
    use super::prune_client_only_jsx;

    fn prune(code: &str) -> String {
        prune_client_only_jsx(code, "x.tsx").expect("pruned")
    }

    /// `code` without its whitespace: the lines the children took stay
    /// inside the tag, where Babel's printer puts none.
    fn squashed(code: &str) -> String {
        code.chars().filter(|c| !c.is_whitespace()).collect()
    }

    // start-plugin-core's clientOnlyJSX fixtures, with Start's server
    // snapshots. Basic:
    //   import { ClientOnly } from '@tanstack/react-router';
    //   export function MyComponent() {
    //     return <div>
    //         <ClientOnly fallback={<div>Loading...</div>} />
    //       </div>;
    //   }
    // NoFallback: `<ClientOnly />`; Nested: the outer element alone,
    // `<ClientOnly fallback={<div>Outer loading</div>} />`.
    #[test]
    fn children_go_with_their_imports_and_the_element_closes_itself() {
        let code = "import { ClientOnly } from '@tanstack/react-router'\nimport { Chart } from 'heavy-chart-library'\nimport { formatData } from './utils'\n\nexport function MyComponent() {\n  return (\n    <div>\n      <ClientOnly fallback={<div>Loading...</div>}>\n        <Chart data={formatData()} />\n      </ClientOnly>\n    </div>\n  )\n}\n";
        let out = prune(code);
        assert!(
            out.contains("<ClientOnly fallback={<div>Loading...</div>}\n\n/>\n    </div>"),
            "{out}"
        );
        assert!(
            !out.contains("Chart") && !out.contains("formatData"),
            "{out}"
        );
        assert!(
            out.contains("import { ClientOnly } from '@tanstack/react-router'"),
            "{out}"
        );
        assert_eq!(out.lines().count(), code.lines().count(), "{out}");

        let no_fallback = "import { ClientOnly } from '@tanstack/react-router'\nimport { HeavyAnimation } from 'animation-library'\nexport const C = () => <ClientOnly>\n  <HeavyAnimation type=\"fade\" />\n</ClientOnly>\n";
        let out = prune(no_fallback);
        assert!(out.contains("<ClientOnly\n\n/>\n"), "{out}");
        assert!(!out.contains("HeavyAnimation"), "{out}");
        assert_eq!(out.lines().count(), no_fallback.lines().count(), "{out}");

        let nested = "import { ClientOnly } from '@tanstack/react-router'\nexport const C = () => (\n  <ClientOnly fallback={<div>Outer loading</div>}>\n    <div>\n      <ClientOnly fallback={<span>Inner loading</span>}>\n        <span>Inner client only</span>\n      </ClientOnly>\n    </div>\n  </ClientOnly>\n)\n";
        let out = prune(nested);
        assert!(
            squashed(&out).contains("<ClientOnlyfallback={<div>Outerloading</div>}/>)"),
            "{out}"
        );
        assert!(!out.contains("Inner"), "{out}");
        assert_eq!(out.lines().count(), nested.lines().count(), "{out}");
    }

    // Renamed (`ClientOnly as CO`) is pruned: Start's snapshot has
    // `<CO fallback={<div>Loading...</div>} />` and no `WindowSize` import.
    // `Link as ClientOnly` and a `ClientOnly` from another package are not
    // (`no-transform`), nor is a type import.
    #[test]
    fn the_import_decides_not_the_name() {
        let renamed = "import { ClientOnly as CO } from '@tanstack/react-router'\nimport { WindowSize } from './WindowSize'\nexport const C = () => <CO fallback={<div>Loading...</div>}><WindowSize /></CO>\n";
        let out = prune(renamed);
        assert!(
            out.contains("<CO fallback={<div>Loading...</div>} />"),
            "{out}"
        );
        assert!(!out.contains("WindowSize"), "{out}");
        for untouched in [
            "import { Link as ClientOnly } from '@tanstack/react-router'\nexport const C = () => <ClientOnly to=\"/about\">Go to About</ClientOnly>\n",
            "import { ClientOnly } from 'some-other-package'\nexport const C = () => <ClientOnly fallback={<div>Loading...</div>}><div>stays</div></ClientOnly>\n",
            "import type { ClientOnly } from '@tanstack/react-router'\nexport const C = () => <ClientOnly><div>stays</div></ClientOnly>\n",
            "import { ClientOnly } from '@tanstack/react-router'\nexport const C = () => <ClientOnly fallback={<div>Loading...</div>} />\n",
        ] {
            assert_eq!(prune_client_only_jsx(untouched, "x.tsx"), None, "{untouched}");
        }
    }

    // An element inside the kept `fallback` is pruned by itself; a member
    // or namespaced name is not the import.
    #[test]
    fn a_client_only_in_a_fallback_is_pruned_too() {
        let code = "import { ClientOnly } from '@tanstack/react-router'\nimport { A, B } from './parts'\nexport const C = () => <ClientOnly fallback={<ClientOnly><A /></ClientOnly>}><B /></ClientOnly>\n";
        let out = prune(code);
        assert!(
            out.contains("<ClientOnly fallback={<ClientOnly />} />"),
            "{out}"
        );
        assert!(!out.contains("parts"), "{out}");
        let member = "import { ClientOnly } from '@tanstack/react-router'\nimport * as X from './x'\nexport const C = () => <X.ClientOnly><ClientOnly.Inner /></X.ClientOnly>\n";
        assert_eq!(prune_client_only_jsx(member, "x.tsx"), None);
    }
}
