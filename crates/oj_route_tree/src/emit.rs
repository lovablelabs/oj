// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The generated tree's statements, and the text the generator builds for
//! them before Prettier (`buildRouteTree` and `utils.ts`'s builders): the
//! unformatted tree is that text as is; the formatted one prints the same
//! statements through `format`.
//!
//! The generator assembles its file from strings joined by one or two
//! newlines; where those joins put blank lines is where Prettier keeps one.
//! `Item` records the statements and the newlines between them so both
//! outputs follow the same joins.

#[derive(Clone, Debug)]
pub enum TypeRef {
    /// `typeof name`
    Typeof(String),
    /// A type name.
    Name(String),
    /// A union of string literals, `never` when empty.
    Union(Vec<String>),
    /// A string literal type.
    Lit(String),
}

/// A lazily loaded route piece in an `.update({ ... })` call.
#[derive(Clone, Debug)]
pub struct ComponentPiece {
    pub key: &'static str,
    pub import_path: String,
    pub export_name: String,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    /// Text Prettier leaves as is: comments, the footer.
    Verbatim(String),
    Import {
        type_only: bool,
        /// (imported, local)
        specifiers: Vec<(String, Option<String>)>,
        source: String,
    },
    /// `const XRouteImport = createFileRoute('/path')()`
    VirtualRoute {
        variable: String,
        route_path: String,
    },
    /// `const XRoute = XRouteImport.update({ ... } as any)` and its pieces.
    RouteUpdate {
        variable: String,
        id: String,
        path: Option<String>,
        parent: String,
        as_any: bool,
        loader: Option<String>,
        components: Vec<ComponentPiece>,
        /// (import path, `d.Route` or `d.default`)
        lazy: Option<(String, &'static str)>,
    },
    /// `export const routeTree = rootRouteImport[.update({...})]._addFileChildren(rootRouteChildren)[._addFileTypes<FileRouteTypes>()]`
    RootRouteTree {
        components: Vec<ComponentPiece>,
        file_types: bool,
    },
    Interface {
        export: bool,
        name: String,
        members: Vec<(String, TypeRef)>,
    },
    /// `declare module 'pkg' { interface Name { '/path': { ... } } }`
    DeclareModule {
        module: String,
        interface_name: String,
        entries: Vec<(String, Vec<(&'static str, TypeRef)>)>,
    },
    /// `declare module 'pkg' { interface Name { key: Type } }`: a footer's
    /// module augmentation (Start's `Register`).
    ModuleInterface {
        module: String,
        name: String,
        members: Vec<(String, TypeRef)>,
    },
    /// `const name: Type = { key: value, ... }`
    ChildrenConst {
        export: bool,
        name: String,
        type_name: Option<String>,
        props: Vec<(String, String)>,
    },
    /// `const XRouteWithChildren = XRoute._addFileChildren(XRouteChildren)`
    WithChildren {
        variable: String,
        route: String,
        children: String,
    },
}

#[derive(Clone, Debug)]
pub enum Item {
    Stmt(Stmt),
    /// `n` newlines of a join.
    Nl(usize),
}

/// `pieces.join(sep)` where `sep` is `n` newlines.
pub fn join_items(pieces: Vec<Vec<Item>>, n: usize) -> Vec<Item> {
    let mut out = Vec::new();
    for (i, p) in pieces.into_iter().enumerate() {
        if i > 0 {
            out.push(Item::Nl(n));
        }
        out.extend(p);
    }
    out
}

pub fn stmt(s: Stmt) -> Vec<Item> {
    vec![Item::Stmt(s)]
}

/// Whether a piece renders to text (the `.filter(Boolean)` of the assembly).
pub fn is_nonempty(items: &[Item]) -> bool {
    items.iter().any(|i| match i {
        Item::Stmt(_) => true,
        Item::Nl(n) => *n > 0,
    })
}

/// The unformatted text: statements as the generator spells them, joins as
/// newlines.
pub fn render_raw(items: &[Item]) -> String {
    let mut out = String::new();
    for item in items {
        match item {
            Item::Stmt(s) => out.push_str(&s.raw()),
            Item::Nl(n) => {
                for _ in 0..*n {
                    out.push('\n');
                }
            }
        }
    }
    out
}

fn component_entries(components: &[ComponentPiece]) -> String {
    components
        .iter()
        .map(|c| {
            format!(
                "{}: lazyRouteComponent(() => import('./{}'), '{}')",
                c.key, c.import_path, c.export_name
            )
        })
        .collect::<Vec<_>>()
        .join("\n,")
}

fn type_raw(t: &TypeRef) -> String {
    match t {
        TypeRef::Typeof(n) => format!("typeof {n}"),
        TypeRef::Name(n) => n.clone(),
        TypeRef::Union(lits) if lits.is_empty() => "never".to_string(),
        TypeRef::Union(lits) => lits
            .iter()
            .map(|l| format!("'{l}'"))
            .collect::<Vec<_>>()
            .join("|"),
        TypeRef::Lit(l) => format!("'{l}'"),
    }
}

impl Stmt {
    /// The statement as the generator writes it before formatting.
    pub fn raw(&self) -> String {
        match self {
            Stmt::Verbatim(s) => s.clone(),
            Stmt::Import {
                type_only,
                specifiers,
                source,
            } => {
                let specs: Vec<String> = specifiers
                    .iter()
                    .map(|(imported, local)| match local {
                        Some(l) => format!("{imported} as {l}"),
                        None => imported.clone(),
                    })
                    .collect();
                format!(
                    "import {}{{ {} }} from '{}'",
                    if *type_only { "type " } else { "" },
                    specs.join(", "),
                    source
                )
            }
            Stmt::VirtualRoute {
                variable,
                route_path,
            } => format!("const {variable}RouteImport = createFileRoute('{route_path}')()"),
            Stmt::RouteUpdate {
                variable,
                id,
                path,
                parent,
                as_any,
                loader,
                components,
                lazy,
            } => {
                let mut props = vec![format!("id: '{id}'")];
                if let Some(p) = path {
                    props.push(format!("path: '{p}'"));
                }
                props.push(format!("getParentRoute: () => {parent}"));
                let mut s = format!(
                    "const {variable}Route = {variable}RouteImport.update({{\n            {}\n          }}{})",
                    props.join(","),
                    if *as_any { "as any" } else { "" }
                );
                if let Some(l) = loader {
                    s.push_str(&format!(
                        ".updateLoader({{ loader: lazyFn(() => import('./{l}'), 'loader') }})"
                    ));
                }
                if !components.is_empty() {
                    s.push_str(&format!(
                        ".update({{\n                {}\n              }})",
                        component_entries(components)
                    ));
                }
                if let Some((p, accessor)) = lazy {
                    s.push_str(&format!(
                        ".lazy(() => import('./{p}').then((d) => {accessor}))"
                    ));
                }
                s
            }
            Stmt::RootRouteTree {
                components,
                file_types,
            } => {
                let mut s = "export const routeTree = rootRouteImport".to_string();
                if !components.is_empty() {
                    s.push_str(&format!(
                        ".update({{\n              {}\n            }})",
                        component_entries(components)
                    ));
                }
                s.push_str("._addFileChildren(rootRouteChildren)");
                if *file_types {
                    s.push_str("._addFileTypes<FileRouteTypes>()");
                }
                s
            }
            Stmt::Interface {
                export,
                name,
                members,
            } => {
                let export = if *export { "export " } else { "" };
                // Each builder spells its members its own way.
                match name.as_str() {
                    "FileRoutesByFullPath" | "FileRoutesByTo" => {
                        let m: Vec<String> = members
                            .iter()
                            .map(|(k, t)| format!("'{k}': {}", type_raw(t)))
                            .collect();
                        format!("{export}interface {name} {{\n{}\n}}", m.join(","))
                    }
                    "FileRoutesById" => {
                        let mut it = members.iter();
                        let first = it
                            .next()
                            .map(|(k, t)| format!("'{k}': {},", type_raw(t)))
                            .unwrap_or_default();
                        let rest: Vec<String> =
                            it.map(|(k, t)| format!("'{k}': {}", type_raw(t))).collect();
                        format!(
                            "{export}interface {name} {{\n{first}\n{}\n}}",
                            rest.join(",")
                        )
                    }
                    "FileRouteTypes" => {
                        let m: Vec<String> = members
                            .iter()
                            .map(|(k, t)| format!("{k}: {}", type_raw(t)))
                            .collect();
                        format!("{export}interface {name} {{\n{}\n}}", m.join("\n"))
                    }
                    _ => {
                        // RootRouteChildren and the XRouteChildren interfaces.
                        let m: Vec<String> = members
                            .iter()
                            .map(|(k, t)| format!("{k}: {}", type_raw(t)))
                            .collect();
                        let indent = if name == "RootRouteChildren" {
                            ""
                        } else {
                            "  "
                        };
                        format!("{export}interface {name} {{\n{indent}{}\n}}", m.join(","))
                    }
                }
            }
            Stmt::DeclareModule {
                module,
                interface_name,
                entries,
            } => {
                let e: Vec<String> = entries
                    .iter()
                    .map(|(id, fields)| {
                        let f: Vec<String> = fields
                            .iter()
                            .map(|(k, t)| format!("          {k}: {}", type_raw(t)))
                            .collect();
                        format!("'{id}': {{\n{}\n        }}", f.join("\n"))
                    })
                    .collect();
                format!(
                    "declare module '{module}' {{\n  interface {interface_name} {{\n    {}\n  }}\n}}",
                    e.join("\n")
                )
            }
            Stmt::ModuleInterface {
                module,
                name,
                members,
            } => {
                let m: Vec<String> = members
                    .iter()
                    .map(|(k, t)| format!("    {k}: {}", type_raw(t)))
                    .collect();
                format!(
                    "declare module '{module}' {{\n  interface {name} {{\n{}\n  }}\n}}",
                    m.join("\n")
                )
            }
            Stmt::ChildrenConst {
                export,
                name,
                type_name,
                props,
            } => {
                let p: Vec<String> = props.iter().map(|(k, v)| format!("{k}: {v}")).collect();
                format!(
                    "{}const {name}{} = {{\n  {}\n}}",
                    if *export { "export " } else { "" },
                    type_name
                        .as_ref()
                        .map(|t| format!(": {t}"))
                        .unwrap_or_default(),
                    p.join(",")
                )
            }
            Stmt::WithChildren {
                variable,
                route,
                children,
            } => format!("const {variable} = {route}._addFileChildren({children})"),
        }
    }
}
