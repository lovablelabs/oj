// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! `Generator.generatorInternal`, `handleNode` and `buildRouteTree`: the
//! crawl's nodes sorted, each route file transformed, the nodes linked into
//! a tree, and the tree's statements built.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::config::{Config, TokenRegexes};
use crate::emit::{ComponentPiece, Item, Stmt, TypeRef, is_nonempty, join_items, stmt};
use crate::node::{
    FsRouteType, NodeId, ROOT_PATH_ID, RouteNode, SegmentMeta, infer_full_path, infer_path,
    infer_to, is_segment_pathless, remove_layout_segments_and_underscores_with_escape,
    resolved_variable_name,
};
use crate::paths::{self, AddExtensions};
use crate::transform::{TransformResult, transform};
use crate::{Error, Result};

/// What a run produced. Nothing is written: the caller writes the tree and
/// the rewritten route files.
#[derive(Debug)]
pub struct Output {
    /// The generated tree, formatted when the config asks for it.
    pub route_tree: String,
    /// Route files whose `createFileRoute` call changed: (path, new text).
    pub route_files: Vec<(String, String)>,
    /// What the package would log as warnings.
    pub warnings: Vec<String>,
    /// Route files that export no `Route` (left out of the tree).
    pub skipped_no_route: Vec<String>,
    built: Built,
}

#[derive(Debug)]
struct Built {
    config: Config,
    /// The tokens' regexes, compiled once per run: the tree and the client
    /// tree sort by them, and the client tree's config differs from the
    /// run's in nothing that feeds them.
    tokens: TokenRegexes,
    root: RouteNode,
    nodes: Vec<RouteNode>,
    acc: Acc,
}

/// The static patterns, compiled once per process rather than once per node
/// (the group test runs for every node of every generation).
static GROUP_SEGMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\(.+\)").expect("static regex"));
static BRACED_PARAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{(-?\$)([^}]*)\}").expect("static regex"));
static COMPONENT_PIECE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[./](component|errorComponent|notFoundComponent|pendingComponent|loader|lazy)[.]")
        .expect("static regex")
});

#[derive(Default, Clone, Debug)]
struct Pieces {
    lazy: Option<NodeId>,
    loader: Option<NodeId>,
    component: Option<NodeId>,
    error_component: Option<NodeId>,
    not_found_component: Option<NodeId>,
    pending_component: Option<NodeId>,
}

impl Pieces {
    fn components(&self) -> [(&'static str, Option<NodeId>); 4] {
        [
            ("component", self.component),
            ("errorComponent", self.error_component),
            ("notFoundComponent", self.not_found_component),
            ("pendingComponent", self.pending_component),
        ]
    }

    fn has_component(&self) -> bool {
        self.components().iter().any(|(_, n)| n.is_some())
    }
}

#[derive(Default, Clone, Debug)]
struct Acc {
    route_tree: Vec<NodeId>,
    route_nodes: Vec<NodeId>,
    pieces_by_path: HashMap<String, Pieces>,
    nodes_by_path: HashMap<String, NodeId>,
}

/// A run that failed, with the route files it had brought in line before
/// it did: the package writes each file as it is processed and fails the
/// tree afterwards, so a conflict in one file leaves no other's id stale.
/// The warnings logged by then come along too: the package prints each as
/// it is found, so a bad param name is reported even when another file
/// fails the run.
#[derive(Debug)]
pub struct Failure {
    pub error: Error,
    /// Route files whose `createFileRoute` call changed: (path, new text).
    pub route_files: Vec<(String, String)>,
    /// What the package would have logged as warnings before it failed.
    pub warnings: Vec<String>,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for Failure {}

/// `generatorInternal` for one run.
pub fn generate(root: &str, config: &Config) -> std::result::Result<Output, Failure> {
    let mut route_files = Vec::new();
    let mut warnings = Vec::new();
    run(root, config, &mut route_files, &mut warnings).map_err(|error| Failure {
        error,
        route_files,
        warnings,
    })
}

fn run(
    root: &str,
    config: &Config,
    route_files: &mut Vec<(String, String)>,
    warnings: &mut Vec<String>,
) -> Result<Output> {
    let tokens = TokenRegexes::new(config)?;
    let crawl = if config.virtual_route_config.is_some() {
        crate::virtual_routes::get_route_nodes(config, root, &tokens)?
    } else {
        crate::physical::get_route_nodes(config, root, &tokens)?
    };
    let Some(root_node) = crawl.root else {
        let mut msg = "rootRouteNode must not be undefined. Make sure you've added your root route into the route-tree.".to_string();
        if config.virtual_route_config.is_none() {
            let ext = if config.disable_types { "js" } else { "tsx" };
            msg.push_str(&format!(
                "\nMake sure that you add a \"{ROOT_PATH_ID}.{ext}\" file to your routes directory.\nAdd the file in: \"{}/{ROOT_PATH_ID}.{ext}\"",
                config.routes_directory
            ));
        }
        return Err(Error::Route(msg));
    };
    warnings.extend(crawl.warnings);
    let mut nodes = crawl.nodes;

    // handleRootNode: the file must exist; an empty one would be scaffolded.
    match std::fs::read_to_string(&root_node.full_path) {
        Ok(s) if s.is_empty() => {
            return Err(Error::Unsupported(format!(
                "root route {} is empty and would be scaffolded",
                root_node.full_path
            )));
        }
        Ok(_) => {}
        Err(_) => {
            return Err(Error::Route(format!(
                "⚠️ expected root route to exist at {}",
                root_node.full_path
            )));
        }
    }

    let root_route_path = format!("/{ROOT_PATH_ID}");
    let pre: Vec<NodeId> = multi_sort_by(nodes.len(), |i| {
        let d = &nodes[i];
        let rp = d.route_path.as_deref();
        vec![
            Some(Key::Int(if rp == Some("/") { -1 } else { 1 })),
            rp.map(|p| Key::Int(paths::count_slash_separated_parts(p) as i64)),
            Some(Key::Int(if tokens.index.filename.is_match(&d.file_path) {
                1
            } else {
                -1
            })),
            Some(Key::Int(if COMPONENT_PIECE.is_match(&d.file_path) {
                1
            } else {
                -1
            })),
            Some(Key::Int(if tokens.route.filename.is_match(&d.file_path) {
                -1
            } else {
                1
            })),
            Some(Key::Int(if rp.is_some_and(|p| p.ends_with('/')) {
                -1
            } else {
                1
            })),
            rp.map(|p| Key::Str(p.to_string())),
        ]
    })
    .into_iter()
    .filter(|&i| {
        let d = &nodes[i];
        if d.route_path() == root_route_path {
            d.fs_route_type.is_piece()
        } else {
            true
        }
    })
    .collect();

    let mut skipped = Vec::new();
    let mut route_errors = Vec::new();
    let mut route_file_result: Vec<NodeId> = Vec::new();
    for &id in &pre {
        if nodes[id].is_virtual {
            continue;
        }
        match process_route_node_file(&mut nodes[id], config, warnings, &mut skipped, route_files) {
            Ok(true) => route_file_result.push(id),
            Ok(false) => {}
            Err(Error::Route(msg)) => route_errors.push(msg),
            Err(unsupported) => return Err(unsupported),
        }
    }
    if !route_errors.is_empty() {
        return Err(Error::Route(route_errors.join(",")));
    }

    for n in nodes.iter_mut() {
        n.children = None;
    }

    let prefix_map = route_prefix_map(&nodes, &route_file_result);
    let mut acc = Acc::default();
    for &id in &route_file_result {
        handle_node(id, &mut nodes, &mut acc, &prefix_map);
    }

    let built = Built {
        config: config.clone(),
        tokens,
        root: root_node,
        nodes,
        acc,
    };
    let route_tree = build_route_tree(&built, &built.config)?;
    Ok(Output {
        route_tree,
        route_files: std::mem::take(route_files),
        warnings: std::mem::take(warnings),
        skipped_no_route: skipped,
        built,
    })
}

impl Output {
    /// The tree for a Start client bundle: server-only subtrees pruned
    /// (`pruneServerOnlySubtrees`), no types, no formatting, no header or
    /// footer.
    pub fn client_tree(&self) -> Result<String> {
        let b = &self.built;
        let mut nodes = b.nodes.clone();
        let mut kept: Vec<NodeId> = Vec::new();
        let mut pruned_children: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
        fn prune(
            id: Option<NodeId>,
            children: &[NodeId],
            nodes: &[RouteNode],
            kept: &mut Vec<NodeId>,
            pruned_children: &mut HashMap<NodeId, Vec<NodeId>>,
        ) -> Option<Vec<NodeId>> {
            let mut new_children = Vec::new();
            for &c in children {
                let grand = nodes[c].children.clone().unwrap_or_default();
                if prune(Some(c), &grand, nodes, kept, pruned_children).is_some() {
                    new_children.push(c);
                }
            }
            if let Some(id) = id {
                let props = nodes[id].create_file_route_props.as_ref();
                let server_only = props.is_some_and(|p| p.contains("server") && p.len() == 1);
                if server_only && new_children.is_empty() {
                    return None;
                }
                kept.push(id);
                pruned_children.insert(id, new_children.clone());
            }
            Some(new_children)
        }
        let route_tree = prune(
            None,
            &b.acc.route_tree,
            &nodes,
            &mut kept,
            &mut pruned_children,
        )
        .unwrap_or_default();
        let kept_set: std::collections::HashSet<NodeId> = kept.iter().copied().collect();
        for (id, children) in pruned_children {
            nodes[id].children = Some(children);
        }
        let acc = Acc {
            route_tree,
            route_nodes: b
                .acc
                .route_nodes
                .iter()
                .copied()
                .filter(|id| kept_set.contains(id))
                .collect(),
            pieces_by_path: b.acc.pieces_by_path.clone(),
            nodes_by_path: b.acc.nodes_by_path.clone(),
        };
        let mut config = b.config.clone();
        config.disable_types = true;
        config.enable_route_tree_formatting = false;
        config.route_tree_file_header = Vec::new();
        config.route_tree_file_footer = Vec::new();
        let built = Built {
            config: config.clone(),
            tokens: b.tokens.clone(),
            root: b.root.clone(),
            nodes,
            acc,
        };
        build_route_tree(&built, &config)
    }

    /// The routes manifest Start's build plugins read: every route's file
    /// and children by route path, and the paths a prerender may visit.
    pub fn manifest(&self) -> Value {
        let b = &self.built;
        let rp = |id: NodeId| Value::from(b.nodes[id].route_path.clone());
        let mut routes = Map::new();
        routes.insert(
            "__root__".into(),
            json!({
                "filePath": b.root.full_path,
                "children": b.acc.route_tree.iter().map(|&c| rp(c)).collect::<Vec<_>>(),
            }),
        );
        for &id in &b.acc.route_nodes {
            let n = &b.nodes[id];
            let mut entry = Map::new();
            entry.insert("filePath".into(), Value::from(n.full_path.clone()));
            if let Some(children) = &n.children {
                entry.insert(
                    "children".into(),
                    Value::Array(children.iter().map(|&c| rp(c)).collect()),
                );
            }
            routes.insert(
                n.route_path.clone().unwrap_or_else(|| "undefined".into()),
                Value::Object(entry),
            );
        }
        let mut prerenderable: Vec<String> = vec!["/".into()];
        for &id in &b.acc.route_nodes {
            let n = &b.nodes[id];
            let Some(path) = &n.route_path else { continue };
            if path.is_empty() || n.is_non_path || path.contains('$') {
                continue;
            }
            if !n
                .create_file_route_props
                .as_ref()
                .is_some_and(|p| p.contains("component"))
            {
                continue;
            }
            let full = infer_full_path(n);
            if !prerenderable.contains(&full) {
                prerenderable.push(full);
            }
        }
        json!({
            "routes": Value::Object(routes),
            "prerenderable": prerenderable.into_iter().map(|p| json!({ "path": p })).collect::<Vec<_>>(),
        })
    }
}

// ---- sorting ----

#[derive(Clone, Debug, PartialEq)]
enum Key {
    Int(i64),
    Str(String),
}

impl Key {
    /// JavaScript's `>` on two keys of one accessor.
    fn gt(&self, other: &Key) -> bool {
        match (self, other) {
            (Key::Int(a), Key::Int(b)) => a > b,
            (Key::Str(a), Key::Str(b)) => a.encode_utf16().gt(b.encode_utf16()),
            (Key::Str(a), Key::Int(b)) => a.parse::<f64>().is_ok_and(|a| a > *b as f64),
            (Key::Int(a), Key::Str(b)) => b.parse::<f64>().is_ok_and(|b| (*a as f64) > b),
        }
    }
}

/// `multiSortBy`: a stable sort by several keys, `undefined` keys last.
fn multi_sort_by(len: usize, keys: impl Fn(usize) -> Vec<Option<Key>>) -> Vec<usize> {
    let keyed: Vec<Vec<Option<Key>>> = (0..len).map(&keys).collect();
    let mut order: Vec<usize> = (0..len).collect();
    order.sort_by(|&a, &b| {
        for (ka, kb) in keyed[a].iter().zip(keyed[b].iter()) {
            match (ka, kb) {
                (None, None) => continue,
                (None, Some(_)) => return std::cmp::Ordering::Greater,
                (Some(_), None) => return std::cmp::Ordering::Less,
                (Some(x), Some(y)) => {
                    if x == y {
                        continue;
                    }
                    return if x.gt(y) {
                        std::cmp::Ordering::Greater
                    } else {
                        std::cmp::Ordering::Less
                    };
                }
            }
        }
        a.cmp(&b)
    });
    order
}

/// `sortRouteNodes`.
fn sort_route_nodes(nodes: &[RouteNode], ids: &[NodeId], index_segment: &Regex) -> Vec<NodeId> {
    let root_route_path = format!("/{ROOT_PATH_ID}");
    multi_sort_by(ids.len(), |i| {
        let d = &nodes[ids[i]];
        let rp = d.route_path.as_deref();
        let last = rp
            .map(|p| p.split('/').rfind(|s| !s.is_empty()).unwrap_or(""))
            .unwrap_or("");
        vec![
            Some(Key::Int(
                if rp.is_some_and(|p| p.contains(&root_route_path)) {
                    -1
                } else {
                    1
                },
            )),
            rp.map(|p| Key::Int(paths::count_slash_separated_parts(p) as i64)),
            Some(Key::Int(if index_segment.is_match(last) { -1 } else { 1 })),
            rp.map(|p| Key::Str(p.to_string())),
        ]
    })
    .into_iter()
    .map(|i| ids[i])
    .collect()
}

// ---- route files ----

/// `processRouteNodeFile`: `Ok(true)` when the node joins the tree,
/// `Ok(false)` when it is left out.
fn process_route_node_file(
    node: &mut RouteNode,
    config: &Config,
    warnings: &mut Vec<String>,
    skipped: &mut Vec<String>,
    route_files: &mut Vec<(String, String)>,
) -> Result<bool> {
    let source = match std::fs::read_to_string(&node.full_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::Route(format!(
                "⚠️ File {} does not exist",
                node.full_path
            )));
        }
        Err(e) => {
            return Err(Error::Route(format!("cannot read {}: {e}", node.full_path)));
        }
    };
    if let Some(rp) = &node.route_path {
        validate_route_params(rp, &node.file_path, warnings);
    }
    if source.is_empty() {
        let is_piece = matches!(
            node.fs_route_type,
            FsRouteType::Component
                | FsRouteType::PendingComponent
                | FsRouteType::ErrorComponent
                | FsRouteType::NotFoundComponent
                | FsRouteType::Loader
        );
        if is_piece {
            return Ok(false);
        }
        return Err(Error::Unsupported(format!(
            "route file {} is empty and would be scaffolded",
            node.full_path
        )));
    }
    if node.file_path.ends_with(".vue") {
        return Ok(true);
    }
    let out = transform(
        &source,
        &node.full_path,
        config.target,
        node.route_path(),
        node.fs_route_type == FsRouteType::Lazy,
    );
    if out.create_file_route_props.is_some() {
        node.create_file_route_props = out.create_file_route_props;
    }
    match out.result {
        TransformResult::NoRouteExport => {
            warnings.push(no_route_export_warning(&node.full_path, config));
            skipped.push(node.full_path.clone());
            Ok(false)
        }
        TransformResult::Error(msg) => Err(Error::Route(format!(
            "Error transforming route file {}: {msg}",
            node.full_path
        ))),
        TransformResult::Unsupported(why) => Err(Error::Unsupported(format!(
            "route file {} {why}",
            node.full_path
        ))),
        TransformResult::Modified(text) => {
            route_files.push((node.full_path.clone(), text));
            Ok(true)
        }
        TransformResult::NotModified => Ok(true),
    }
}

/// A header or footer entry as the tree prints it. Unformatted, the text
/// goes in as it is. Formatted, the package's Prettier pass restyles it,
/// so the entry's statements go through the printer when it has forms for
/// them (comments, named imports, Start's `declare module` block). Text
/// the printer has no form for is declined, whatever the style, so the
/// package runs and formats it: Prettier restyles a default import's
/// quotes or a one-line `declare global` block under the default style
/// too.
fn extra_lines(line: &str, config: &Config) -> Result<Vec<Item>> {
    // The assembly's `.filter(Boolean)`: an empty entry prints nothing,
    // formatted or not.
    if line.is_empty() {
        return Ok(Vec::new());
    }
    if !config.enable_route_tree_formatting {
        return Ok(stmt(Stmt::Verbatim(line.to_string())));
    }
    match crate::footer::items(line) {
        Some(items) => Ok(items),
        None => Err(Error::Unsupported(format!(
            "a routeTreeFileHeader/Footer entry needs formatting: {line:?}"
        ))),
    }
}

/// `validateRouteParams`: a warning per param whose name is no identifier.
/// The package's warning for a route file that exports no `Route`
/// (generator.ts `processRouteNodeFile`): the file, the rename that would
/// have it ignored and the pattern option, with the config's current values.
fn no_route_export_warning(full_path: &str, config: &Config) -> String {
    let (dir, name) = match full_path.rfind('/') {
        Some(i) => (&full_path[..i], &full_path[i + 1..]),
        None => ("", full_path),
    };
    let prefix = &config.route_file_ignore_prefix;
    let suggested = if dir.is_empty() {
        format!("{prefix}{name}")
    } else {
        format!("{dir}/{prefix}{name}")
    };
    let pattern = match &config.route_file_ignore_pattern {
        Some(pattern) if !pattern.is_empty() => format!("\"{pattern}\""),
        _ => "undefined".to_string(),
    };
    format!(
        "Warning: Route file \"{full_path}\" does not export a Route. This file will not be \
         included in the route tree.\n\nIf this file is not intended to be a route, you can \
         exclude it using one of these options:\n  1. Rename the file to \"{suggested}\" \
         (prefix with \"{prefix}\")\n  2. Use 'routeFileIgnorePattern' in your config to \
         match this file\n\nCurrent configuration:\n  routeFileIgnorePrefix: \
         \"{prefix}\"\n  routeFileIgnorePattern: {pattern}"
    )
}

fn validate_route_params(route_path: &str, file_path: &str, warnings: &mut Vec<String>) {
    if !route_path.contains('$') {
        return;
    }
    let valid = |name: &str| {
        let mut chars = name.chars();
        matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    };
    let mut names: Vec<String> = Vec::new();
    for segment in route_path.split('/') {
        if segment.is_empty() || !segment.contains('$') || segment == "$" || segment == "{$}" {
            continue;
        }
        if segment.starts_with('$') && !segment.contains('{') {
            let name = &segment[1..];
            if !name.is_empty() {
                names.push(name.to_string());
            }
            continue;
        }
        for cap in BRACED_PARAM.captures_iter(segment) {
            let name = &cap[2];
            if !name.is_empty() {
                names.push(name.to_string());
            }
        }
    }
    for name in names {
        if !valid(&name) {
            warnings.push(format!(
                "WARNING: Invalid param name \"{name}\" in route \"{route_path}\" (file: {file_path}). Param names must be valid JavaScript identifiers (match /[a-zA-Z_$][a-zA-Z0-9_$]*/)."
            ));
        }
    }
}

// ---- the tree ----

/// `RoutePrefixMap`: route path to node, pieces and the root left out.
fn route_prefix_map(nodes: &[RouteNode], ids: &[NodeId]) -> HashMap<String, NodeId> {
    let root_route_path = format!("/{ROOT_PATH_ID}");
    let mut map = HashMap::new();
    for &id in ids {
        let n = &nodes[id];
        let Some(rp) = &n.route_path else { continue };
        if rp.is_empty() || *rp == root_route_path || n.fs_route_type.is_piece() {
            continue;
        }
        map.insert(rp.clone(), id);
    }
    map
}

/// `RoutePrefixMap.findParent`.
fn find_prefix_parent(
    map: &HashMap<String, NodeId>,
    nodes: &[RouteNode],
    route_path: &str,
) -> Option<NodeId> {
    if route_path.is_empty() || route_path == "/" {
        return None;
    }
    let mut search = route_path.to_string();
    while !search.is_empty() {
        let Some(last_slash) = search.rfind('/') else {
            break;
        };
        if last_slash == 0 {
            break;
        }
        search.truncate(last_slash);
        if let Some(&p) = map.get(&search)
            && nodes[p].route_path() != route_path
        {
            return Some(p);
        }
    }
    None
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `getRoutePathSegmentMetadataForPath`.
fn segment_metas_for_path(
    node: &RouteNode,
    route_path: &str,
    parent_route_path: Option<&str>,
) -> Option<Vec<Option<SegmentMeta>>> {
    let metas = node.segment_metas.as_ref()?;
    let segments: Vec<&str> = route_path.split('/').collect();
    let mut result: Vec<Option<SegmentMeta>> = vec![None; segments.len()];
    let parent_count = paths::count_route_path_segments(parent_route_path.unwrap_or("/"));
    let mut has = false;
    let mut count = 0;
    for (i, seg) in segments.iter().enumerate() {
        if seg.is_empty() {
            continue;
        }
        let source_index = parent_count + count + 1;
        result[i] = metas.get(source_index).copied().flatten();
        has |= result[i].is_some();
        count += 1;
    }
    has.then_some(result)
}

/// JavaScript's `s.replace(pattern, '') || '/'`.
fn strip_or_root(s: &str, pattern: &str) -> String {
    let out = paths::replace_first(s, pattern, "");
    if out.is_empty() { "/".into() } else { out }
}

/// `Generator.handleNode`.
fn handle_node(
    id: NodeId,
    nodes: &mut Vec<RouteNode>,
    acc: &mut Acc,
    prefix_map: &HashMap<String, NodeId>,
) {
    let root_route_path = format!("/{ROOT_PATH_ID}");
    let route_path = nodes[id].route_path.clone();
    let mut parent = route_path
        .as_deref()
        .and_then(|rp| find_prefix_parent(prefix_map, nodes, rp));

    if let Some(rp) = &route_path {
        let mut search = rp.clone();
        while !search.is_empty() {
            let Some(last_slash) = search.rfind('/') else {
                break;
            };
            if last_slash == 0 {
                break;
            }
            search.truncate(last_slash);
            if let Some(&candidate) = acc.nodes_by_path.get(&search)
                && nodes[candidate].route_path != route_path
            {
                if Some(candidate) != parent {
                    let closer = match parent {
                        None => true,
                        Some(p) => {
                            utf16_len(nodes[candidate].route_path())
                                > utf16_len(nodes[p].route_path())
                        }
                    };
                    if closer {
                        parent = Some(candidate);
                    }
                }
                break;
            }
        }
    }

    if let Some(vp) = nodes[id].virtual_parent_route_path.clone() {
        if let Some(&explicit) = acc.nodes_by_path.get(&vp) {
            parent = Some(explicit);
        } else if vp == root_route_path {
            parent = None;
        }
    }

    if let Some(p) = parent {
        nodes[id].parent = Some(p);
    }
    let parent = nodes[id].parent;
    let (parent_route_path, parent_original) = match parent {
        Some(p) => (
            nodes[p].route_path.clone(),
            nodes[p].original_route_path.clone(),
        ),
        None => (None, None),
    };

    // determineNodePath
    nodes[id].path = match parent {
        Some(_) => Some(match &route_path {
            Some(rp) => strip_or_root(rp, parent_route_path.as_deref().unwrap_or("")),
            None => "/".into(),
        }),
        None => route_path.clone(),
    };

    let path = nodes[id].path.clone();
    let trimmed_path = paths::trim_path_left(path.as_deref().unwrap_or("")).to_string();
    let original_path = match (&nodes[id].original_route_path, &parent_original) {
        (Some(o), Some(po)) if parent.is_some() => Some(strip_or_root(o, po)),
        _ => nodes[id].original_route_path.clone(),
    };
    let metas = segment_metas_for_path(
        &nodes[id],
        path.as_deref().unwrap_or("/"),
        parent_route_path.as_deref(),
    );
    let trimmed_original =
        paths::trim_path_left(original_path.as_deref().unwrap_or("")).to_string();
    let split: Vec<&str> = trimmed_path.split('/').collect();
    let path_split_len = path.as_deref().unwrap_or("").split('/').count();
    let original_split: Vec<&str> = trimmed_original.split('/').collect();
    let last_route_segment = split.last().copied().unwrap_or(&trimmed_path);
    let last_original_segment = original_split.last().copied().unwrap_or(&trimmed_original);
    let last_meta = metas
        .as_ref()
        .and_then(|m| m.get(path_split_len - 1).copied().flatten());
    nodes[id].is_non_path = (!last_meta.is_some_and(|m| m.literal_leading_underscore)
        && is_segment_pathless(last_route_segment, last_original_segment))
        || split.iter().all(|part| GROUP_SEGMENT.is_match(part));

    let mut cleaned = paths::remove_groups(&remove_layout_segments_and_underscores_with_escape(
        path.as_deref(),
        original_path.as_deref(),
        metas.as_deref(),
    ));
    if matches!(
        nodes[id].fs_route_type,
        FsRouteType::Layout | FsRouteType::PathlessLayout
    ) {
        cleaned = paths::remove_trailing_slash(&cleaned).to_string();
    }
    nodes[id].cleaned_path = Some(cleaned);

    if !nodes[id].is_virtual && nodes[id].fs_route_type.is_piece() {
        let key = nodes[id].route_path().to_string();
        let pieces = acc.pieces_by_path.entry(key.clone()).or_default();
        match nodes[id].fs_route_type {
            FsRouteType::Lazy => pieces.lazy = Some(id),
            FsRouteType::Loader => pieces.loader = Some(id),
            FsRouteType::Component => pieces.component = Some(id),
            FsRouteType::ErrorComponent => pieces.error_component = Some(id),
            FsRouteType::NotFoundComponent => pieces.not_found_component = Some(id),
            FsRouteType::PendingComponent => pieces.pending_component = Some(id),
            _ => unreachable!(),
        }
        if !acc.nodes_by_path.contains_key(&key) && key != root_route_path {
            let mut clone = nodes[id].clone();
            clone.is_virtual = true;
            clone.fs_route_type = FsRouteType::Static;
            let cid = nodes.len();
            nodes.push(clone);
            handle_node(cid, nodes, acc, prefix_map);
        }
        return;
    }

    let is_pathless_layout_with_path = nodes[id].fs_route_type == FsRouteType::PathlessLayout
        && nodes[id]
            .cleaned_path
            .as_deref()
            .is_some_and(|c| !c.is_empty());
    if !nodes[id].is_virtual && is_pathless_layout_with_path {
        let immediate_parent_path = {
            let p = paths::remove_last_segment_from_path(route_path.as_deref().unwrap_or("/"));
            if p.is_empty() { "/".to_string() } else { p }
        };
        let immediate_parent_original = {
            let p = paths::remove_last_segment_from_path(
                nodes[id].original_route_path.as_deref().unwrap_or("/"),
            );
            if p.is_empty() { "/".to_string() } else { p }
        };
        let mut search = immediate_parent_path.clone();
        while !search.is_empty() {
            if let Some(&candidate) = acc.nodes_by_path.get(&search)
                && !nodes[candidate].is_virtual
                && nodes[candidate].path.as_deref() != Some("/")
            {
                let c_rp = nodes[candidate].route_path.clone().unwrap_or_default();
                let c_orig = nodes[candidate]
                    .original_route_path
                    .clone()
                    .unwrap_or_default();
                nodes[id].parent = Some(candidate);
                nodes[id].path = Some(match &route_path {
                    Some(rp) => strip_or_root(rp, &c_rp),
                    None => "/".into(),
                });
                let relative = strip_or_root(&immediate_parent_path, &c_rp);
                let original_relative = strip_or_root(&immediate_parent_original, &c_orig);
                let metas = segment_metas_for_path(
                    &nodes[id],
                    &relative,
                    nodes[candidate].route_path.as_deref(),
                );
                nodes[id].cleaned_path = Some(paths::remove_groups(
                    &remove_layout_segments_and_underscores_with_escape(
                        Some(&relative),
                        Some(&original_relative),
                        metas.as_deref(),
                    ),
                ));
                break;
            }
            if search == "/" {
                break;
            }
            let next = paths::remove_last_segment_from_path(&search);
            search = if next.is_empty() { "/".into() } else { next };
        }
    }

    match nodes[id].parent {
        Some(p) => nodes[p].children.get_or_insert_with(Vec::new).push(id),
        None => acc.route_tree.push(id),
    }
    acc.route_nodes.push(id);
    if let Some(rp) = &route_path
        && !rp.is_empty()
    {
        acc.nodes_by_path.insert(rp.clone(), id);
    }
}

// ---- building ----

/// A `Map` keyed by string: insertion order kept, a later `set` of a key
/// keeps the first position.
#[derive(Default)]
struct OrderedMap {
    keys: Vec<String>,
    values: HashMap<String, NodeId>,
}

impl OrderedMap {
    fn get(&self, k: &str) -> Option<NodeId> {
        self.values.get(k).copied()
    }
    fn set(&mut self, k: String, v: NodeId) {
        if !self.values.contains_key(&k) {
            self.keys.push(k.clone());
        }
        self.values.insert(k, v);
    }
    fn entries(&self) -> impl Iterator<Item = (&str, NodeId)> {
        self.keys.iter().map(|k| (k.as_str(), self.values[k]))
    }
}

fn is_index(n: &RouteNode) -> bool {
    n.route_path.as_deref().is_some_and(|p| p.ends_with('/'))
}

fn is_pathless(n: &RouteNode) -> bool {
    n.fs_route_type == FsRouteType::PathlessLayout
}

fn by_full_path(nodes: &[RouteNode], ids: &[NodeId]) -> OrderedMap {
    let mut map = OrderedMap::default();
    for &id in ids {
        let n = &nodes[id];
        let full = infer_full_path(n);
        if full == "/"
            && let Some(existing) = map.get("/")
            && nodes[existing].cleaned_path.as_deref() == Some("/")
            && n.cleaned_path.as_deref() != Some("/")
        {
            continue;
        }
        if let Some(existing) = map.get(&full) {
            let e = &nodes[existing];
            if is_pathless(n) != is_pathless(e) && is_pathless(n) {
                continue;
            }
        }
        map.set(full, id);
    }
    map
}

fn by_to(nodes: &[RouteNode], ids: &[NodeId]) -> OrderedMap {
    let mut map = OrderedMap::default();
    for &id in ids {
        let n = &nodes[id];
        // dedupeBranchesAndIndexRoutes
        if n.children.as_ref().is_some_and(|c| {
            c.iter()
                .any(|&c| nodes[c].cleaned_path.as_deref() == Some("/"))
        }) {
            continue;
        }
        let to = infer_to(n);
        if let Some(existing) = map.get(&to) {
            let e = &nodes[existing];
            let replace = if is_index(n) != is_index(e) {
                is_index(n)
            } else if is_pathless(n) != is_pathless(e) {
                !is_pathless(n)
            } else {
                true
            };
            if !replace {
                continue;
            }
        }
        map.set(to, id);
    }
    map
}

fn by_id(nodes: &[RouteNode], ids: &[NodeId]) -> OrderedMap {
    let mut map = OrderedMap::default();
    for &id in ids {
        map.set(nodes[id].route_path.clone().unwrap_or_default(), id);
    }
    map
}

/// `findParent`: the variable a node's `getParentRoute` returns.
fn parent_variable(nodes: &[RouteNode], id: NodeId) -> String {
    match nodes[id].parent {
        Some(p) => format!("{}Route", nodes[p].variable_name),
        None => "rootRouteImport".into(),
    }
}

fn replace_backslash(s: String) -> String {
    if s.contains('\\') {
        s.replace('\\', "/")
    } else {
        s
    }
}

/// `getImportPath`: the import of a route file from beside the tree.
fn import_path(node: &RouteNode, config: &Config, add_extensions: &AddExtensions) -> String {
    let full = paths::resolve(&config.routes_directory, &node.file_path);
    let rel = paths::relative(&paths::dirname(&config.generated_route_tree), &full);
    replace_backslash(paths::remove_ext(&rel, add_extensions))
}

/// A piece's import path: `.vue` files keep their extension.
fn piece_import_path(node: &RouteNode, config: &Config) -> String {
    if node.file_path.ends_with(".vue") {
        let full = paths::resolve(&config.routes_directory, &node.file_path);
        replace_backslash(paths::relative(
            &paths::dirname(&config.generated_route_tree),
            &full,
        ))
    } else {
        import_path(node, config, &config.add_extensions)
    }
}

struct ImportDecl {
    specifiers: Vec<(String, Option<String>)>,
    source: String,
}

/// `getImportForRouteNode`.
fn import_for_route_node(node: &RouteNode, config: &Config) -> ImportDecl {
    let source = if config.import_routes_using_absolute_paths {
        replace_backslash(paths::remove_ext(
            &paths::resolve(&config.routes_directory, &node.file_path),
            &config.add_extensions,
        ))
    } else {
        format!("./{}", import_path(node, config, &config.add_extensions))
    };
    ImportDecl {
        specifiers: vec![(
            "Route".into(),
            Some(format!("{}RouteImport", node.variable_name)),
        )],
        source,
    }
}

/// `mergeImportDeclarations`.
fn merge_imports(imports: Vec<ImportDecl>) -> Vec<ImportDecl> {
    let mut merged: Vec<ImportDecl> = Vec::new();
    for imp in imports {
        if let Some(existing) = merged.iter_mut().find(|e| e.source == imp.source) {
            for spec in imp.specifiers {
                if !existing.specifiers.contains(&spec) {
                    existing.specifiers.push(spec);
                }
            }
        } else {
            merged.push(imp);
        }
    }
    merged
}

fn import_stmt(d: ImportDecl) -> Vec<Item> {
    if d.specifiers.is_empty() {
        return Vec::new();
    }
    stmt(Stmt::Import {
        type_only: false,
        specifiers: d.specifiers,
        source: d.source,
    })
}

fn component_pieces(nodes: &[RouteNode], pieces: &Pieces, config: &Config) -> Vec<ComponentPiece> {
    pieces
        .components()
        .iter()
        .filter_map(|(key, id)| {
            id.map(|id| {
                let n = &nodes[id];
                ComponentPiece {
                    key,
                    import_path: piece_import_path(n, config),
                    export_name: if n.file_path.ends_with(".vue") {
                        "default".into()
                    } else {
                        (*key).to_string()
                    },
                }
            })
        })
        .collect()
}

/// `buildRouteTreeConfig`: the children consts of each route with children.
fn build_route_tree_config(
    nodes: &[RouteNode],
    ids: &[NodeId],
    disable_types: bool,
) -> Vec<Vec<Item>> {
    let mut out = Vec::new();
    for &id in ids {
        let n = &nodes[id];
        if n.fs_route_type == FsRouteType::Root {
            continue;
        }
        if n.fs_route_type == FsRouteType::PathlessLayout && !n.has_children() {
            continue;
        }
        if !n.has_children() {
            continue;
        }
        let children = n.children.as_deref().unwrap_or(&[]);
        let route = n.variable_name.clone();
        let child_configs = build_route_tree_config(nodes, children, disable_types);
        let interface = if disable_types {
            Vec::new()
        } else {
            stmt(Stmt::Interface {
                export: false,
                name: format!("{route}RouteChildren"),
                members: children
                    .iter()
                    .map(|&c| {
                        (
                            format!("{}Route", nodes[c].variable_name),
                            TypeRef::Typeof(resolved_variable_name(&nodes[c])),
                        )
                    })
                    .collect(),
            })
        };
        let children_const = stmt(Stmt::ChildrenConst {
            export: false,
            name: format!("{route}RouteChildren"),
            type_name: (!disable_types).then(|| format!("{route}RouteChildren")),
            props: children
                .iter()
                .map(|&c| {
                    (
                        format!("{}Route", nodes[c].variable_name),
                        resolved_variable_name(&nodes[c]),
                    )
                })
                .collect(),
        });
        let with_children = stmt(Stmt::WithChildren {
            variable: format!("{route}RouteWithChildren"),
            route: format!("{route}Route"),
            children: format!("{route}RouteChildren"),
        });
        out.push(join_items(
            vec![
                join_items(child_configs, 1),
                interface,
                children_const,
                with_children,
            ],
            2,
        ));
    }
    out
}

/// `checkRouteFullPathUniqueness`.
fn check_route_full_path_uniqueness(
    nodes: &[RouteNode],
    ids: &[NodeId],
    config: &Config,
) -> Result<()> {
    let empty: Vec<NodeId> = ids
        .iter()
        .copied()
        .filter(|&id| nodes[id].route_path.as_deref() == Some(""))
        .collect();
    if !empty.is_empty() {
        let files: Vec<String> = empty
            .iter()
            .map(|&id| paths::resolve(&config.routes_directory, &nodes[id].file_path))
            .collect();
        return Err(Error::Route(format!(
            "Invalid route path \"\" was found. Root routes must be defined via __root.tsx (createRootRoute), not createFileRoute('') or a route file that resolves to an empty path.\nConflicting files: \n {}\n",
            files.join("\n ")
        )));
    }
    let keys: Vec<String> = ids.iter().map(|&id| infer_full_path(&nodes[id])).collect();
    let mut duplicates: Vec<&str> = Vec::new();
    for (i, k) in keys.iter().enumerate() {
        if keys.iter().position(|x| x == k) != Some(i) {
            duplicates.push(k);
        }
    }
    if duplicates.is_empty() {
        return Ok(());
    }
    let conflicting: Vec<usize> = (0..ids.len())
        .filter(|&i| duplicates.contains(&keys[i].as_str()))
        .collect();
    let paths_list: Vec<String> = conflicting
        .iter()
        .map(|&i| format!("\"{}\"", keys[i]))
        .collect();
    let files: Vec<String> = conflicting
        .iter()
        .map(|&i| paths::resolve(&config.routes_directory, &nodes[ids[i]].file_path))
        .collect();
    Err(Error::Route(format!(
        "Conflicting configuration paths were found for the following route{}: {}.\nPlease ensure each Route has a unique full path.\nConflicting files: \n {}\n",
        if conflicting.len() > 1 { "s" } else { "" },
        paths_list.join(", "),
        files.join("\n ")
    )))
}

/// `Generator.buildRouteTree`.
fn build_route_tree(built: &Built, config: &Config) -> Result<String> {
    let nodes = &built.nodes;
    let acc = &built.acc;
    let sorted = sort_route_nodes(nodes, &acc.route_nodes, &built.tokens.index.segment);
    let full_pkg = config.target.full_pkg();
    let root_route_path = format!("/{ROOT_PATH_ID}");

    let mut route_imports: Vec<ImportDecl> = Vec::new();
    let mut virtual_route_nodes: Vec<Vec<Item>> = Vec::new();
    for &id in &sorted {
        let n = &nodes[id];
        if n.is_virtual {
            virtual_route_nodes.push(stmt(Stmt::VirtualRoute {
                variable: n.variable_name.clone(),
                route_path: n.route_path.clone().unwrap_or_else(|| "undefined".into()),
            }));
        } else {
            route_imports.push(import_for_route_node(n, config));
        }
    }

    let mut imports: Vec<ImportDecl> = Vec::new();
    if !virtual_route_nodes.is_empty() {
        imports.push(ImportDecl {
            specifiers: vec![("createFileRoute".into(), None)],
            source: full_pkg.to_string(),
        });
    }
    let mut has_component_pieces = false;
    let mut has_loader_pieces = false;
    for &id in &sorted {
        if let Some(p) = acc.pieces_by_path.get(nodes[id].route_path()) {
            if p.has_component() {
                has_component_pieces = true;
            }
            if p.loader.is_some() {
                has_loader_pieces = true;
            }
            if has_component_pieces && has_loader_pieces {
                break;
            }
        }
    }
    if has_component_pieces || has_loader_pieces {
        let mut specifiers = Vec::new();
        if has_component_pieces {
            specifiers.push(("lazyRouteComponent".to_string(), None));
        }
        if has_loader_pieces {
            specifiers.push(("lazyFn".to_string(), None));
        }
        imports.push(ImportDecl {
            specifiers,
            source: full_pkg.to_string(),
        });
    }

    let route_tree_config = build_route_tree_config(nodes, &acc.route_tree, config.disable_types);

    let empty_pieces = Pieces::default();
    let create_update_routes: Vec<Vec<Item>> = sorted
        .iter()
        .map(|&id| {
            let n = &nodes[id];
            let pieces = acc
                .pieces_by_path
                .get(n.route_path())
                .unwrap_or(&empty_pieces);
            let with_path = !n.is_non_path
                || (n.fs_route_type == FsRouteType::PathlessLayout
                    && n.cleaned_path.as_deref().is_some_and(|c| !c.is_empty()));
            stmt(Stmt::RouteUpdate {
                variable: n.variable_name.clone(),
                id: n.path.clone().unwrap_or_else(|| "undefined".into()),
                path: with_path
                    .then(|| n.cleaned_path.clone().unwrap_or_else(|| "undefined".into())),
                parent: parent_variable(nodes, id),
                as_any: !config.disable_types,
                loader: pieces
                    .loader
                    .map(|l| import_path(&nodes[l], config, &config.add_extensions)),
                components: component_pieces(nodes, pieces, config),
                lazy: pieces.lazy.map(|l| {
                    let ln = &nodes[l];
                    (
                        piece_import_path(ln, config),
                        if ln.file_path.ends_with(".vue") {
                            "d.default"
                        } else {
                            "d.Route"
                        },
                    )
                }),
            })
        })
        .collect();

    let root_components = acc
        .pieces_by_path
        .get(&root_route_path)
        .map(|p| component_pieces(nodes, p, config))
        .unwrap_or_default();

    let mut file_routes_by_full_path: Vec<Item> = Vec::new();
    let mut file_routes_by_path_interface: Vec<Item> = Vec::new();
    if !config.disable_types {
        let by_full = by_full_path(nodes, &acc.route_nodes);
        let by_to = by_to(nodes, &acc.route_nodes);
        let by_id = by_id(nodes, &acc.route_nodes);
        let typeof_resolved = |id: NodeId| TypeRef::Typeof(resolved_variable_name(&nodes[id]));
        let full_paths: Vec<String> = by_full
            .entries()
            .filter(|(k, _)| !k.is_empty())
            .map(|(k, _)| k.to_string())
            .collect();
        let tos: Vec<String> = by_to
            .entries()
            .filter(|(k, _)| !k.is_empty())
            .map(|(k, _)| k.to_string())
            .collect();
        let mut ids: Vec<String> = vec!["__root__".into()];
        ids.extend(by_id.entries().map(|(k, _)| k.to_string()));
        let mut by_id_members = vec![(
            "__root__".to_string(),
            TypeRef::Typeof("rootRouteImport".into()),
        )];
        by_id_members.extend(
            by_id
                .entries()
                .map(|(k, id)| (k.to_string(), typeof_resolved(id))),
        );
        let interfaces = vec![
            stmt(Stmt::Interface {
                export: true,
                name: "FileRoutesByFullPath".into(),
                members: by_full
                    .entries()
                    .filter(|(k, _)| !k.is_empty())
                    .map(|(k, id)| (k.to_string(), typeof_resolved(id)))
                    .collect(),
            }),
            stmt(Stmt::Interface {
                export: true,
                name: "FileRoutesByTo".into(),
                members: by_to
                    .entries()
                    .filter(|(k, _)| !k.is_empty())
                    .map(|(k, id)| (k.to_string(), typeof_resolved(id)))
                    .collect(),
            }),
            stmt(Stmt::Interface {
                export: true,
                name: "FileRoutesById".into(),
                members: by_id_members,
            }),
            stmt(Stmt::Interface {
                export: true,
                name: "FileRouteTypes".into(),
                members: vec![
                    (
                        "fileRoutesByFullPath".into(),
                        TypeRef::Name("FileRoutesByFullPath".into()),
                    ),
                    (
                        "fullPaths".into(),
                        if acc.route_nodes.is_empty() {
                            TypeRef::Name("never".into())
                        } else {
                            TypeRef::Union(full_paths)
                        },
                    ),
                    (
                        "fileRoutesByTo".into(),
                        TypeRef::Name("FileRoutesByTo".into()),
                    ),
                    (
                        "to".into(),
                        if acc.route_nodes.is_empty() {
                            TypeRef::Name("never".into())
                        } else {
                            TypeRef::Union(tos)
                        },
                    ),
                    ("id".into(), TypeRef::Union(ids)),
                    (
                        "fileRoutesById".into(),
                        TypeRef::Name("FileRoutesById".into()),
                    ),
                ],
            }),
            stmt(Stmt::Interface {
                export: true,
                name: "RootRouteChildren".into(),
                members: acc
                    .route_tree
                    .iter()
                    .map(|&c| {
                        (
                            format!("{}Route", nodes[c].variable_name),
                            typeof_resolved(c),
                        )
                    })
                    .collect(),
            }),
        ];
        file_routes_by_full_path = join_items(interfaces, 1);
        file_routes_by_path_interface = stmt(Stmt::DeclareModule {
            module: full_pkg.to_string(),
            interface_name: "FileRoutesByPath".into(),
            entries: sorted
                .iter()
                .map(|&id| {
                    let n = &nodes[id];
                    let rp = n.route_path.clone().unwrap_or_else(|| "undefined".into());
                    (
                        rp.clone(),
                        vec![
                            ("id", TypeRef::Lit(rp)),
                            ("path", TypeRef::Lit(infer_path(n))),
                            ("fullPath", TypeRef::Lit(infer_full_path(n))),
                            (
                                "preLoaderRoute",
                                TypeRef::Typeof(format!("{}RouteImport", n.variable_name)),
                            ),
                            ("parentRoute", TypeRef::Typeof(parent_variable(nodes, id))),
                        ],
                    )
                })
                .collect(),
        });
    }

    let route_tree = join_items(
        vec![
            stmt(Stmt::ChildrenConst {
                export: false,
                name: "rootRouteChildren".into(),
                type_name: (!config.disable_types).then(|| "RootRouteChildren".to_string()),
                props: acc
                    .route_tree
                    .iter()
                    .map(|&c| {
                        (
                            format!("{}Route", nodes[c].variable_name),
                            resolved_variable_name(&nodes[c]),
                        )
                    })
                    .collect(),
            }),
            stmt(Stmt::RootRouteTree {
                components: root_components,
                file_types: !config.disable_types,
            }),
        ],
        1,
    );

    let unique: Vec<NodeId> = sorted
        .iter()
        .copied()
        .filter(|&id| nodes[id].children.is_none() && nodes[id].fs_route_type != FsRouteType::Lazy)
        .collect();
    check_route_full_path_uniqueness(nodes, &unique, config)?;

    let import_statements: Vec<Vec<Item>> = merge_imports(imports)
        .into_iter()
        .map(import_stmt)
        .collect();
    route_imports.insert(0, import_for_route_node(&built.root, config));
    let route_import_statements: Vec<Vec<Item>> = merge_imports(route_imports)
        .into_iter()
        .map(import_stmt)
        .collect();

    let mut pieces: Vec<Vec<Item>> = Vec::new();
    for line in &config.route_tree_file_header {
        pieces.push(extra_lines(line, config)?);
    }
    pieces.push(stmt(Stmt::Verbatim(
        "// This file was automatically generated by TanStack Router.\n// You should NOT make any changes in this file as it will be overwritten.\n// Additionally, you should also exclude this file from your linter and/or formatter to prevent it from being checked or modified.".into(),
    )));
    pieces.push(join_items(import_statements, 1));
    pieces.push(join_items(route_import_statements, 1));
    pieces.push(join_items(virtual_route_nodes, 1));
    pieces.push(join_items(create_update_routes, 1));
    pieces.push(file_routes_by_full_path);
    pieces.push(file_routes_by_path_interface);
    pieces.push(join_items(route_tree_config, 1));
    pieces.push(route_tree);
    for line in &config.route_tree_file_footer {
        pieces.push(extra_lines(line, config)?);
    }
    let items = join_items(pieces.into_iter().filter(|p| is_nonempty(p)).collect(), 2);

    Ok(if config.enable_route_tree_formatting {
        crate::format::render(&items, config)
    } else {
        crate::emit::render_raw(&items)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ROOT: &str = "import { createRootRoute } from '@tanstack/react-router'\n\
                        export const Route = createRootRoute({ component: () => null })\n";

    fn route(path: &str, options: &str) -> String {
        format!(
            "import {{ createFileRoute }} from '@tanstack/react-router'\n\
             export const Route = createFileRoute('{path}')({{ {options} }})\n"
        )
    }

    fn lazy(path: &str) -> String {
        format!(
            "import {{ createLazyFileRoute }} from '@tanstack/react-router'\n\
             export const Route = createLazyFileRoute('{path}')({{ component: () => null }})\n"
        )
    }

    /// An app under a temporary directory: `src/routes/<name>` per file.
    fn app(files: &[(&str, &str)]) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = dir.path().join("src/routes").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let root = dir.path().to_string_lossy().into_owned();
        (dir, root)
    }

    fn run_app(root: &str, inline: Value) -> std::result::Result<Output, Failure> {
        let Value::Object(inline) = inline else {
            unreachable!()
        };
        let config = Config::load(&inline, root).unwrap();
        generate(root, &config)
    }

    /// Babel's `isObjectProperty` is false for a method and an accessor, so
    /// neither names a prop: a route with `server` and a `loader()` method
    /// is server-only (pruned from the client tree), and a `component()`
    /// method makes no route prerenderable.
    #[test]
    fn methods_and_accessors_are_no_create_file_route_props() {
        let (_dir, root) = app(&[
            ("__root.tsx", ROOT),
            ("index.tsx", &route("/", "component: () => null")),
            (
                "api.users.ts",
                &route(
                    "/api/users",
                    "server: { handlers: {} }, loader() { return 1 }",
                ),
            ),
            (
                "secret.tsx",
                &route("/secret", "server: {}, get x() { return 1 }"),
            ),
            ("meth.tsx", &route("/meth", "component() { return null }")),
        ]);
        let out = run_app(&root, json!({})).unwrap();
        for name in ["ApiUsersRoute", "SecretRoute", "MethRoute"] {
            assert!(out.route_tree.contains(name), "{name} is in the tree");
        }
        let client = out.client_tree().unwrap();
        assert!(client.contains("MethRoute"));
        assert!(
            !client.contains("ApiUsersRoute"),
            "server-only: pruned\n{client}"
        );
        assert!(
            !client.contains("SecretRoute"),
            "server-only: pruned\n{client}"
        );
        let manifest = out.manifest();
        let prerenderable: Vec<&str> = manifest["prerenderable"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            prerenderable,
            ["/"],
            "a component() method is no component prop"
        );
    }

    /// Node's `readdir` lists a directory sorted by bytes and every later
    /// sort keeps that order among ties: the piece that anchors a route
    /// without a route file is the first by name, and a conflict lists its
    /// files in that order.
    #[test]
    fn directory_entries_are_taken_in_byte_order() {
        let mut files: Vec<(String, String)> = vec![
            ("__root.tsx".into(), ROOT.into()),
            ("index.tsx".into(), route("/", "")),
        ];
        let names = [
            "alpha", "beta", "delta", "gamma", "mid", "omega", "q1", "q2", "q3", "x1", "x2", "x3",
            "x4", "x5", "x6", "zeta",
        ];
        for name in names {
            let piece =
                |export: &str| format!("export const {export}\n{}", route(&format!("/{name}"), ""));
            files.push((
                format!("{name}.component.tsx"),
                piece("component = () => null"),
            ));
            files.push((format!("{name}.lazy.tsx"), lazy(&format!("/{name}"))));
            files.push((format!("{name}.loader.tsx"), piece("loader = () => 1")));
        }
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let (_dir, root) = app(&refs);
        let out = run_app(&root, json!({})).unwrap();
        for name in names {
            let upper = format!("{}{}", name[..1].to_uppercase(), &name[1..]);
            assert!(
                out.route_tree.contains(&format!(
                    "const {upper}ComponentRouteImport = createFileRoute('/{name}')()"
                )),
                "{name}'s anchor is its .component piece\n{}",
                out.route_tree
            );
        }

        let (_dir, root) = app(&[
            ("__root.tsx", ROOT),
            ("index.tsx", &route("/", "")),
            ("c.tsx", &route("/c", "")),
            ("c.jsx", &route("/c", "")),
            ("a.tsx", &route("/a", "")),
            ("a.jsx", &route("/a", "")),
            ("b.jsx", &route("/b", "")),
            ("b.tsx", &route("/b", "")),
        ]);
        let failure = run_app(&root, json!({})).unwrap_err();
        let Error::Route(msg) = &failure.error else {
            panic!("{failure}");
        };
        let routes_dir = format!("{root}/src/routes");
        let expected = format!(
            "Conflicting configuration paths were found for the following routes: \
             \"/a\", \"/a\", \"/b\", \"/b\", \"/c\", \"/c\".\n\
             Please ensure each Route has a unique full path.\n\
             Conflicting files: \n {routes_dir}/a.jsx\n {routes_dir}/a.tsx\n\
             \x20{routes_dir}/b.jsx\n {routes_dir}/b.tsx\n {routes_dir}/c.jsx\n {routes_dir}/c.tsx\n"
        );
        assert_eq!(msg, &expected);
    }

    /// A symlink is no directory to Node's `readdir`, so a symlinked
    /// directory is not crawled; a symlinked route file is read like any.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_is_not_entered() {
        let (dir, root) = app(&[
            ("__root.tsx", ROOT),
            ("index.tsx", &route("/", "")),
            (
                "../../elsewhere/nested/deep.tsx",
                &route("/linked/deep", ""),
            ),
            ("../../elsewhere/about.tsx", &route("/about", "")),
        ]);
        let routes = dir.path().join("src/routes");
        std::os::unix::fs::symlink(dir.path().join("elsewhere/nested"), routes.join("linked"))
            .unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("elsewhere/about.tsx"),
            routes.join("about.tsx"),
        )
        .unwrap();
        let out = run_app(&root, json!({})).unwrap();
        assert!(!out.route_tree.contains("LinkedDeep"), "{}", out.route_tree);
        assert!(out.route_tree.contains("'/about'"), "{}", out.route_tree);
    }

    /// The package writes each route file as it is processed and fails the
    /// tree afterwards: a run that fails still hands back the files it
    /// brought in line, so a conflict leaves no id stale.
    #[test]
    fn a_failed_run_hands_back_the_route_files_it_rewrote() {
        let (_dir, root) = app(&[
            ("__root.tsx", ROOT),
            ("index.tsx", &route("/", "")),
            ("about.tsx", &route("/old", "")),
            ("foo.tsx", &route("/foo", "")),
            ("foo.jsx", &route("/foo", "")),
        ]);
        let failure = run_app(&root, json!({})).unwrap_err();
        assert!(
            matches!(&failure.error, Error::Route(m) if m.starts_with("Conflicting")),
            "{failure}"
        );
        let [(path, text)] = failure.route_files.as_slice() else {
            panic!("{:?}", failure.route_files);
        };
        assert!(path.ends_with("/about.tsx"));
        assert!(text.contains("createFileRoute('/about')"));
    }

    /// A route file that exports no Route is left out with the package's
    /// warning: the file, the rename under the ignore prefix, the pattern
    /// option, and the config's values of both.
    #[test]
    fn a_file_exporting_no_route_is_warned_about_as_the_package_warns() {
        let (_dir, root) = app(&[
            ("__root.tsx", ROOT),
            ("index.tsx", &route("/", "")),
            ("util.ts", "export const helper = 1\n"),
        ]);
        let output = run_app(&root, json!({})).unwrap();
        let util = format!("{root}/src/routes/util.ts");
        assert_eq!(output.skipped_no_route, vec![util.clone()]);
        assert_eq!(
            output.warnings,
            vec![format!(
                "Warning: Route file \"{util}\" does not export a Route. This file will not be \
                 included in the route tree.\n\nIf this file is not intended to be a route, you \
                 can exclude it using one of these options:\n  1. Rename the file to \
                 \"{root}/src/routes/-util.ts\" (prefix with \"-\")\n  2. Use \
                 'routeFileIgnorePattern' in your config to match this file\n\nCurrent \
                 configuration:\n  routeFileIgnorePrefix: \"-\"\n  routeFileIgnorePattern: \
                 undefined"
            )]
        );
        let output = run_app(
            &root,
            json!({ "routeFileIgnorePrefix": "~", "routeFileIgnorePattern": "\\.test\\." }),
        )
        .unwrap();
        let [warning] = output.warnings.as_slice() else {
            panic!("{:?}", output.warnings);
        };
        assert!(
            warning.contains(&format!(
                "Rename the file to \"{root}/src/routes/~util.ts\" (prefix with \"~\")"
            )) && warning.ends_with(
                "routeFileIgnorePrefix: \"~\"\n  routeFileIgnorePattern: \"\\.test\\.\""
            ),
            "{warning}"
        );
    }

    /// The package logs a warning as it finds it, so a bad param name is
    /// reported even when another file fails the run: a failure carries
    /// the warnings logged by then.
    #[test]
    fn a_failed_run_keeps_the_warnings_it_logged() {
        let (_dir, root) = app(&[
            ("__root.tsx", ROOT),
            ("index.tsx", &route("/", "")),
            ("items.$item-id.tsx", &route("/items/$item-id", "")),
            (
                "broken.tsx",
                "export const Route = createFileRoute('/broken')({\n",
            ),
        ]);
        let failure = run_app(&root, json!({})).unwrap_err();
        assert!(
            matches!(&failure.error, Error::Route(m) if m.starts_with("Error transforming")),
            "{failure}"
        );
        assert_eq!(
            failure.warnings,
            vec![
                "WARNING: Invalid param name \"item-id\" in route \"/items/$item-id\" (file: \
                 items.$item-id.tsx). Param names must be valid JavaScript identifiers (match \
                 /[a-zA-Z_$][a-zA-Z0-9_$]*/)."
            ]
        );
    }

    const START_FOOTER: &str = "import type { getRouter } from './router'\n\
                                import type { createStart } from '@tanstack/react-start'\n\
                                declare module '@tanstack/react-start' {\n\
                                \x20 interface Register {\n\
                                \x20   ssr: true\n\
                                \x20   router: Awaited<ReturnType<typeof getRouter>>\n\
                                \x20 }\n}";

    /// The package formats the whole file, footer included: Start's footer
    /// comes out in the config's quote and semicolon style.
    #[test]
    fn the_start_footer_is_formatted_in_the_configs_style() {
        let (_dir, root) = app(&[("__root.tsx", ROOT), ("index.tsx", &route("/", ""))]);
        let out = run_app(
            &root,
            json!({
                "quoteStyle": "double",
                "semicolons": true,
                "routeTreeFileFooter": [START_FOOTER]
            }),
        )
        .unwrap();
        assert!(
            out.route_tree.ends_with(
                "  ._addFileTypes<FileRouteTypes>();\n\n\
                 import type { getRouter } from \"./router\";\n\
                 import type { createStart } from \"@tanstack/react-start\";\n\
                 declare module \"@tanstack/react-start\" {\n\
                 \x20 interface Register {\n\
                 \x20   ssr: true;\n\
                 \x20   router: Awaited<ReturnType<typeof getRouter>>;\n\
                 \x20 }\n}\n"
            ),
            "{}",
            out.route_tree
        );
        let out = run_app(&root, json!({ "routeTreeFileFooter": [START_FOOTER] })).unwrap();
        assert!(
            out.route_tree.ends_with(&format!("\n\n{START_FOOTER}\n")),
            "{}",
            out.route_tree
        );
        // A footer the printer has no form for is declined in every style:
        // Prettier would restyle these under the default one too.
        for footer in [
            "export const x = 1",
            "import x from \"./x\";",
            "declare global { interface Window { __x: number } }",
            "'use client'",
        ] {
            let failure = run_app(&root, json!({ "routeTreeFileFooter": [footer] })).unwrap_err();
            assert!(
                matches!(failure.error, Error::Unsupported(_)),
                "{footer}: {failure}"
            );
        }
        let failure = run_app(
            &root,
            json!({ "semicolons": true, "routeTreeFileFooter": ["export const x = 1"] }),
        )
        .unwrap_err();
        assert!(matches!(failure.error, Error::Unsupported(_)), "{failure}");
        // Unformatted, every entry goes in as it is.
        let out = run_app(
            &root,
            json!({ "semicolons": true, "enableRouteTreeFormatting": false, "routeTreeFileFooter": ["export const x = 1"] }),
        )
        .unwrap();
        assert!(out.route_tree.ends_with("\n\nexport const x = 1"));
    }

    /// `routeFileIgnorePattern` is a JS pattern without `u`: `\d` and `\w`
    /// are ASCII, so `page\d` keeps `page١.tsx` and `x\w\.` keeps `xé.tsx`.
    #[test]
    fn the_ignore_pattern_has_ascii_classes() {
        let (_dir, root) = app(&[
            ("__root.tsx", ROOT),
            ("index.tsx", &route("/", "")),
            ("page1.tsx", &route("/page1", "")),
            ("page\u{661}.tsx", &route("/page\u{661}", "")),
            ("xa.tsx", &route("/xa", "")),
            ("x\u{e9}.tsx", &route("/x\u{e9}", "")),
        ]);
        let out = run_app(
            &root,
            json!({ "routeFileIgnorePattern": "page\\d|x\\w\\." }),
        )
        .unwrap();
        assert!(!out.route_tree.contains("'/page1'"));
        assert!(
            out.route_tree.contains("'/page\u{661}'"),
            "{}",
            out.route_tree
        );
        assert!(!out.route_tree.contains("'/xa'"));
        assert!(out.route_tree.contains("'/x\u{e9}'"), "{}", out.route_tree);
    }

    /// A routes directory that is not there fails with Node's message.
    #[test]
    fn a_missing_routes_directory_is_reported_as_node_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        let failure = run_app(&root, json!({})).unwrap_err();
        assert_eq!(
            failure.error.to_string(),
            format!("ENOENT: no such file or directory, scandir '{root}/src/routes'")
        );
    }

    /// `routeFileIgnorePattern: ""` is no pattern (the package tests the
    /// option for truthiness), not one matching every file.
    #[test]
    fn an_empty_ignore_pattern_ignores_nothing() {
        let (_dir, root) = app(&[
            ("__root.tsx", ROOT),
            ("index.tsx", &route("/", "")),
            ("about.tsx", &route("/about", "")),
        ]);
        for inline in [
            json!({ "routeFileIgnorePattern": "" }),
            json!({ "routeFileIgnorePattern": "", "routeFilePrefix": "" }),
        ] {
            let out = run_app(&root, inline).unwrap();
            assert!(out.route_tree.contains("'/about'"), "{}", out.route_tree);
            assert!(out.route_tree.contains("IndexRoute"));
        }
    }

    /// Node's `isFile()` is false for a symlink, so a symlinked
    /// `__virtual.ts` is no virtual config: the directory's route files are
    /// crawled as usual. The same file in place is one, and takes over.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_virtual_config_is_no_virtual_config() {
        let (dir, root) = app(&[
            ("__root.tsx", ROOT),
            ("index.tsx", &route("/", "")),
            ("sub/a.tsx", &route("/sub/a", "")),
        ]);
        let outside = dir.path().join("virtual.ts");
        std::fs::write(&outside, "export default []\n").unwrap();
        let link = dir.path().join("src/routes/sub/__virtual.ts");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let out = run_app(&root, json!({})).unwrap();
        assert!(out.route_tree.contains("'/sub/a'"), "{}", out.route_tree);
        std::fs::remove_file(&link).unwrap();
        std::fs::copy(&outside, &link).unwrap();
        let out = run_app(&root, json!({})).unwrap();
        assert!(!out.route_tree.contains("SubARoute"), "{}", out.route_tree);
    }

    /// Prettier prints a comment entry at the margin with no blank line
    /// before or after it and one at most inside; an empty entry prints
    /// nothing, formatted or not (the assembly's `.filter(Boolean)`), where
    /// a lone newline stays when nothing formats it.
    #[test]
    fn comment_entries_lose_stray_blank_lines_and_empty_entries_vanish() {
        let (_dir, root) = app(&[("__root.tsx", ROOT), ("index.tsx", &route("/", ""))]);
        for (footer, tail) in [
            ("// app\n", ";\n\n// app\n"),
            ("\n// app", ";\n\n// app\n"),
            ("// a\n\n\n// b", ";\n\n// a\n\n// b\n"),
            ("// a   \n   // b\t", ";\n\n// a\n// b\n"),
            ("", "<FileRouteTypes>();\n"),
            ("\n", "<FileRouteTypes>();\n"),
        ] {
            let out = run_app(
                &root,
                json!({ "quoteStyle": "double", "semicolons": true, "routeTreeFileFooter": [footer] }),
            )
            .unwrap();
            assert!(
                out.route_tree.ends_with(tail),
                "footer {footer:?}:\n{}",
                out.route_tree
            );
        }
        let out = run_app(&root, json!({ "routeTreeFileHeader": ["\n\n// a\n\n"] })).unwrap();
        assert!(
            out.route_tree.starts_with("// a\n\n// This file was"),
            "{}",
            out.route_tree
        );
        let out = run_app(
            &root,
            json!({ "enableRouteTreeFormatting": false, "routeTreeFileHeader": [""], "routeTreeFileFooter": ["", "\n"] }),
        )
        .unwrap();
        assert!(out.route_tree.starts_with("// This file was"));
        assert!(
            out.route_tree.ends_with("<FileRouteTypes>()\n\n\n"),
            "{}",
            out.route_tree
        );
    }

    /// A route file oxc parses as TypeScript but not as TSX (a generic
    /// arrow `<T>(x: T) => x`, which Babel's retry accepts) is handed to
    /// the package, not failed.
    #[test]
    fn a_generic_arrow_under_the_tsx_grammar_goes_to_the_package() {
        let (_dir, root) = app(&[
            ("__root.tsx", ROOT),
            ("index.tsx", &route("/", "")),
            (
                "thing.tsx",
                "import { createFileRoute } from '@tanstack/react-router'\nconst id = <T>(x: T) => x\nexport const Route = createFileRoute('/thing')({})\n",
            ),
        ]);
        let failure = run_app(&root, json!({})).unwrap_err();
        assert!(matches!(failure.error, Error::Unsupported(_)), "{failure}");
        assert!(failure.to_string().contains("thing.tsx"), "{failure}");
    }
}
