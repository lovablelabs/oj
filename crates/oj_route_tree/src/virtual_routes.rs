// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Virtual route configuration: the `@tanstack/virtual-file-routes` tree,
//! read from JSON (an inline `virtualRouteConfig`), or evaluated statically
//! off a `routes.ts` / `__virtual.ts` module that only calls the package's
//! builders; and the virtual crawl (`filesystem/virtual/getRouteNodes.ts`)
//! that turns the tree into route nodes.

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Declaration, Expression, ImportDeclarationSpecifier, ModuleExportName, Statement,
};
use oxc_parser::{ParseOptions, Parser};
use oxc_span::SourceType;
use serde_json::Value;

use crate::config::{Config, TokenRegexes};
use crate::node::{
    FsRouteType, ROOT_PATH_ID, RouteNode, create_literal_segment_metas, create_segment_metas,
    determine_initial_route_path_from_explicit_path, join_segment_metas,
};
use crate::paths::{self, AddExtensions, clean_path, remove_leading_slash, remove_trailing_slash};
use crate::transform::js_str;
use crate::{Error, Result};

#[derive(Clone, Debug)]
pub struct VirtualRootRoute {
    pub file: String,
    pub children: Option<Vec<VirtualRouteNode>>,
}

#[derive(Clone, Debug)]
pub enum VirtualRouteNode {
    Index {
        file: String,
    },
    Layout {
        id: Option<String>,
        file: String,
        children: Option<Vec<VirtualRouteNode>>,
    },
    Route {
        file: Option<String>,
        path: String,
        children: Option<Vec<VirtualRouteNode>>,
    },
    Physical {
        directory: String,
        path_prefix: String,
    },
}

fn bad(msg: impl Into<String>) -> Error {
    Error::Unsupported(msg.into())
}

fn json_str(o: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>> {
    match o.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(bad(format!(
            "virtual route config: {key} is not a string: {other}"
        ))),
    }
}

fn json_children(o: &serde_json::Map<String, Value>) -> Result<Option<Vec<VirtualRouteNode>>> {
    match o.get("children") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(VirtualRouteNode::from_json)
            .collect::<Result<Vec<_>>>()
            .map(Some),
        Some(other) => Err(bad(format!(
            "virtual route config: children is not an array: {other}"
        ))),
    }
}

impl VirtualRootRoute {
    pub fn from_json(v: &Value) -> Result<VirtualRootRoute> {
        let Value::Object(o) = v else {
            return Err(bad("virtual route config: root is not an object"));
        };
        if json_str(o, "type")?.as_deref() != Some("root") {
            return Err(bad("virtual route config: root has no type 'root'"));
        }
        Ok(VirtualRootRoute {
            file: json_str(o, "file")?
                .ok_or_else(|| bad("virtual route config: root without file"))?,
            children: json_children(o)?,
        })
    }
}

impl VirtualRouteNode {
    pub fn from_json(v: &Value) -> Result<VirtualRouteNode> {
        let Value::Object(o) = v else {
            return Err(bad("virtual route config: node is not an object"));
        };
        let ty = json_str(o, "type")?.unwrap_or_default();
        match ty.as_str() {
            "index" => Ok(VirtualRouteNode::Index {
                file: json_str(o, "file")?.ok_or_else(|| bad("index route without file"))?,
            }),
            "layout" => Ok(VirtualRouteNode::Layout {
                id: json_str(o, "id")?,
                file: json_str(o, "file")?.ok_or_else(|| bad("layout route without file"))?,
                children: json_children(o)?,
            }),
            "route" => Ok(VirtualRouteNode::Route {
                file: json_str(o, "file")?,
                path: json_str(o, "path")?.ok_or_else(|| bad("route without path"))?,
                children: json_children(o)?,
            }),
            "physical" => Ok(VirtualRouteNode::Physical {
                directory: json_str(o, "directory")?
                    .ok_or_else(|| bad("physical subtree without directory"))?,
                path_prefix: json_str(o, "pathPrefix")?.unwrap_or_default(),
            }),
            other => Err(bad(format!("virtual route config: node type {other:?}"))),
        }
    }
}

/// What a virtual route module exports: a root route (`routes.ts`) or a
/// subtree (`__virtual.ts`).
pub enum VirtualExport {
    Root(VirtualRootRoute),
    Subtree(Vec<VirtualRouteNode>),
}

/// A value the evaluator can hold.
enum Val {
    Str(String),
    List(Vec<Val>),
    Node(VirtualRouteNode),
    Root(VirtualRootRoute),
}

/// Evaluates a `routes.ts` or `__virtual.ts` module statically: imports from
/// `@tanstack/virtual-file-routes` are the builders, string literals and
/// arrays are values, and nothing else is allowed (anything else means the
/// module needs a JavaScript runtime).
pub fn evaluate_module(source: &str, file_name: &str) -> Result<VirtualExport> {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(file_name).unwrap_or_else(|_| SourceType::ts());
    let parsed = Parser::new(&allocator, source, source_type)
        .with_options(ParseOptions {
            preserve_parens: false,
            ..ParseOptions::default()
        })
        .parse();
    if parsed.fatal_error || parsed.diagnostics.errors().next().is_some() {
        return Err(bad(format!("{file_name}: cannot parse")));
    }
    // builder local name -> builder name
    let mut builders: Vec<(String, String)> = Vec::new();
    let mut consts: Vec<(String, &Expression)> = Vec::new();
    let mut exported: Option<&Expression> = None;
    let mut exported_name: Option<String> = None;
    for stmt in &parsed.program.body {
        match stmt {
            Statement::ImportDeclaration(decl) => {
                if decl.source.value != "@tanstack/virtual-file-routes" {
                    return Err(bad(format!(
                        "{file_name}: imports {}",
                        js_str(decl.source.value)
                    )));
                }
                for spec in decl.specifiers.iter().flatten() {
                    match spec {
                        ImportDeclarationSpecifier::ImportSpecifier(s) => {
                            let imported = match &s.imported {
                                ModuleExportName::IdentifierName(n) => n.name.to_string(),
                                ModuleExportName::IdentifierReference(n) => n.name.to_string(),
                                ModuleExportName::StringLiteral(n) => js_str(n.value),
                            };
                            builders.push((s.local.name.to_string(), imported));
                        }
                        _ => return Err(bad(format!("{file_name}: namespace or default import"))),
                    }
                }
            }
            Statement::ExportDefaultDeclaration(decl) => {
                if exported.is_some() {
                    return Err(bad(format!("{file_name}: two exports")));
                }
                match decl.declaration.as_expression() {
                    Some(e) => exported = Some(e),
                    None => {
                        return Err(bad(format!("{file_name}: default export is no expression")));
                    }
                }
            }
            Statement::ExportNamedDeclaration(decl) => {
                // `export { routes }`: the local it names is the export.
                for spec in &decl.specifiers {
                    let exported_as = match &spec.exported {
                        ModuleExportName::IdentifierName(n) => n.name.to_string(),
                        ModuleExportName::IdentifierReference(n) => n.name.to_string(),
                        ModuleExportName::StringLiteral(n) => js_str(n.value),
                    };
                    if exported_as == "routes" || exported_as == "default" {
                        let ModuleExportName::IdentifierReference(local) = &spec.local else {
                            return Err(bad(format!("{file_name}: unsupported export")));
                        };
                        if exported_name.replace(local.name.to_string()).is_some() {
                            return Err(bad(format!("{file_name}: two exports")));
                        }
                    }
                }
            }
            Statement::ExportDeclaration(decl) => {
                let Declaration::VariableDeclaration(var) = &decl.declaration else {
                    return Err(bad(format!("{file_name}: unsupported export")));
                };
                for d in &var.declarations {
                    let Some(name) = d.id.get_identifier_name() else {
                        return Err(bad(format!("{file_name}: destructured export")));
                    };
                    let Some(init) = &d.init else {
                        return Err(bad(format!("{file_name}: export without value")));
                    };
                    if name == "routes" {
                        if exported.is_some() {
                            return Err(bad(format!("{file_name}: two exports")));
                        }
                        exported = Some(init);
                    } else {
                        consts.push((name.to_string(), init));
                    }
                }
            }
            Statement::VariableDeclaration(var) => {
                for d in &var.declarations {
                    let (Some(name), Some(init)) = (d.id.get_identifier_name(), &d.init) else {
                        return Err(bad(format!("{file_name}: unsupported declaration")));
                    };
                    consts.push((name.to_string(), init));
                }
            }
            Statement::TSTypeAliasDeclaration(_) | Statement::TSInterfaceDeclaration(_) => {}
            _ => return Err(bad(format!("{file_name}: unsupported statement"))),
        }
    }
    if exported.is_none()
        && let Some(name) = &exported_name
    {
        exported = consts.iter().find(|(n, _)| n == name).map(|(_, e)| *e);
    }
    let Some(expr) = exported else {
        return Err(Error::Route(format!(
            "routes not found in {file_name}. The routes export must be named like 'export const routes = ...' or done using 'export default ...'"
        )));
    };
    let ev = Evaluator {
        builders: &builders,
        consts: &consts,
        file_name,
        depth: 0,
    };
    match ev.eval(expr)? {
        Val::Root(r) => Ok(VirtualExport::Root(r)),
        Val::List(items) => Ok(VirtualExport::Subtree(
            items
                .into_iter()
                .map(|v| match v {
                    Val::Node(n) => Ok(n),
                    _ => Err(bad(format!("{file_name}: a subtree item is no route"))),
                })
                .collect::<Result<Vec<_>>>()?,
        )),
        _ => Err(bad(format!(
            "{file_name}: export is neither a root route nor a subtree"
        ))),
    }
}

struct Evaluator<'a, 'b> {
    builders: &'a [(String, String)],
    consts: &'a [(String, &'b Expression<'b>)],
    file_name: &'a str,
    depth: usize,
}

impl Evaluator<'_, '_> {
    fn eval(&self, e: &Expression) -> Result<Val> {
        if self.depth > 64 {
            return Err(bad(format!("{}: too deep", self.file_name)));
        }
        match e {
            Expression::StringLiteral(s) => Ok(Val::Str(js_str(s.value))),
            Expression::TemplateLiteral(t) if t.expressions.is_empty() && t.quasis.len() == 1 => {
                Ok(Val::Str(
                    t.quasis[0]
                        .value
                        .cooked
                        .as_ref()
                        .map(|c| js_str(*c))
                        .unwrap_or_else(|| t.quasis[0].value.raw.to_string()),
                ))
            }
            Expression::ArrayExpression(a) => {
                let mut out = Vec::with_capacity(a.elements.len());
                for el in &a.elements {
                    let Some(ex) = el.as_expression() else {
                        return Err(bad(format!("{}: spread or hole in array", self.file_name)));
                    };
                    out.push(self.sub().eval(ex)?);
                }
                Ok(Val::List(out))
            }
            Expression::Identifier(id) => {
                let name = id.name.as_str();
                match self.consts.iter().find(|(n, _)| n == name) {
                    Some((_, init)) => self.sub().eval(init),
                    None => Err(bad(format!(
                        "{}: unknown identifier {name}",
                        self.file_name
                    ))),
                }
            }
            Expression::TSAsExpression(x) => self.eval(&x.expression),
            Expression::TSSatisfiesExpression(x) => self.eval(&x.expression),
            Expression::CallExpression(call) => {
                let Expression::Identifier(callee) = &call.callee else {
                    return Err(bad(format!("{}: call of a non-identifier", self.file_name)));
                };
                let Some((_, builder)) = self
                    .builders
                    .iter()
                    .find(|(l, _)| l == callee.name.as_str())
                else {
                    return Err(bad(format!("{}: call of {}", self.file_name, callee.name)));
                };
                let mut args = Vec::with_capacity(call.arguments.len());
                for a in &call.arguments {
                    match a.as_expression() {
                        Some(e) => args.push(self.sub().eval(e)?),
                        None => return Err(bad(format!("{}: spread argument", self.file_name))),
                    }
                }
                self.build(builder, args)
            }
            _ => Err(bad(format!("{}: unsupported expression", self.file_name))),
        }
    }

    fn sub(&self) -> Evaluator<'_, '_> {
        Evaluator {
            builders: self.builders,
            consts: self.consts,
            file_name: self.file_name,
            depth: self.depth + 1,
        }
    }

    fn build(&self, builder: &str, args: Vec<Val>) -> Result<Val> {
        let f = self.file_name;
        let str_of = |v: Val| match v {
            Val::Str(s) => Ok(s),
            _ => Err(bad(format!("{f}: expected a string"))),
        };
        let nodes_of = |v: Val| match v {
            Val::List(items) => items
                .into_iter()
                .map(|v| match v {
                    Val::Node(n) => Ok(n),
                    _ => Err(bad(format!("{f}: expected route nodes"))),
                })
                .collect::<Result<Vec<_>>>(),
            _ => Err(bad(format!("{f}: expected an array"))),
        };
        let mut it = args.into_iter();
        match builder {
            "rootRoute" => {
                let file = str_of(it.next().ok_or_else(|| bad(format!("{f}: rootRoute()")))?)?;
                let children = it.next().map(nodes_of).transpose()?;
                Ok(Val::Root(VirtualRootRoute { file, children }))
            }
            "index" => {
                let file = str_of(it.next().ok_or_else(|| bad(format!("{f}: index()")))?)?;
                Ok(Val::Node(VirtualRouteNode::Index { file }))
            }
            "layout" => {
                let first = str_of(it.next().ok_or_else(|| bad(format!("{f}: layout()")))?)?;
                match it.next() {
                    Some(Val::Str(file)) => Ok(Val::Node(VirtualRouteNode::Layout {
                        id: Some(first),
                        file,
                        children: it.next().map(nodes_of).transpose()?,
                    })),
                    Some(list @ Val::List(_)) => Ok(Val::Node(VirtualRouteNode::Layout {
                        id: None,
                        file: first,
                        children: Some(nodes_of(list)?),
                    })),
                    None => Ok(Val::Node(VirtualRouteNode::Layout {
                        id: None,
                        file: first,
                        children: None,
                    })),
                    Some(_) => Err(bad(format!("{f}: layout() arguments"))),
                }
            }
            "route" => {
                let path = str_of(it.next().ok_or_else(|| bad(format!("{f}: route()")))?)?;
                match it.next() {
                    Some(Val::Str(file)) => Ok(Val::Node(VirtualRouteNode::Route {
                        file: Some(file),
                        path,
                        children: it.next().map(nodes_of).transpose()?,
                    })),
                    Some(list @ Val::List(_)) => Ok(Val::Node(VirtualRouteNode::Route {
                        file: None,
                        path,
                        children: Some(nodes_of(list)?),
                    })),
                    None => Ok(Val::Node(VirtualRouteNode::Route {
                        file: None,
                        path,
                        children: None,
                    })),
                    Some(_) => Err(bad(format!("{f}: route() arguments"))),
                }
            }
            "physical" => {
                let first = str_of(it.next().ok_or_else(|| bad(format!("{f}: physical()")))?)?;
                match it.next() {
                    None => Ok(Val::Node(VirtualRouteNode::Physical {
                        directory: first,
                        path_prefix: String::new(),
                    })),
                    Some(v) => Ok(Val::Node(VirtualRouteNode::Physical {
                        directory: str_of(v)?,
                        path_prefix: first,
                    })),
                }
            }
            "defineVirtualSubtreeConfig" => it
                .next()
                .ok_or_else(|| bad(format!("{f}: defineVirtualSubtreeConfig()"))),
            other => Err(bad(format!("{f}: builder {other}"))),
        }
    }
}

/// `getRouteNodesResult`: the crawl's nodes, flat, the root first when there
/// is one.
pub struct Crawl {
    pub root: Option<RouteNode>,
    pub nodes: Vec<RouteNode>,
    pub warnings: Vec<String>,
}

/// The virtual crawl (`virtual/getRouteNodes`): `config.virtual_route_config`
/// is set.
pub fn get_route_nodes(config: &Config, root: &str, tokens: &TokenRegexes) -> Result<Crawl> {
    let full_dir = paths::resolve(root, &config.routes_directory);
    let vrc = match &config.virtual_route_config {
        None => return Err(bad("virtualRouteConfig is undefined")),
        Some(crate::config::VirtualRouteConfig::Inline(r)) => r.clone(),
        Some(crate::config::VirtualRouteConfig::File(file)) => {
            if file.is_empty() {
                return Err(bad("virtualRouteConfig is undefined or empty"));
            }
            let path = paths::join(&[root, file]);
            let source = std::fs::read_to_string(&path)
                .map_err(|e| Error::Route(format!("cannot read {path}: {e}")))?;
            match evaluate_module(&source, &path)? {
                VirtualExport::Root(r) => r,
                VirtualExport::Subtree(_) => {
                    return Err(Error::Route(format!(
                        "routes not found in {file}. The routes export must be named like 'export const routes = ...' or done using 'export default ...'"
                    )));
                }
            }
        }
    };
    let mut warnings = Vec::new();
    let mut root_node = RouteNode::new(vrc.file.clone(), paths::join(&[&full_dir, &vrc.file]));
    root_node.variable_name = "root".into();
    root_node.route_path = Some(format!("/{ROOT_PATH_ID}"));
    root_node.fs_route_type = FsRouteType::Root;
    let children = recurse(
        config,
        root,
        &full_dir,
        vrc.children.as_deref(),
        tokens,
        None,
        &mut warnings,
    )?;
    let mut nodes = Vec::new();
    flatten(children, &mut nodes);
    Ok(Crawl {
        root: Some(root_node),
        nodes,
        warnings,
    })
}

/// A node with its children still attached, the crawl's intermediate shape.
pub(crate) struct Tree {
    node: RouteNode,
    children: Vec<Tree>,
}

pub(crate) fn flatten_pub(trees: Vec<Tree>, out: &mut Vec<RouteNode>) {
    flatten(trees, out)
}

fn flatten(trees: Vec<Tree>, out: &mut Vec<RouteNode>) {
    for t in trees {
        out.push(t.node);
        flatten(t.children, out);
    }
}

fn get_file(full_dir: &str, file: &str) -> (String, String, String) {
    let variable_name =
        paths::route_path_to_variable(&paths::remove_ext(file, &AddExtensions::Strip));
    let full_path = paths::join(&[full_dir, file]);
    (file.to_string(), variable_name, full_path)
}

pub(crate) fn recurse(
    config: &Config,
    root: &str,
    full_dir: &str,
    nodes: Option<&[VirtualRouteNode]>,
    tokens: &TokenRegexes,
    parent: Option<&RouteNode>,
    warnings: &mut Vec<String>,
) -> Result<Vec<Tree>> {
    let Some(nodes) = nodes else {
        return Ok(Vec::new());
    };
    let mut out: Vec<Tree> = Vec::new();
    for vnode in nodes {
        match vnode {
            VirtualRouteNode::Physical {
                directory,
                path_prefix,
            } => {
                let (route_path_prefix, original_route_path_prefix) = if !path_prefix.is_empty() {
                    let r = determine_initial_route_path_from_explicit_path(remove_leading_slash(
                        path_prefix,
                    ))?;
                    (r.route_path, r.original_route_path)
                } else {
                    (String::new(), String::new())
                };
                let mut sub = config.clone();
                sub.routes_directory = paths::resolve(full_dir, directory);
                let crawl = crate::physical::get_route_nodes(&sub, root, tokens)?;
                warnings.extend(crawl.warnings);
                // The physical crawl's root, when there is one, is one of
                // its nodes; the mount keeps them all.
                let mut subtree_nodes = crawl.nodes;
                for n in subtree_nodes.iter_mut() {
                    let parent_rp = parent.and_then(|p| p.route_path.as_deref()).unwrap_or("");
                    let parent_orp = parent
                        .and_then(|p| p.original_route_path.as_deref().or(p.route_path.as_deref()))
                        .unwrap_or("");
                    let path_prefix = clean_path(&format!("{parent_rp}{route_path_prefix}"));
                    let original_path_prefix =
                        clean_path(&format!("{parent_orp}{original_route_path_prefix}"));
                    let literal = create_literal_segment_metas(&path_prefix, parent, true);
                    let route_path = clean_path(&format!("{path_prefix}{}", n.route_path()));
                    n.variable_name = paths::route_path_to_variable(&format!(
                        "{route_path_prefix}/{}",
                        paths::remove_ext(&n.file_path, &AddExtensions::Strip)
                    ));
                    n.segment_metas = join_segment_metas(
                        &route_path,
                        &path_prefix,
                        literal.as_deref(),
                        n.segment_metas.as_deref(),
                    );
                    n.route_path = Some(route_path);
                    if let Some(orp) = n.original_route_path.as_deref().filter(|o| !o.is_empty()) {
                        n.original_route_path =
                            Some(clean_path(&format!("{original_path_prefix}{orp}")));
                    }
                    n.file_path = format!("{directory}/{}", n.file_path);
                }
                out.extend(subtree_nodes.into_iter().map(|node| Tree {
                    node,
                    children: Vec::new(),
                }));
            }
            VirtualRouteNode::Index { file } => {
                let (file_path, variable_name, full_path) = get_file(full_dir, file);
                let (parent_route_path, parent_original_route_path, virtual_parent) =
                    parent_paths(parent);
                let mut node = RouteNode::new(file_path, full_path);
                node.variable_name = variable_name;
                node.route_path = Some(format!("{parent_route_path}/"));
                node.original_route_path = Some(format!("{parent_original_route_path}/"));
                node.segment_metas = parent.and_then(|p| p.segment_metas.clone());
                node.fs_route_type = FsRouteType::Static;
                node.virtual_parent_route_path = Some(virtual_parent);
                out.push(Tree {
                    node,
                    children: Vec::new(),
                });
            }
            VirtualRouteNode::Route {
                file,
                path,
                children,
            } => {
                let (parent_route_path, parent_original_route_path, virtual_parent) =
                    parent_paths(parent);
                let seg =
                    determine_initial_route_path_from_explicit_path(remove_leading_slash(path))?;
                let route_path = format!("{parent_route_path}{}", seg.route_path);
                let original_route_path =
                    format!("{parent_original_route_path}{}", seg.original_route_path);
                let metas = create_literal_segment_metas(&route_path, parent, true);
                let mut node = match file {
                    Some(file) => {
                        let (file_path, variable_name, full_path) = get_file(full_dir, file);
                        let mut n = RouteNode::new(file_path, full_path);
                        n.variable_name = variable_name;
                        n
                    }
                    None => {
                        let mut n = RouteNode::new(String::new(), String::new());
                        n.variable_name = paths::route_path_to_variable(&route_path);
                        n.is_virtual = true;
                        n
                    }
                };
                node.route_path = Some(route_path);
                node.original_route_path = Some(original_route_path);
                node.segment_metas = metas;
                node.fs_route_type = FsRouteType::Static;
                node.virtual_parent_route_path = Some(virtual_parent);
                let kids = match children {
                    Some(c) => {
                        // A route with children is a layout.
                        node.fs_route_type = FsRouteType::Layout;
                        recurse(
                            config,
                            root,
                            full_dir,
                            Some(c),
                            tokens,
                            Some(&node),
                            warnings,
                        )?
                    }
                    None => Vec::new(),
                };
                out.push(Tree {
                    node,
                    children: kids,
                });
            }
            VirtualRouteNode::Layout { id, file, children } => {
                let (file_path, variable_name, full_path) = get_file(full_dir, file);
                let id = match id {
                    Some(id) => ensure_leading_underscore(id),
                    None => ensure_leading_underscore(paths::stem(&file_path)),
                };
                let (parent_route_path, parent_original_route_path, virtual_parent) =
                    parent_paths(parent);
                let seg =
                    determine_initial_route_path_from_explicit_path(remove_leading_slash(&id))?;
                let route_path = format!("{parent_route_path}{}", seg.route_path);
                let original_route_path =
                    format!("{parent_original_route_path}{}", seg.original_route_path);
                let metas = join_segment_metas(
                    &route_path,
                    &parent_route_path,
                    parent.and_then(|p| p.segment_metas.as_deref()),
                    create_segment_metas(&seg.route_path, Some(&seg.original_route_path))
                        .as_deref(),
                );
                let mut node = RouteNode::new(file_path, full_path);
                node.variable_name = variable_name;
                node.route_path = Some(route_path);
                node.original_route_path = Some(original_route_path);
                node.segment_metas = metas;
                node.fs_route_type = FsRouteType::PathlessLayout;
                node.virtual_parent_route_path = Some(virtual_parent);
                let kids = match children {
                    Some(c) => recurse(
                        config,
                        root,
                        full_dir,
                        Some(c),
                        tokens,
                        Some(&node),
                        warnings,
                    )?,
                    None => Vec::new(),
                };
                out.push(Tree {
                    node,
                    children: kids,
                });
            }
        }
    }
    Ok(out)
}

fn parent_paths(parent: Option<&RouteNode>) -> (String, String, String) {
    let parent_route_path =
        remove_trailing_slash(parent.and_then(|p| p.route_path.as_deref()).unwrap_or("/"))
            .to_string();
    let parent_original_route_path = remove_trailing_slash(
        parent
            .and_then(|p| p.original_route_path.as_deref().or(p.route_path.as_deref()))
            .unwrap_or("/"),
    )
    .to_string();
    let virtual_parent = parent
        .and_then(|p| p.route_path.clone())
        .unwrap_or_else(|| format!("/{ROOT_PATH_ID}"));
    (
        parent_route_path,
        parent_original_route_path,
        virtual_parent,
    )
}

fn ensure_leading_underscore(id: &str) -> String {
    if id.starts_with('_') {
        id.to_string()
    } else {
        format!("_{id}")
    }
}
