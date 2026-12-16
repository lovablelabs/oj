// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! TanStack Router's route code splitter, as its Vite plugins run it in a
//! dev server (`tanstack-router:code-splitter:compile-reference-file`,
//! `compile-virtual-file`, `compile-shared-file`, @tanstack/router-plugin
//! 1.168): a route module's `component` (and the other options of its
//! groupings) leaves the module for a split module the route imports lazily,
//! `route.tsx?tsr-split=component`, so a page loads a route's component only
//! when it renders it. What the split and the kept options both use goes to
//! a third module, `route.tsx?tsr-shared=1`, so it initializes once.
//!
//! The three compiles edit the module's text in place (every edit keeps its
//! lines, as the compiler's other passes do, so a line map is the source
//! map) and end with the dead-code pass the plugin runs, with the
//! identifiers referenced before the edits as its candidates
//! ([`crate::dce`]). The reference compile of the client adds the plugin's
//! React Fast Refresh pieces: a stable split component across hot updates,
//! the ignored `Route` export, a refresh anchor and the route's own
//! `import.meta.hot.accept` that patches the live route.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrayAssignmentTarget, AssignmentExpression, AssignmentTarget,
    AssignmentTargetMaybeDefault, AssignmentTargetProperty, BindingPattern, BindingProperty, Class,
    Declaration, ExportDefaultDeclarationKind, Expression, Function, IdentifierReference,
    ImportDeclaration, ImportDeclarationSpecifier, ModuleExportName, ObjectAssignmentTarget,
    ObjectExpression, ObjectProperty, ObjectPropertyKind, Program, PropertyKey, PropertyKind,
    Statement, VariableDeclaration, VariableDeclarator,
};
use oxc_ast::AstKind;
use oxc_ast_visit::{walk, Visit};
use oxc_parser::{ParseOptions, Parser};
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};

use crate::dce::{EditMap, Replaced};

/// The query of a split module: `?tsr-split=<ident>`.
pub const SPLIT_QUERY: &str = "tsr-split";
/// The query of the shared module: `?tsr-shared=1`.
pub const SHARED_QUERY: &str = "tsr-shared";
/// The router package of the React framework (`getFrameworkOptions`).
pub const PACKAGE: &str = "@tanstack/react-router";

/// The route options the splitter can move out (`splitRouteIdentNodes`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum SplitNode {
    Loader,
    Component,
    PendingComponent,
    ErrorComponent,
    NotFoundComponent,
}

impl SplitNode {
    pub const ALL: [SplitNode; 5] = [
        SplitNode::Loader,
        SplitNode::Component,
        SplitNode::PendingComponent,
        SplitNode::ErrorComponent,
        SplitNode::NotFoundComponent,
    ];

    /// The route option's key.
    pub fn key(self) -> &'static str {
        match self {
            SplitNode::Loader => "loader",
            SplitNode::Component => "component",
            SplitNode::PendingComponent => "pendingComponent",
            SplitNode::ErrorComponent => "errorComponent",
            SplitNode::NotFoundComponent => "notFoundComponent",
        }
    }

    pub fn parse(key: &str) -> Option<Self> {
        SplitNode::ALL.into_iter().find(|n| n.key() == key)
    }

    /// `SPLIT_NODES_CONFIG.localImporterIdent`.
    fn importer(self) -> &'static str {
        match self {
            SplitNode::Loader => "$$splitLoaderImporter",
            SplitNode::Component => "$$splitComponentImporter",
            SplitNode::PendingComponent => "$$splitPendingComponentImporter",
            SplitNode::ErrorComponent => "$$splitErrorComponentImporter",
            SplitNode::NotFoundComponent => "$$splitNotFoundComponentImporter",
        }
    }

    /// `SPLIT_NODES_CONFIG.localExporterIdent`.
    fn local(self) -> &'static str {
        match self {
            SplitNode::Loader => "SplitLoader",
            SplitNode::Component => "SplitComponent",
            SplitNode::PendingComponent => "SplitPendingComponent",
            SplitNode::ErrorComponent => "SplitErrorComponent",
            SplitNode::NotFoundComponent => "SplitNotFoundComponent",
        }
    }

    /// The `lazyRouteComponent` strategy (the loader's is `lazyFn`).
    fn is_component(self) -> bool {
        !matches!(self, SplitNode::Loader)
    }
}

/// Which options split together, each group one split module.
pub type Groupings = Vec<Vec<SplitNode>>;

/// `defaultCodeSplitGroupings`: the component, the error component and the
/// not-found component each on their own; the loader and the pending
/// component stay.
pub fn default_groupings() -> Groupings {
    vec![
        vec![SplitNode::Component],
        vec![SplitNode::ErrorComponent],
        vec![SplitNode::NotFoundComponent],
    ]
}

/// A group's name in the split module's query (router-utils'
/// `createIdentifier`: sorted, joined with `---`; the keys hold no character
/// it escapes).
pub fn split_ident(group: &[SplitNode]) -> String {
    let mut keys: Vec<&str> = group.iter().map(|n| n.key()).collect();
    keys.sort_unstable();
    keys.join("---")
}

/// The group a split module's query names (`decodeIdentifier`, then the
/// plugin's filter to the known options, each once).
pub fn decode_split_ident(ident: &str) -> Vec<SplitNode> {
    let mut out = Vec::new();
    for part in ident.split("---") {
        if let Some(node) = SplitNode::parse(part) {
            if !out.contains(&node) {
                out.push(node);
            }
        }
    }
    out
}

/// The `tsr-split` value of a module id's query, when it has one.
pub fn split_query_of(id: &str) -> Option<&str> {
    let query = id.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        pair.strip_prefix(SPLIT_QUERY)
            .and_then(|v| v.strip_prefix('='))
    })
}

/// Whether a module id is the shared module (`?tsr-shared=1`).
pub fn is_shared_id(id: &str) -> bool {
    id.split_once('?').is_some_and(|(_, query)| {
        query
            .split('&')
            .any(|pair| pair == SHARED_QUERY || pair.starts_with("tsr-shared="))
    })
}

/// The split module's id for `file` (no query) and a group.
pub fn split_id(file: &str, group: &[SplitNode]) -> String {
    format!("{file}?{SPLIT_QUERY}={}", split_ident(group))
}

/// The shared module's id for `file` (no query).
pub fn shared_id(file: &str) -> String {
    format!("{file}?{SHARED_QUERY}=1")
}

/// The groupings a route names in its own options
/// (`detectCodeSplitGroupingsFromRoute`: a `codeSplitGroupings` key of a
/// `createFileRoute` or `createRoute` options object, an array of arrays of
/// string literals), checked as the plugin's schema does. Ok(None) when the
/// route names none, or the module does not parse.
pub fn groupings_of(code: &str, path: &str) -> Result<Option<Groupings>, String> {
    if !code.contains("codeSplitGroupings") {
        return Ok(None);
    }
    let allocator = Allocator::default();
    let Some(program) = parse(&allocator, code, path) else {
        return Ok(None);
    };
    groupings_in(&Parsed::new(code, path, &program))
}

/// [`groupings_of`] over a parsed module.
fn groupings_in(parsed: &Parsed<'_>) -> Result<Option<Groupings>, String> {
    if !parsed.code.contains("codeSplitGroupings") {
        return Ok(None);
    }
    let bindings = Bindings::of(parsed.program);
    let mut found: Option<&Expression> = None;
    for route in parsed.route_calls(&["createRoute", "createFileRoute"]) {
        let Some(options) = bindings.resolve_object(route.arg) else {
            continue;
        };
        for prop in object_properties(options) {
            if prop_key(prop) == Some("codeSplitGroupings") {
                found = Some(&prop.value);
            }
        }
    }
    let Some(value) = found else {
        return Ok(None);
    };
    let Expression::ArrayExpression(groups) = value else {
        return Err("You must provide an array of arrays for the codeSplitGroupings.".into());
    };
    let mut keys = Vec::new();
    for group in &groups.elements {
        let Some(Expression::ArrayExpression(items)) = group.as_expression() else {
            return Err("You must provide arrays with codeSplitGroupings options.".into());
        };
        let mut names = Vec::new();
        for item in &items.elements {
            let Some(Expression::StringLiteral(lit)) = item.as_expression() else {
                return Err("You must provide a string literal for the codeSplitGroupings".into());
            };
            names.push(crate::lit_str(lit.value));
        }
        keys.push(names);
    }
    groupings_from_keys(&keys).map(Some)
}

/// Groupings named by their keys (a route's `codeSplitGroupings`, the
/// config's `codeSplittingOptions.defaultBehavior`), checked as the
/// plugin's schema does: each key a split node, none in two groups.
pub fn groupings_from_keys<S: AsRef<str>>(groups: &[Vec<S>]) -> Result<Groupings, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for group in groups {
        let mut nodes = Vec::new();
        for key in group {
            let key = key.as_ref();
            let Some(node) = SplitNode::parse(key) else {
                return Err(format!(
                    "The groupings for the route are invalid: \"{key}\" is not one of {}",
                    SplitNode::ALL
                        .iter()
                        .map(|n| n.key())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            };
            if !seen.insert(node) {
                return Err(format!(
                    "The groupings for the route are invalid: \"{key}\" appears more than once"
                ));
            }
            nodes.push(node);
        }
        out.push(nodes);
    }
    Ok(out)
}

/// What the client's reference compile adds for React Fast Refresh.
#[derive(Clone, Copy, Debug)]
pub struct Hmr<'o> {
    /// The module's id, under which the route's `Route` export is ignored
    /// by refresh (`opts.id`).
    pub module_id: &'o str,
    /// The route's id in the router (`hmrRouteId`, the generator's), or
    /// None for `Route.id` at run time. `/__root` reads as `__root__`.
    pub route_id: Option<&'o str>,
}

/// The reference compile's options.
#[derive(Clone, Copy, Debug)]
pub struct Reference<'o> {
    pub groupings: &'o [Vec<SplitNode>],
    /// Route options deleted outright (the client's `ssr`, `server`,
    /// `headers`).
    pub delete: &'o [&'o str],
    /// The client's refresh pieces; None for the server (and a build).
    pub hmr: Option<Hmr<'o>>,
    /// The module's shared bindings ([`compute_shared_bindings`]), moved to
    /// the shared module.
    pub shared: &'o [String],
    /// A production build: the warning about exported components that
    /// cannot split is not written into the code.
    pub production: bool,
}

/// The environment a module compiles for: Start runs one splitter per
/// environment, the client's deleting the server-only route options and
/// adding the refresh pieces in dev, the server's splitting alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Client,
    Server,
}

/// A module to split, as the plugins' filters see it.
#[derive(Clone, Copy, Debug)]
pub struct Module<'o> {
    pub side: Side,
    /// A dev server (`command === "serve"`): refresh pieces on the client,
    /// the exported-component warning written into the code.
    pub dev: bool,
    /// Whether the generator lists the file as a route (`routesByFile`):
    /// only such a file takes the reference compile.
    pub is_route: bool,
    /// The configured groupings (`codeSplittingOptions.defaultBehavior`),
    /// behind the route's own `codeSplitGroupings`; None for the default.
    pub groupings: Option<&'o Groupings>,
}

/// The three plugins' transforms over one module, by its id: the split
/// module of a `?tsr-split=` id, the shared module of a `?tsr-shared=1` id,
/// the reference compile of a route file, nothing for any other module. The
/// shared bindings the split and shared modules import and export are
/// computed from the route's code, as the reference compile of the same
/// code computed them. An error for invalid groupings in the route, as the
/// plugin throws.
pub fn split_module(code: &str, id: &str, module: Module<'_>) -> Result<Option<String>, String> {
    enum Kind {
        Split(Vec<SplitNode>),
        Shared,
        Route,
    }
    let path = id.split('?').next().unwrap_or(id);
    let names_factory = crate::route_options::names_a_route_factory(code);
    let kind = if let Some(value) = split_query_of(id) {
        Kind::Split(decode_split_ident(value))
    } else if is_shared_id(id) {
        Kind::Shared
    } else if module.is_route && names_factory {
        Kind::Route
    } else {
        return Ok(None);
    };
    // One parse for the three compiles, their shared bindings and the
    // route's groupings and id.
    let allocator = Allocator::default();
    let Some(program) = parse(&allocator, code, path) else {
        return Ok(None);
    };
    let parsed = Parsed::new(code, path, &program);
    let groupings: Cow<'_, [Vec<SplitNode>]> = match groupings_in(&parsed)? {
        Some(own) => Cow::Owned(own),
        None => match module.groupings {
            Some(configured) => Cow::Borrowed(configured.as_slice()),
            None => Cow::Owned(default_groupings()),
        },
    };
    let shared = if names_factory {
        shared_bindings(&parsed, &groupings)
    } else {
        Vec::new()
    };
    match kind {
        Kind::Split(targets) => {
            let rename = module.side == Side::Client && module.dev;
            Ok(virtual_module(&parsed, &targets, &shared, rename))
        }
        Kind::Shared => {
            if shared.is_empty() {
                return Ok(None);
            }
            Ok(shared_module(&parsed, &shared))
        }
        Kind::Route => {
            let route_id = route_id_in(&parsed);
            let hmr = (module.side == Side::Client && module.dev).then_some(Hmr {
                module_id: path,
                route_id: route_id.as_deref(),
            });
            let delete: &[&str] = match module.side {
                Side::Client => crate::route_options::CLIENT_DELETED_ROUTE_OPTIONS,
                Side::Server => &[],
            };
            reference_module(
                &parsed,
                Reference {
                    groupings: &groupings,
                    delete,
                    hmr,
                    shared: &shared,
                    production: !module.dev,
                },
            )
        }
    }
}

/// The route's id as the generator knows it (`hmrRouteId`): the literal
/// the generator writes into `createFileRoute('/about')`, `__root__` for a
/// root route, read off the module's first route factory call (a comment
/// or string naming another route ahead of it is no call). None when the
/// file names neither, or does not parse.
pub fn route_id_of(code: &str, path: &str) -> Option<String> {
    if !crate::route_options::names_a_route_factory(code) {
        return None;
    }
    let allocator = Allocator::default();
    let program = parse(&allocator, code, path)?;
    route_id_in(&Parsed::new(code, path, &program))
}

/// [`route_id_of`] over a parsed module.
fn route_id_in(parsed: &Parsed<'_>) -> Option<String> {
    let route = parsed.route_calls(REFERENCE_FACTORIES).next()?;
    match route.name {
        "createFileRoute" => route.id.map(str::to_string),
        _ => Some("__root__".to_string()),
    }
}

/// `computeSharedBindings`: the module-level bindings (not imports, never
/// `Route`) that two or more of the route's option groups use, a kept
/// option counting as a group of its own, transitively through what they
/// reference, a destructuring declarator as one unit, and none that depends
/// on `Route`. In the plugin's order (a JS Set's), which its imports keep.
pub fn compute_shared_bindings(
    code: &str,
    path: &str,
    groupings: &[Vec<SplitNode>],
) -> Vec<String> {
    if !crate::route_options::names_a_route_factory(code) {
        return Vec::new();
    }
    let allocator = Allocator::default();
    let Some(program) = parse(&allocator, code, path) else {
        return Vec::new();
    };
    shared_bindings(&Parsed::new(code, path, &program), groupings)
}

/// [`compute_shared_bindings`] over a parsed module.
fn shared_bindings(parsed: &Parsed<'_>, groupings: &[Vec<SplitNode>]) -> Vec<String> {
    let bindings = Bindings::of(parsed.program);
    let mut local: Vec<&str> = bindings.declared_names();
    local.retain(|n| *n != "Route");
    if local.is_empty() {
        return Vec::new();
    }
    let local_set: HashSet<&str> = local.iter().copied().collect();
    // The first `createFileRoute` call, the one the reference and the split
    // compiles take (a file with two splits the first; the plugin splits both
    // and exports the last one's values under the first's names).
    let Some(options) = parsed
        .route_calls(&["createFileRoute"])
        .filter_map(|r| bindings.resolve_object(r.arg))
        .next()
    else {
        return Vec::new();
    };
    // An option's group: -1 for one kept in the route module, so what it
    // shares with a split one is shared. A value oj keeps where the plugin
    // throws ([`is_unsplittable_value`]) is kept.
    let group_of = |prop: &ObjectProperty<'_>, key: &str| -> i32 {
        if is_unsplittable_value(&prop.value, &bindings) {
            return -1;
        }
        SplitNode::parse(key)
            .and_then(|n| groupings.iter().position(|g| g.contains(&n)))
            .map_or(-1, |i| i as i32)
    };
    // The fast path: fewer than two groups among the options, nothing shared.
    let mut present = HashSet::new();
    let mut has_kept = false;
    for prop in object_properties(options) {
        let Some(key) = prop_key(prop) else { continue };
        if key == "codeSplitGroupings" || is_undefined(&prop.value) {
            continue;
        }
        match group_of(prop, key) {
            -1 => has_kept = true,
            g => {
                present.insert(g);
            }
        }
    }
    if !has_kept && present.len() < 2 {
        return Vec::new();
    }
    let refs = References::of(parsed);
    let mut with_route = local_set.clone();
    with_route.insert("Route");
    let full_graph = bindings.dependency_graph(&refs, &with_route);
    // The graph over the local names alone: the same edges, less `Route`
    // and the ones to it.
    let graph: HashMap<&str, Vec<&str>> = full_graph
        .iter()
        .filter(|(name, _)| **name != "Route")
        .map(|(name, deps)| {
            let deps = deps.iter().copied().filter(|d| *d != "Route").collect();
            (*name, deps)
        })
        .collect();

    // name -> the groups that reach it, in first-seen order.
    let mut by_group: Vec<(&str, Vec<i32>)> = Vec::new();
    for prop in object_properties(options) {
        let Some(key) = prop_key(prop) else { continue };
        if key == "codeSplitGroupings" {
            continue;
        }
        let group = group_of(prop, key);
        let mut all: Vec<&str> = refs.module_refs_in(prop.value.span(), &local_set);
        expand_transitively(&mut all, &graph);
        for name in all {
            match by_group.iter_mut().find(|(n, _)| *n == name) {
                Some((_, groups)) => {
                    if !groups.contains(&group) {
                        groups.push(group);
                    }
                }
                None => by_group.push((name, vec![group])),
            }
        }
    }
    let mut shared: Vec<&str> = by_group
        .iter()
        .filter(|(_, groups)| groups.len() >= 2)
        .map(|(n, _)| *n)
        .collect();
    // A destructuring declarator initializes once: names of one used by
    // different groups make it shared whole.
    let destructured = bindings.destructured_declarators();
    for names in &destructured {
        let mut groups: Vec<i32> = Vec::new();
        for name in names {
            if let Some((_, g)) = by_group.iter().find(|(n, _)| n == name) {
                for g in g {
                    if !groups.contains(g) {
                        groups.push(*g);
                    }
                }
            }
        }
        if groups.len() >= 2 {
            for name in names {
                if !shared.contains(name) {
                    shared.push(name);
                }
            }
        }
    }
    if shared.is_empty() {
        return Vec::new();
    }
    for names in &destructured {
        if names.iter().any(|n| shared.contains(n)) {
            for name in names {
                if !shared.contains(name) {
                    shared.push(name);
                }
            }
        }
    }
    // What depends on `Route` stays with it.
    let dependent = depending_on(&full_graph, "Route");
    shared.retain(|n| !dependent.contains(n));
    shared.into_iter().map(str::to_string).collect()
}

/// `compileCodeSplitReferenceRoute`: the route module with its split options
/// replaced by lazy imports of the split modules, their bindings gone, the
/// shared bindings imported from the shared module, and (`hmr`) the client's
/// refresh pieces. None when nothing changed, or the module does not parse.
pub fn compile_reference(
    code: &str,
    path: &str,
    opts: Reference<'_>,
) -> Result<Option<String>, String> {
    if !crate::route_options::names_a_route_factory(code) {
        return Ok(None);
    }
    let allocator = Allocator::default();
    let Some(program) = parse(&allocator, code, path) else {
        return Ok(None);
    };
    reference_module(&Parsed::new(code, path, &program), opts)
}

/// [`compile_reference`] over a parsed module.
fn reference_module(parsed: &Parsed<'_>, opts: Reference<'_>) -> Result<Option<String>, String> {
    let (code, path, program) = (parsed.code, parsed.path, parsed.program);
    let bindings = Bindings::of(program);
    let names = Names::of(program);
    let file = path.split('?').next().unwrap_or(path);
    let Some(route) = parsed.route_calls(REFERENCE_FACTORIES).next() else {
        return Ok(None);
    };
    let Some(options) = bindings.resolve_object(route.arg) else {
        return Ok(None);
    };
    let mut edits = Edits::default();
    let mut head = Head::default();
    let mut before: Vec<String> = Vec::new();
    let mut tail: Vec<String> = Vec::new();
    let mut modified = false;
    let mut removed_stmts: HashSet<usize> = HashSet::new();
    let mut introduced: HashSet<String> = HashSet::new();
    let bound =
        |name: &str, introduced: &HashSet<String>| bindings.has(name) || introduced.contains(name);

    // deleteNodes.
    let deleted: HashSet<&str> = opts.delete.iter().copied().collect();
    for (start, end) in crate::route_options::deleted_property_spans(options, code, opts.delete) {
        edits.blank(start, end);
        modified = true;
    }

    let splittable = route.name == "createFileRoute";
    let group_of = |key: &str| -> Option<&[SplitNode]> {
        let node = SplitNode::parse(key)?;
        opts.groupings
            .iter()
            .find(|g| g.contains(&node))
            .map(Vec::as_slice)
    };
    // Whether a property splits in this compile (its value leaves): the
    // refresh plugin's hoisting leaves such a property alone in the end
    // (hoisted, then removed with the hoist when the loop reaches it).
    let splits = |prop: &ObjectProperty<'_>| -> bool {
        let Some(key) = prop_key(prop) else {
            return false;
        };
        splittable
            && !deleted.contains(key)
            && group_of(key).is_some()
            && !is_fallback_value(&prop.value)
            && !is_unsplittable_value(&prop.value, &bindings)
            && !matches!(&prop.value, Expression::Identifier(id) if bindings.has_export(id.name.as_str()))
    };

    let mut hmr_added = false;
    let mut unique = names.unique();
    // The local names the refresh plugin renamed: `scope.rename` moves the
    // binding, so the shared removal after it no longer finds them.
    let renamed: std::cell::RefCell<Vec<String>> = Default::default();
    let add_route_hmr = |edits: &mut Edits,
                         before: &mut Vec<String>,
                         tail: &mut Vec<String>,
                         modified: &mut bool,
                         hmr_added: &mut bool,
                         unique: &mut Unique<'_, '_>| {
        let Some(hmr) = opts.hmr else { return };
        if *hmr_added {
            return;
        }
        *hmr_added = true;
        *modified = true;
        // react-refresh-ignored-route-exports: the module's `Route` export
        // is no component, and an anchor keeps the module a refresh boundary.
        // The block's `hot` is the module's next free name: the plugin
        // declares `const hot` at the top level and fails the compile
        // (`Duplicate declaration "hot"`) on a route that names `hot`
        // itself; oj keeps the route's and declares another.
        let anchor = unique.take("TSRFastRefreshAnchor");
        let hot = unique.take("hot");
        tail.push(ignored_exports_block(hmr.module_id, &anchor, &hot));
        // react-refresh-route-components: an inline component of a kept
        // option is hoisted under a stable name, a lowercase local one
        // renamed, so refresh sees components.
        // The renames first, every hoist after them: a hoisted function's
        // text is rendered with the renames inside it (`pendingComponent:
        // pending, shellComponent: () => pending()` hoists a call of
        // TSRPendingComponent), as Babel's `scope.rename` had changed the
        // tree the hoist copies.
        let stable_props = || {
            object_properties(options).filter(|prop| {
                prop_key(prop).is_some_and(|key| {
                    STABLE_ROUTE_OPTION_KEYS.contains(&key)
                        && !deleted.contains(key)
                        && !splits(prop)
                })
            })
        };
        let stable_name = |prop: &ObjectProperty<'_>| {
            let key = prop_key(prop).unwrap_or_default();
            format!("TSR{}{}", key[..1].to_uppercase(), &key[1..])
        };
        for prop in stable_props() {
            let Expression::Identifier(id) = &prop.value else {
                continue;
            };
            let name = id.name.as_str();
            if name.starts_with(|c: char| c.is_ascii_uppercase()) {
                continue;
            }
            if !bindings.is_local_declaration(name) {
                continue;
            }
            let to = unique.take(&stable_name(prop));
            rename(parsed, name, &to, edits);
            renamed.borrow_mut().push(name.to_string());
            *modified = true;
        }
        for prop in stable_props() {
            if !matches!(
                &prop.value,
                Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
            ) {
                continue;
            }
            let to = unique.take(&stable_name(prop));
            before.push(format!(
                "const {to} = {};",
                edits.rendered(code, prop.value.span())
            ));
            edits.replace_value(code, prop, &to);
            *modified = true;
        }
        let route_id = match hmr.route_id {
            Some("/__root") => Some("__root__"),
            other => other,
        };
        tail.push(route_hmr_block(route_id));
    };

    if !splittable {
        add_route_hmr(
            &mut edits,
            &mut before,
            &mut tail,
            &mut modified,
            &mut hmr_added,
            &mut unique,
        );
        return Ok(finish_reference(
            parsed,
            route.stmt,
            edits,
            head,
            before,
            tail,
            removed_stmts,
            modified,
        ));
    }

    let mut removable_import_paths: Vec<&str> = Vec::new();
    let mut known_exported: Vec<&str> = Vec::new();
    for prop in object_properties(options) {
        let Some(key) = prop_key(prop) else { continue };
        if deleted.contains(key) {
            continue;
        }
        let Some(group) = group_of(key) else { continue };
        let node = SplitNode::parse(key).expect("a grouped key is a split node");
        if is_fallback_value(&prop.value) || is_unsplittable_value(&prop.value, &bindings) {
            continue;
        }
        let url = split_id(file, group);
        if let Expression::Identifier(id) = &prop.value {
            let name = id.name.as_str();
            if let Some(Binding::Import { decl, .. }) = bindings.get(name) {
                let source = crate::lit_str(decl.source.value);
                if !removable_import_paths.contains(&source) {
                    removable_import_paths.push(source);
                }
            }
            if bindings.has_export(name) {
                if !known_exported.contains(&name) {
                    known_exported.push(name);
                }
                continue;
            }
            bindings.remove_binding(name, code, program, &mut edits, &mut removed_stmts);
        }
        modified = true;
        let lazy = if node.is_component() {
            "lazyRouteComponent"
        } else {
            "lazyFn"
        };
        if !bound(lazy, &introduced) {
            head.unshift(format!("import {{ {lazy} }} from '{PACKAGE}';"));
            introduced.insert(lazy.to_string());
        }
        if !bound(node.importer(), &introduced) {
            head.unshift(format!(
                "const {} = () => import('{url}');",
                node.importer()
            ));
            introduced.insert(node.importer().to_string());
        }
        let call = format!("{lazy}({}, '{key}')", node.importer());
        let value = if node.is_component() && opts.hmr.is_some() {
            // react-stable-hmr-split-route-components: the lazy component
            // survives a hot update of the route module in its hot data.
            let stable = unique.take(&format!("TSRSplit{}{}", key[..1].to_uppercase(), &key[1..]));
            let data_key = format!("tsr-split-component:{key}");
            before.push(format!(
                "const {stable} = (() => {{ const hot = import.meta.hot; const hotData = hot ? (hot.data ??= {{}}) : undefined; return hotData?.['{data_key}'] ?? {call} }})(); if (import.meta.hot) {{ ((import.meta.hot).data ??= {{}})['{data_key}'] = {stable} }}"
            ));
            stable
        } else {
            call
        };
        edits.replace_value(code, prop, &value);
        if node.is_component() {
            add_route_hmr(
                &mut edits,
                &mut before,
                &mut tail,
                &mut modified,
                &mut hmr_added,
                &mut unique,
            );
        }
    }
    add_route_hmr(
        &mut edits,
        &mut before,
        &mut tail,
        &mut modified,
        &mut hmr_added,
        &mut unique,
    );

    // A bare import of a split component's module is no longer needed.
    if !removable_import_paths.is_empty() {
        modified = true;
        for (i, stmt) in program.body.iter().enumerate() {
            if let Statement::ImportDeclaration(import) = stmt {
                let bare = import.specifiers.as_ref().is_none_or(|s| s.is_empty());
                if bare && removable_import_paths.contains(&crate::lit_str(import.source.value)) {
                    removed_stmts.insert(i);
                }
            }
        }
    }

    if !opts.shared.is_empty() {
        let renamed = renamed.borrow();
        let shared: HashSet<&str> = opts
            .shared
            .iter()
            .map(String::as_str)
            .filter(|n| !renamed.iter().any(|r| r == n))
            .collect();
        // A declarator kept for a renamed name (`const { pending:
        // TSRPendingComponent, other } = x`) still declares what the shared
        // import brings in: Babel's scope throws registering the import.
        if let Some(name) = bindings.declared_beside_renamed(&shared) {
            return Err(format!("Duplicate declaration \"{name}\""));
        }
        let exported = bindings.exported_among(&shared);
        bindings.remove_shared_declarations(&shared, code, program, &mut edits, &mut removed_stmts);
        let url = shared_id(file);
        head.unshift(format!(
            "import {{ {} }} from '{url}';",
            opts.shared.join(", ")
        ));
        if !exported.is_empty() {
            tail.push(format!(
                "export {{ {} }} from '{url}';",
                exported.join(", ")
            ));
        }
    }

    if !known_exported.is_empty() && !opts.production {
        let message = not_exportable_message(file, &known_exported);
        head.unshift(format!("console.warn({});", crate::json_string(&message)));
    }

    Ok(finish_reference(
        parsed,
        route.stmt,
        edits,
        head,
        before,
        tail,
        removed_stmts,
        modified,
    ))
}

/// The reference compile's edits applied, with the pieces around them:
/// the head after the directives, `before` ahead of the route statement
/// (`insertionPath.insertBefore`, on its line), the tail at the end, then
/// the dead-code pass.
#[allow(clippy::too_many_arguments)]
fn finish_reference(
    parsed: &Parsed<'_>,
    route_stmt: usize,
    mut edits: Edits,
    head: Head,
    before: Vec<String>,
    tail: Vec<String>,
    removed_stmts: HashSet<usize>,
    modified: bool,
) -> Option<String> {
    if !modified {
        return None;
    }
    let (code, program) = (parsed.code, parsed.program);
    edits.remove_statements(code, program, &removed_stmts);
    if !head.parts.is_empty() {
        edits.insert(head_at(code, program), head.parts.concat(), 0);
    }
    if !before.is_empty() {
        let at = program.body[route_stmt].span().start as usize;
        edits.insert(Insert { at, prefix: "" }, before.concat(), 1);
    }
    if !tail.is_empty() {
        edits.append(code, tail.join("\n"));
    }
    let (out, map) = edits.apply(code);
    Some(parsed.drop_dead_bindings(out, &map))
}

/// `compileCodeSplitVirtualRoute`: the split module for `targets`, cut from
/// the route module: the targets' values exported under the router's names,
/// the route's exports imported back from it, the shared bindings imported
/// from the shared module, everything else dead. `rename_components`
/// (client dev) renames a lowercase function component so refresh sees a
/// component. None when the module does not parse.
pub fn compile_virtual(
    code: &str,
    path: &str,
    targets: &[SplitNode],
    shared: &[String],
    rename_components: bool,
) -> Option<String> {
    let allocator = Allocator::default();
    let program = parse(&allocator, code, path)?;
    let parsed = Parsed::new(code, path, &program);
    virtual_module(&parsed, targets, shared, rename_components)
}

/// [`compile_virtual`] over a parsed module.
fn virtual_module(
    parsed: &Parsed<'_>,
    targets: &[SplitNode],
    shared: &[String],
    rename_components: bool,
) -> Option<String> {
    let (code, path, program) = (parsed.code, parsed.path, parsed.program);
    let bindings = Bindings::of(program);
    let names = Names::of(program);
    let mut unique = names.unique();
    let file = path.split('?').next().unwrap_or(path);

    let mut edits = Edits::default();
    let mut removed_stmts: HashSet<usize> = HashSet::new();
    let mut tail: Option<MovedText> = None;
    let mut head = Head::default();

    let shared_set: HashSet<&str> = shared.iter().map(String::as_str).collect();
    if !shared_set.is_empty() {
        bindings.remove_shared_declarations(
            &shared_set,
            code,
            program,
            &mut edits,
            &mut removed_stmts,
        );
    }

    let route = parsed.route_calls(&["createFileRoute"]).next();
    let options = route.as_ref().and_then(|r| bindings.resolve_object(r.arg));

    // A declarator the shared removal took out whole.
    let shared_gone = |d: &VariableDeclarator<'_>| {
        let names = pattern_names(&d.id);
        !shared_set.is_empty() && !names.is_empty() && names.iter().all(|n| shared_set.contains(n))
    };

    // The exports left become imports from the route module.
    let mut route_stmt_import: Option<String> = None;
    for (i, stmt) in program.body.iter().enumerate() {
        if removed_stmts.contains(&i) {
            continue;
        }
        let Statement::ExportDeclaration(export) = stmt else {
            continue;
        };
        let Declaration::VariableDeclaration(var) = &export.declaration else {
            continue;
        };
        let mut names: Vec<&str> = Vec::new();
        for d in var.declarations.iter().filter(|d| !shared_gone(d)) {
            names.extend(pattern_names(&d.id));
        }
        let import = (!names.is_empty())
            .then(|| format!("import {{ {} }} from '{file}';", names.join(", ")));
        if route.as_ref().is_some_and(|r| r.stmt == i) {
            route_stmt_import = import;
        } else {
            match import {
                Some(text) => edits.replace(stmt.span(), text),
                None => {
                    removed_stmts.insert(i);
                }
            }
        }
    }

    if let (Some(route), Some(options)) = (&route, options) {
        // Which targets' values the split module exports.
        let mut tracked: Vec<(SplitNode, &ObjectProperty)> = Vec::new();
        for prop in object_properties(options) {
            let Some(key) = prop_key(prop) else { continue };
            let Some(node) = SplitNode::parse(key) else {
                continue;
            };
            if is_undefined(&prop.value) || is_unsplittable_value(&prop.value, &bindings) {
                continue;
            }
            if let Expression::Identifier(id) = &prop.value {
                let name = id.name.as_str();
                // Exported, unless the shared removal already took the
                // declaration: kept in the route module, so its export goes
                // from this one.
                let still_exported = bindings.has_export(name)
                    && !matches!(bindings.get(name), Some(Binding::Var { declarator, .. }) if shared_gone(declarator))
                    && !matches!(bindings.get(name), Some(Binding::Function { stmt, .. } | Binding::Class { stmt, .. }) if removed_stmts.contains(stmt));
                if still_exported {
                    for i in bindings.export_statements_of(program, name) {
                        removed_stmts.insert(i);
                    }
                    continue;
                }
            }
            tracked.retain(|(n, _)| *n != node);
            tracked.push((node, prop));
        }
        // Each target: a local name (a declaration kept, or a `const` of the
        // value after the module's last statement, as the plugin pushes it
        // onto the program) exported as the router's, in the targets' order.
        let mut tail_text = String::new();
        let mut tail_moved: Vec<(usize, usize, usize)> = Vec::new();
        for &target in targets {
            let Some((_, prop)) = tracked.iter().find(|(n, _)| *n == target) else {
                continue;
            };
            let value: &Expression = &prop.value;
            let mut local: Option<String> = None;
            let mut keep_in_place = true;
            // Through the bindings: `component: Comp`.
            if let Expression::Identifier(id) = value {
                let name = id.name.as_str();
                match bindings.get(name) {
                    Some(Binding::Function { .. }) => {
                        let mut fn_name = name.to_string();
                        if rename_components
                            && target.is_component()
                            && !name.starts_with(|c: char| c.is_ascii_uppercase())
                        {
                            fn_name = unique.take(target.local());
                            rename(parsed, name, &fn_name, &mut edits);
                        }
                        local = Some(fn_name);
                        keep_in_place = false;
                    }
                    // A declaration kept in the module (a destructured one
                    // under the name as written).
                    Some(Binding::Class { .. } | Binding::Var { .. }) => {
                        local = Some(name.to_string());
                        keep_in_place = false;
                    }
                    // An import's local, or a name from the shared module:
                    // `const SplitX = Comp`.
                    Some(Binding::Import { .. }) | None => {}
                }
            }
            if keep_in_place {
                match value {
                    Expression::BooleanLiteral(_) | Expression::NullLiteral(_) => continue,
                    _ => {}
                }
                // `component: Foo as any`: the plugin takes what is under
                // the assertion, one level of it (`Foo as any as FC` keeps
                // `Foo as any`; `null as any` is no fallback, `null` moves).
                let span = match value {
                    Expression::TSAsExpression(assertion) => assertion.expression.span(),
                    _ => value_span(code, prop),
                };
                let (s, e) = (span.start as usize, span.end as usize);
                tail_text.push_str("const ");
                tail_text.push_str(target.local());
                tail_text.push_str(" = ");
                tail_moved.push((s, e, tail_text.len()));
                tail_text.push_str(&code[s..e]);
                tail_text.push_str(";\n");
                local = Some(target.local().to_string());
            }
            let local = local.expect("a local name");
            if local == target.key() {
                tail_text.push_str(&format!("export {{ {local} }};\n"));
            } else {
                tail_text.push_str(&format!("export {{ {local} as {} }};\n", target.key()));
            }
        }
        let stmt = &program.body[route.stmt];
        edits.rewrite_route_statement(
            code,
            stmt.span(),
            options.span,
            route_stmt_import.as_deref(),
        );
        if !tail_text.is_empty() {
            tail_text.pop();
            tail = Some((tail_text, tail_moved));
        }
    } else if let Some(text) = route_stmt_import {
        let stmt = &program.body[route.as_ref().unwrap().stmt];
        edits.replace(stmt.span(), text);
    }

    if !shared.is_empty() {
        head.unshift(format!(
            "import {{ {} }} from '{}';",
            shared.join(", "),
            shared_id(file)
        ));
    }

    edits.remove_statements(code, program, &removed_stmts);
    if !head.parts.is_empty() {
        edits.insert(head_at(code, program), head.parts.concat(), 0);
    }
    if let Some((text, moved)) = tail {
        edits.append_moved(code, text, moved);
    }
    let (out, map) = edits.apply(code);
    let out = parsed.drop_dead_bindings(out, &map);
    Some(strip_unreferenced_expression_statements(out, path))
}

/// `compileCodeSplitSharedRoute`: the shared module, holding the shared
/// bindings and what they depend on, exported under their names. None when
/// the module does not parse.
pub fn compile_shared(code: &str, path: &str, shared: &[String]) -> Option<String> {
    let allocator = Allocator::default();
    let program = parse(&allocator, code, path)?;
    shared_module(&Parsed::new(code, path, &program), shared)
}

/// [`compile_shared`] over a parsed module.
fn shared_module(parsed: &Parsed<'_>, shared: &[String]) -> Option<String> {
    let (code, path, program) = (parsed.code, parsed.path, parsed.program);
    let bindings = Bindings::of(program);
    let refs = References::of(parsed);
    let mut local: HashSet<&str> = bindings.declared_names().into_iter().collect();
    local.remove("Route");
    let graph = bindings.dependency_graph(&refs, &local);
    let mut keep: Vec<&str> = shared
        .iter()
        .map(String::as_str)
        .filter(|n| *n != "Route")
        .collect();
    expand_transitively(&mut keep, &graph);
    let keep: HashSet<&str> = keep.into_iter().collect();

    let mut edits = Edits::default();
    let mut removed_stmts: HashSet<usize> = HashSet::new();
    for (i, stmt) in program.body.iter().enumerate() {
        let (decl, export_prefix): (Option<&Declaration>, Option<Span>) = match stmt {
            Statement::ImportDeclaration(_) => continue,
            Statement::ExportDeclaration(e) => (
                Some(&e.declaration),
                Some(Span::new(e.span.start, e.declaration.span().start)),
            ),
            Statement::ExportDefaultDeclaration(e) => match &e.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(f) if f.id.is_some() => {
                    let name = f.id.as_ref().unwrap().name.as_str();
                    if keep.contains(name) {
                        edits.blank(e.span.start as usize, f.span.start as usize);
                    } else {
                        removed_stmts.insert(i);
                    }
                    continue;
                }
                ExportDefaultDeclarationKind::ClassDeclaration(c) if c.id.is_some() => {
                    let name = c.id.as_ref().unwrap().name.as_str();
                    if keep.contains(name) {
                        edits.blank(e.span.start as usize, c.span.start as usize);
                    } else {
                        removed_stmts.insert(i);
                    }
                    continue;
                }
                _ => (None, None),
            },
            Statement::VariableDeclaration(_)
            | Statement::FunctionDeclaration(_)
            | Statement::ClassDeclaration(_) => (stmt.as_declaration(), None),
            _ => (None, None),
        };
        let Some(decl) = decl else {
            removed_stmts.insert(i);
            continue;
        };
        let kept = match decl {
            Declaration::VariableDeclaration(var) => {
                let kept: Vec<bool> = var
                    .declarations
                    .iter()
                    .map(|d| pattern_names(&d.id).iter().any(|n| keep.contains(n)))
                    .collect();
                if kept.iter().any(|k| *k) {
                    for (j, k) in kept.iter().enumerate() {
                        if !k {
                            edits.remove_declarator(code, var, j);
                        }
                    }
                    true
                } else {
                    false
                }
            }
            Declaration::FunctionDeclaration(f) => {
                f.body.is_some()
                    && f.id
                        .as_ref()
                        .is_some_and(|id| keep.contains(id.name.as_str()))
            }
            Declaration::ClassDeclaration(c) => {
                c.id.as_ref()
                    .is_some_and(|id| keep.contains(id.name.as_str()))
            }
            _ => false,
        };
        if !kept {
            removed_stmts.insert(i);
        } else if let Some(prefix) = export_prefix {
            edits.blank(prefix.start as usize, prefix.end as usize);
        }
    }
    edits.remove_statements(code, program, &removed_stmts);
    let mut names: Vec<&str> = shared.iter().map(String::as_str).collect();
    names.sort_by(|a, b| locale_order(a, b));
    if !names.is_empty() {
        edits.append(code, format!("export {{ {} }};", names.join(", ")));
    }
    let (out, map) = edits.apply(code);
    let out = parsed.drop_dead_bindings(out, &map);
    Some(strip_directives_of_empty(out, path))
}

/// The keys of the options refresh keeps stable across a route update
/// (`REACT_REFRESH_ROUTE_COMPONENT_IDENTS`).
const STABLE_ROUTE_OPTION_KEYS: [&str; 5] = [
    "component",
    "shellComponent",
    "pendingComponent",
    "errorComponent",
    "notFoundComponent",
];

fn ignored_exports_block(module_id: &str, anchor: &str, hot: &str) -> String {
    let id = crate::json_string(module_id);
    format!(
        "const {hot} = import.meta.hot\nif ({hot} && typeof window !== 'undefined') {{\n  {hot}.data ??= {{}}\n  const tsrReactRefresh = window.__TSR_REACT_REFRESH__ ??= (() => {{\n    const ignoredExportsById = new Map()\n    const previousGetIgnoredExports = window.__getReactRefreshIgnoredExports\n    window.__getReactRefreshIgnoredExports = (ctx) => {{\n      const ignoredExports = previousGetIgnoredExports?.(ctx) ?? []\n      const moduleIgnored = ignoredExportsById.get(ctx.id) ?? []\n      return [...ignoredExports, ...moduleIgnored]\n    }}\n    return {{\n      ignoredExportsById,\n    }}\n  }})()\n  tsrReactRefresh.ignoredExportsById.set({id}, ['Route'])\n}}\nexport function {anchor}() {{ return null }}"
    )
}

/// `handleRouteUpdate` as the plugin's build stringifies it, with the stable
/// keys in place of `__TSR_COMPONENT_TYPES__`.
const HANDLE_ROUTE_UPDATE: &str = r#"function handleRouteUpdate(routeId, newRoute) {
    const router = window.__TSR_ROUTER__;
    const oldRoute = router.routesById[routeId];
    if (!oldRoute) return;
    const generatedRouteOptionKeys = new Set(["id", "path", "getParentRoute"]);
    const generatedRouteOptions = {};
    generatedRouteOptionKeys.forEach((key) => {
      if (key in oldRoute.options) generatedRouteOptions[key] = oldRoute.options[key];
    });
    const preserveComponentIdentity = "shellComponent" in oldRoute.options === "shellComponent" in newRoute.options;
    const componentKeys = ["component", "shellComponent", "pendingComponent", "errorComponent", "notFoundComponent"];
    if (preserveComponentIdentity) componentKeys.forEach((key) => {
      if (key in oldRoute.options && key in newRoute.options) newRoute.options[key] = oldRoute.options[key];
    });
    const nextOptions = { ...newRoute.options, ...generatedRouteOptions };
    oldRoute.options = nextOptions;
    oldRoute.update(nextOptions);
    router._replaceRouteChunk(oldRoute, newRoute.lazyFn);
    router.setRoutes(router.buildRouteTree());
    syncHotRouteExport(oldRoute);
    router.resolvePathCache.clear();
    router._refreshRoute?.();
    function syncHotRouteExport(liveRoute) {
      newRoute.options = liveRoute.options;
      newRoute.parentRoute = liveRoute.parentRoute;
      newRoute._path = liveRoute._path;
      newRoute._id = liveRoute._id;
      newRoute._fullPath = liveRoute._fullPath;
      newRoute._to = liveRoute._to;
    }
  }"#;

/// The route's hot accept (`createViteHmrStatement`).
fn route_hmr_block(route_id: Option<&str>) -> String {
    let fallback = match route_id {
        Some(id) => crate::json_string(id),
        None => "Route.id".to_string(),
    };
    format!(
        "if (import.meta.hot) {{\n  const hot = import.meta.hot\n  const hotData = hot.data ??= {{}}\n  const handleRouteUpdate = {HANDLE_ROUTE_UPDATE}\n  const initialRouteId = {fallback} ?? hotData['tsr-route-id']\n  if (initialRouteId) {{\n    hotData['tsr-route-id'] = initialRouteId\n  }}\n  const existingRoute =\n    typeof window !== 'undefined' && initialRouteId\n      ? window.__TSR_ROUTER__?.routesById?.[initialRouteId]\n      : undefined\n  if (initialRouteId && existingRoute && existingRoute !== Route) {{\n    handleRouteUpdate(initialRouteId, Route)\n    hotData['tsr-route-update-handled'] = Route\n  }}\n  hot.accept((newModule) => {{\n    if (Route && newModule && newModule.Route) {{\n      const routeId = hotData['tsr-route-id'] ?? {fallback}\n      if (routeId) {{\n        hotData['tsr-route-id'] = routeId\n      }}\n      if (hotData['tsr-route-update-handled'] === newModule.Route) {{\n        delete hotData['tsr-route-update-handled']\n        return\n      }}\n      handleRouteUpdate(routeId, newModule.Route)\n    }}\n  }})\n}}"
    )
}

fn not_exportable_message(file: &str, idents: &[&str]) -> String {
    let mut lines = vec![format!(
        "[tanstack-router] These exports from \"{file}\" will not be code-split and will increase your bundle size:"
    )];
    lines.extend(idents.iter().map(|d| format!("- {d}")));
    lines.push("For the best optimization, these items should either have their export statements removed, or be imported from another location that is not a route file.".to_string());
    lines.join("\n")
}

// ---- The module's shape ----------------------------------------------------

/// The route factories the reference compile edits (`allCreateRouteFns`).
const REFERENCE_FACTORIES: &[&str] = &[
    "createFileRoute",
    "createRootRoute",
    "createRootRouteWithContext",
];

/// Every factory a compile looks for, the groupings' `createRoute` included.
const ALL_FACTORIES: &[&str] = &[
    "createRoute",
    "createFileRoute",
    "createRootRoute",
    "createRootRouteWithContext",
];

/// One parse of a module, shared by the compiles over it: the program; its
/// scoping and node table, built the first time one of them resolves a
/// name; its route factory calls, found once. A compile that only edits
/// text never builds the semantic.
struct Parsed<'a> {
    code: &'a str,
    path: &'a str,
    program: &'a Program<'a>,
    semantic: OnceCell<Semantic<'a>>,
    route_calls: OnceCell<Vec<RouteCall<'a>>>,
}

impl<'a> Parsed<'a> {
    fn new(code: &'a str, path: &'a str, program: &'a Program<'a>) -> Self {
        Parsed {
            code,
            path,
            program,
            semantic: OnceCell::new(),
            route_calls: OnceCell::new(),
        }
    }

    fn semantic(&self) -> &Semantic<'a> {
        self.semantic.get_or_init(|| {
            SemanticBuilder::new()
                .with_build_nodes(true)
                .build(self.program)
                .semantic
        })
    }

    /// The route factory calls among `factories`, in source order.
    fn route_calls(
        &self,
        factories: &'static [&'static str],
    ) -> impl DoubleEndedIterator<Item = &RouteCall<'a>> {
        self.route_calls
            .get_or_init(|| RouteCalls::find(self))
            .iter()
            .filter(move |r| factories.contains(&r.name))
    }

    /// The dead-code pass over an edit of the module ([`crate::dce`]), the
    /// candidates read off this parse.
    fn drop_dead_bindings(&self, after: String, map: &EditMap) -> String {
        crate::dce::drop_dead_bindings_in(
            self.code,
            self.program,
            self.semantic(),
            after,
            self.path,
            map,
        )
    }
}

fn parse<'a>(allocator: &'a Allocator, code: &'a str, path: &str) -> Option<Program<'a>> {
    let source_type = SourceType::from_path(path.split('?').next().unwrap_or(path))
        .unwrap_or_else(|_| SourceType::tsx());
    // Babel, which the plugin parses with, has no node for a parenthesis:
    // `component: (Comp)` is the identifier to every check here, `(null)`
    // the fallback value, `(() => ...)` the function the client hoists.
    let parsed = Parser::new(allocator, code, source_type)
        .with_options(ParseOptions {
            preserve_parens: false,
            ..ParseOptions::default()
        })
        .parse();
    (!parsed.fatal_error).then_some(parsed.program)
}

fn code_of(code: &str, span: Span) -> &str {
    &code[span.start as usize..span.end as usize]
}

/// The options object's value properties: what Babel parses as an
/// ObjectProperty, which every site of the plugin checks for. A method
/// (`component() {}`, `async loader() {}`) and an accessor (`get
/// errorComponent() {}`) are ObjectMethods to it, left alone.
fn object_properties<'p, 'a>(
    options: &'p ObjectExpression<'a>,
) -> impl Iterator<Item = &'p ObjectProperty<'a>> {
    options.properties.iter().filter_map(|p| match p {
        ObjectPropertyKind::ObjectProperty(p) if is_value_property(p) => Some(&**p),
        _ => None,
    })
}

/// Whether oxc's property is Babel's ObjectProperty (not an ObjectMethod).
pub(crate) fn is_value_property(prop: &ObjectProperty<'_>) -> bool {
    !prop.method && prop.kind == PropertyKind::Init
}

/// `getObjectPropertyKeyName`.
fn prop_key<'p>(prop: &'p ObjectProperty<'_>) -> Option<&'p str> {
    if prop.computed || !is_value_property(prop) {
        return None;
    }
    match &prop.key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str()),
        PropertyKey::StringLiteral(lit) => Some(crate::lit_str(lit.value)),
        _ => None,
    }
}

fn is_undefined(value: &Expression<'_>) -> bool {
    matches!(value, Expression::Identifier(id) if id.name == "undefined")
}

/// A value meaning "none, fall back to the parent's": not split.
fn is_fallback_value(value: &Expression<'_>) -> bool {
    matches!(
        value,
        Expression::BooleanLiteral(_) | Expression::NullLiteral(_)
    ) || is_undefined(value)
}

/// A value the plugin's split compile throws on (`Unexpected splitNode
/// type`): a class, declared or inline, a `satisfies` or `!` assertion, a
/// `<T>` one (an `as` it sees through, see [`virtual_module`]). oj keeps
/// such an option in place, as it keeps a fallback value, so the route
/// file's own exports survive.
fn is_unsplittable_value(value: &Expression<'_>, bindings: &Bindings<'_>) -> bool {
    match value {
        Expression::ClassExpression(_)
        | Expression::TSSatisfiesExpression(_)
        | Expression::TSNonNullExpression(_)
        | Expression::TSTypeAssertion(_) => true,
        Expression::Identifier(id) => {
            matches!(bindings.get(id.name.as_str()), Some(Binding::Class { .. }))
        }
        _ => false,
    }
}

/// The span a property's value occupies in the text: a shorthand
/// property's is its whole span (key and value are one identifier).
fn value_span(_code: &str, prop: &ObjectProperty<'_>) -> Span {
    if prop.shorthand {
        prop.span
    } else {
        prop.value.span()
    }
}

/// The names a binding pattern declares.
fn pattern_names<'p>(pattern: &'p BindingPattern<'_>) -> Vec<&'p str> {
    fn walk_p<'p>(p: &'p BindingPattern<'_>, out: &mut Vec<&'p str>) {
        match p {
            BindingPattern::BindingIdentifier(id) => out.push(id.name.as_str()),
            BindingPattern::ObjectPattern(o) => {
                for prop in &o.properties {
                    walk_p(&prop.value, out);
                }
                if let Some(rest) = &o.rest {
                    walk_p(&rest.argument, out);
                }
            }
            BindingPattern::ArrayPattern(a) => {
                for el in a.elements.iter().flatten() {
                    walk_p(el, out);
                }
                if let Some(rest) = &a.rest {
                    walk_p(&rest.argument, out);
                }
            }
            BindingPattern::AssignmentPattern(a) => walk_p(&a.left, out),
        }
    }
    let mut out = Vec::new();
    walk_p(pattern, &mut out);
    out
}

/// A module-level binding (Babel's program scope): what `scope.getBinding`
/// finds for a name at the top level.
enum Binding<'a> {
    Var {
        stmt: usize,
        decl: &'a VariableDeclaration<'a>,
        declarator: &'a VariableDeclarator<'a>,
        exported: bool,
    },
    Function {
        stmt: usize,
        func: &'a Function<'a>,
        exported: bool,
    },
    Class {
        stmt: usize,
        #[allow(dead_code)]
        class: &'a Class<'a>,
        exported: bool,
    },
    Import {
        stmt: usize,
        decl: &'a ImportDeclaration<'a>,
        specifier: &'a ImportDeclarationSpecifier<'a>,
    },
}

struct Bindings<'a> {
    by_name: HashMap<&'a str, Binding<'a>>,
    /// Names `export default <name>` exports.
    default_exported: HashSet<&'a str>,
    /// Statement indexes of `export default <name>` / `export default
    /// function name`, by name.
    default_export_stmts: HashMap<&'a str, usize>,
}

impl<'a> Bindings<'a> {
    fn of(program: &'a Program<'a>) -> Self {
        let mut by_name = HashMap::new();
        let mut default_exported = HashSet::new();
        let mut default_export_stmts = HashMap::new();
        fn add_decl<'a>(
            by_name: &mut HashMap<&'a str, Binding<'a>>,
            stmt: usize,
            decl: &'a Declaration<'a>,
            exported: bool,
        ) {
            match decl {
                Declaration::VariableDeclaration(var) => {
                    for declarator in &var.declarations {
                        for name in pattern_names(&declarator.id) {
                            by_name.insert(
                                name,
                                Binding::Var {
                                    stmt,
                                    decl: var,
                                    declarator,
                                    exported,
                                },
                            );
                        }
                    }
                }
                Declaration::FunctionDeclaration(func) => {
                    // A TS overload signature declares nothing.
                    if let (Some(id), true) = (&func.id, func.body.is_some()) {
                        by_name.insert(
                            id.name.as_str(),
                            Binding::Function {
                                stmt,
                                func,
                                exported,
                            },
                        );
                    }
                }
                Declaration::ClassDeclaration(class) => {
                    if let Some(id) = &class.id {
                        by_name.insert(
                            id.name.as_str(),
                            Binding::Class {
                                stmt,
                                class,
                                exported,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
        for (i, stmt) in program.body.iter().enumerate() {
            match stmt {
                Statement::VariableDeclaration(_)
                | Statement::FunctionDeclaration(_)
                | Statement::ClassDeclaration(_) => {
                    if let Some(decl) = stmt.as_declaration() {
                        add_decl(&mut by_name, i, decl, false);
                    }
                }
                Statement::ExportDeclaration(e) => add_decl(&mut by_name, i, &e.declaration, true),
                Statement::ExportDefaultDeclaration(e) => match &e.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(func) => {
                        if let Some(id) = &func.id {
                            by_name.insert(
                                id.name.as_str(),
                                Binding::Function {
                                    stmt: i,
                                    func,
                                    exported: true,
                                },
                            );
                            default_export_stmts.insert(id.name.as_str(), i);
                        }
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                        if let Some(id) = &class.id {
                            by_name.insert(
                                id.name.as_str(),
                                Binding::Class {
                                    stmt: i,
                                    class,
                                    exported: true,
                                },
                            );
                            default_export_stmts.insert(id.name.as_str(), i);
                        }
                    }
                    other => {
                        if let Some(Expression::Identifier(id)) = other.as_expression() {
                            default_exported.insert(id.name.as_str());
                            default_export_stmts.insert(id.name.as_str(), i);
                        }
                    }
                },
                Statement::ImportDeclaration(import) => {
                    for specifier in import.specifiers.iter().flatten() {
                        by_name.insert(
                            specifier.local().name.as_str(),
                            Binding::Import {
                                stmt: i,
                                decl: import,
                                specifier,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
        Bindings {
            by_name,
            default_exported,
            default_export_stmts,
        }
    }

    fn get(&self, name: &str) -> Option<&Binding<'a>> {
        self.by_name.get(name)
    }

    fn has(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// A function, class or variable declared in the module (not imported).
    fn is_local_declaration(&self, name: &str) -> bool {
        matches!(
            self.by_name.get(name),
            Some(Binding::Var { .. } | Binding::Function { .. } | Binding::Class { .. })
        )
    }

    /// `collectLocalBindingsFromStatement` over the body: the declared
    /// names, in order.
    fn declared_names(&self) -> Vec<&'a str> {
        let mut names: Vec<(&usize, &&'a str)> = self
            .by_name
            .iter()
            .filter_map(|(name, b)| match b {
                Binding::Var { stmt, .. }
                | Binding::Function { stmt, .. }
                | Binding::Class { stmt, .. } => Some((stmt, name)),
                Binding::Import { .. } => None,
            })
            .collect();
        names.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(b.1)));
        names.into_iter().map(|(_, n)| *n).collect()
    }

    /// `hasExport`: declared with `export`, or `export default`.
    fn has_export(&self, name: &str) -> bool {
        self.default_exported.contains(name)
            || matches!(
                self.by_name.get(name),
                Some(
                    Binding::Var { exported: true, .. } | Binding::Function { exported: true, .. }
                )
            )
    }

    /// The statements `removeExports(name)` removes.
    fn export_statements_of(&self, _program: &Program<'a>, name: &str) -> Vec<usize> {
        let mut out = Vec::new();
        match self.by_name.get(name) {
            Some(Binding::Var {
                stmt,
                exported: true,
                ..
            })
            | Some(Binding::Function {
                stmt,
                exported: true,
                ..
            }) => out.push(*stmt),
            _ => {}
        }
        if let Some(i) = self.default_export_stmts.get(name) {
            if !out.contains(i) {
                out.push(*i);
            }
        }
        out
    }

    /// The shared names the module exports by declaration
    /// (`findExportedSharedBindings`).
    fn exported_among(&self, shared: &HashSet<&str>) -> Vec<&'a str> {
        let mut out: Vec<(usize, &'a str)> = self
            .by_name
            .iter()
            .filter(|(name, _)| shared.contains(**name))
            .filter_map(|(name, b)| match b {
                Binding::Var {
                    stmt,
                    exported: true,
                    ..
                }
                | Binding::Function {
                    stmt,
                    exported: true,
                    ..
                }
                | Binding::Class {
                    stmt,
                    exported: true,
                    ..
                } => Some((*stmt, *name)),
                _ => None,
            })
            .collect();
        out.sort();
        out.into_iter().map(|(_, n)| n).collect()
    }

    /// The names of each destructuring declarator, in order.
    fn destructured_declarators(&self) -> Vec<Vec<&'a str>> {
        let mut seen: HashSet<u32> = HashSet::new();
        let mut out: Vec<(u32, Vec<&'a str>)> = Vec::new();
        for b in self.by_name.values() {
            if let Binding::Var { declarator, .. } = b {
                if matches!(
                    declarator.id,
                    BindingPattern::ObjectPattern(_) | BindingPattern::ArrayPattern(_)
                ) && seen.insert(declarator.span.start)
                {
                    out.push((declarator.span.start, pattern_names(&declarator.id)));
                }
            }
        }
        out.sort_by_key(|(at, _)| *at);
        out.into_iter().map(|(_, names)| names).collect()
    }

    /// `buildDependencyGraph` over `buildDeclarationMap`: each declared name
    /// in `local` to the other local names its declaration references.
    fn dependency_graph(
        &self,
        refs: &References<'_>,
        local: &HashSet<&str>,
    ) -> HashMap<&'a str, Vec<&'a str>> {
        let mut graph = HashMap::new();
        for (name, b) in &self.by_name {
            if !local.contains(name) {
                continue;
            }
            let span = match b {
                Binding::Var { declarator, .. } => declarator.span,
                Binding::Function { func, .. } => func.span,
                Binding::Class { class, .. } => class.span,
                Binding::Import { .. } => continue,
            };
            let deps: Vec<&'a str> = refs
                .module_refs_in(span, local)
                .into_iter()
                .filter(|d| d != name)
                .filter_map(|d| self.by_name.get_key_value(d).map(|(k, _)| *k))
                .collect();
            graph.insert(*name, deps);
        }
        graph
    }

    /// `removeIdentifierLiteral`: the binding's declaration goes (a
    /// destructured name's property alone, an import's specifier alone).
    fn remove_binding(
        &self,
        name: &str,
        code: &str,
        program: &Program<'a>,
        edits: &mut Edits,
        removed_stmts: &mut HashSet<usize>,
    ) {
        match self.by_name.get(name) {
            Some(Binding::Var {
                stmt,
                decl,
                declarator,
                ..
            }) => match &declarator.id {
                BindingPattern::ObjectPattern(pattern) => {
                    let props: Vec<Span> = pattern.properties.iter().map(|p| p.span).collect();
                    let at = pattern.properties.iter().position(|p| {
                        pattern_names(&p.value).contains(&name)
                            && pattern_names(&p.value).len() == 1
                    });
                    match at {
                        Some(i) if props.len() > 1 || pattern.rest.is_some() => {
                            let end = pattern
                                .rest
                                .as_ref()
                                .map_or(pattern.span.end - 1, |r| r.span.start);
                            edits.remove_list_item(code, &props, i, pattern.span.start + 1, end);
                        }
                        _ => self.remove_declarator(
                            code,
                            program,
                            *stmt,
                            decl,
                            declarator,
                            edits,
                            removed_stmts,
                        ),
                    }
                }
                _ => self.remove_declarator(
                    code,
                    program,
                    *stmt,
                    decl,
                    declarator,
                    edits,
                    removed_stmts,
                ),
            },
            Some(Binding::Function { stmt, .. }) | Some(Binding::Class { stmt, .. }) => {
                removed_stmts.insert(*stmt);
            }
            Some(Binding::Import {
                stmt,
                decl,
                specifier,
            }) => {
                let count = decl.specifiers.as_ref().map_or(0, |s| s.len());
                if count <= 1 {
                    removed_stmts.insert(*stmt);
                } else {
                    edits.remove_import_specifier(code, decl, specifier);
                }
            }
            None => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn remove_declarator(
        &self,
        code: &str,
        _program: &Program<'a>,
        stmt: usize,
        decl: &VariableDeclaration<'a>,
        declarator: &VariableDeclarator<'a>,
        edits: &mut Edits,
        removed_stmts: &mut HashSet<usize>,
    ) {
        if decl.declarations.len() <= 1 {
            removed_stmts.insert(stmt);
        } else if let Some(j) = decl
            .declarations
            .iter()
            .position(|d| d.span.start == declarator.span.start)
        {
            edits.remove_declarator(code, decl, j);
        }
    }

    /// A shared name a declarator keeps because another of its names is
    /// not shared any more (renamed): the shared import would declare it
    /// twice.
    fn declared_beside_renamed(&self, shared: &HashSet<&str>) -> Option<&'a str> {
        self.by_name
            .iter()
            .filter_map(|(name, binding)| {
                let Binding::Var { declarator, .. } = binding else {
                    return None;
                };
                let names = pattern_names(&declarator.id);
                let kept = !names.iter().all(|n| shared.contains(n));
                (shared.contains(name) && kept).then_some((declarator.span.start, *name))
            })
            .min()
            .map(|(_, name)| name)
    }

    /// `removeSharedDeclarations`: a declarator all of whose names are
    /// shared, a shared function or class, goes (with its `export`).
    fn remove_shared_declarations(
        &self,
        shared: &HashSet<&str>,
        code: &str,
        program: &Program<'a>,
        edits: &mut Edits,
        removed_stmts: &mut HashSet<usize>,
    ) {
        for (i, stmt) in program.body.iter().enumerate() {
            let decl = match stmt {
                Statement::ExportDeclaration(e) => Some(&e.declaration),
                _ => stmt.as_declaration(),
            };
            match decl {
                Some(Declaration::VariableDeclaration(var)) => {
                    let gone: Vec<bool> = var
                        .declarations
                        .iter()
                        .map(|d| {
                            let names = pattern_names(&d.id);
                            !names.is_empty() && names.iter().all(|n| shared.contains(n))
                        })
                        .collect();
                    if gone.iter().all(|g| *g) {
                        removed_stmts.insert(i);
                    } else {
                        for (j, g) in gone.iter().enumerate() {
                            if *g {
                                edits.remove_declarator(code, var, j);
                            }
                        }
                    }
                }
                Some(Declaration::FunctionDeclaration(f))
                    if f.body.is_some()
                        && f.id
                            .as_ref()
                            .is_some_and(|id| shared.contains(id.name.as_str())) =>
                {
                    removed_stmts.insert(i);
                }
                Some(Declaration::ClassDeclaration(c))
                    if c.id
                        .as_ref()
                        .is_some_and(|id| shared.contains(id.name.as_str())) =>
                {
                    removed_stmts.insert(i);
                }
                _ => {}
            }
        }
    }

    /// `resolveIdentifier` to an object: the literal itself, or a
    /// module-level declarator's object initializer.
    fn resolve_object(&self, arg: Option<&'a Argument<'a>>) -> Option<&'a ObjectExpression<'a>> {
        match arg {
            Some(Argument::ObjectExpression(o)) => Some(o),
            Some(Argument::Identifier(id)) => match self.by_name.get(id.name.as_str()) {
                Some(Binding::Var { declarator, .. }) => match &declarator.init {
                    Some(Expression::ObjectExpression(o)) => Some(o),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    }
}

/// A route factory call and the statement it sits in.
struct RouteCall<'a> {
    name: &'a str,
    /// The options argument: the outer call's first for
    /// `createFileRoute(id)(options)`, the call's own for
    /// `const Route = createRootRoute(options)`.
    arg: Option<&'a Argument<'a>>,
    /// The id literal of `createFileRoute(id)(options)`.
    id: Option<&'a str>,
    stmt: usize,
}

struct RouteCalls;

impl RouteCalls {
    /// The calls of [`ALL_FACTORIES`], in source order, whose parent is a
    /// call (`createFileRoute(id)(options)`) or a declarator (`const Route =
    /// createRootRoute(options)`).
    fn find<'a>(parsed: &Parsed<'a>) -> Vec<RouteCall<'a>> {
        let program = parsed.program;
        let nodes = parsed.semantic().nodes();
        let mut out = Vec::new();
        for node in nodes.iter() {
            let AstKind::CallExpression(call) = node.kind() else {
                continue;
            };
            let Expression::Identifier(callee) = &call.callee else {
                continue;
            };
            if !ALL_FACTORIES.contains(&callee.name.as_str()) {
                continue;
            }
            let (arg, id) = match nodes.parent_kind(node.id()) {
                AstKind::CallExpression(outer) if outer.callee.span() == call.span => {
                    let id = match call.arguments.first().and_then(|a| a.as_expression()) {
                        Some(Expression::StringLiteral(lit)) => Some(crate::lit_str(lit.value)),
                        Some(Expression::TemplateLiteral(t)) => {
                            t.single_quasi().map(crate::lit_str)
                        }
                        _ => None,
                    };
                    (outer.arguments.first(), id)
                }
                AstKind::VariableDeclarator(d)
                    if d.init.as_ref().is_some_and(|i| i.span() == call.span) =>
                {
                    (call.arguments.first(), None)
                }
                _ => continue,
            };
            let Some(stmt) = program
                .body
                .iter()
                .position(|s| s.span().start <= call.span.start && call.span.end <= s.span().end)
            else {
                continue;
            };
            out.push(RouteCall {
                name: callee.name.as_str(),
                arg,
                id,
                stmt,
            });
        }
        out.sort_by_key(|r| r.stmt);
        out
    }
}

/// Every identifier reference of the module, with the module-level symbol
/// it resolves to. What an assignment writes (`x = 1`, `x += 1`,
/// `[x] = xs`, `({ x } = o)`) is no reference, as Babel's `isReferenced`
/// has it: a name a group only assigns is not that group's, so it is not
/// shared on its account (an update, `x++`, reads it).
struct References<'a> {
    /// (span, the module-level name it reads), in source order.
    refs: Vec<(Span, Option<&'a str>)>,
}

impl<'a> References<'a> {
    fn of(parsed: &Parsed<'a>) -> Self {
        let (program, code) = (parsed.program, parsed.code);
        let scoping = parsed.semantic().scoping();
        let root = scoping.root_scope_id();
        #[derive(Default)]
        struct Spans {
            refs: Vec<(Span, Option<oxc_syntax::reference::ReferenceId>)>,
            /// The starts of the identifiers an assignment writes.
            targets: HashSet<u32>,
        }
        impl<'a> Visit<'a> for Spans {
            fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
                self.refs.push((it.span, it.reference_id.get()));
            }
            fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
                assignment_targets(&it.left, &mut self.targets);
                walk::walk_assignment_expression(self, it);
            }
        }
        let mut spans = Spans::default();
        spans.visit_program(program);
        let targets = spans.targets;
        let mut refs: Vec<(Span, Option<&'a str>)> = spans
            .refs
            .into_iter()
            .map(|(span, rid)| {
                let name = rid
                    .filter(|_| !targets.contains(&span.start))
                    .and_then(|rid| scoping.get_reference(rid).symbol_id())
                    .filter(|&s| scoping.symbol_scope_id(s) == root)
                    .map(|_| code_of(code, span));
                (span, name)
            })
            .collect();
        refs.sort_by_key(|(span, _)| span.start);
        References { refs }
    }

    /// `collectModuleLevelRefsFromNode`: the names in `local` the code in
    /// `span` reads from the module scope, in order, each once.
    fn module_refs_in(&self, span: Span, local: &HashSet<&str>) -> Vec<&'a str> {
        let mut out: Vec<&'a str> = Vec::new();
        let start = self.refs.partition_point(|(s, _)| s.start < span.start);
        for (s, name) in &self.refs[start..] {
            if s.start >= span.end {
                break;
            }
            if let Some(name) = name {
                if local.contains(name) && !out.contains(name) {
                    out.push(name);
                }
            }
        }
        out
    }
}

/// The identifiers `target` assigns to, through array and object patterns
/// and defaults; a member expression's object is read, not assigned.
fn assignment_targets(target: &AssignmentTarget<'_>, out: &mut HashSet<u32>) {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(id) => {
            out.insert(id.span.start);
        }
        AssignmentTarget::ArrayAssignmentTarget(array) => array_assignment_targets(array, out),
        AssignmentTarget::ObjectAssignmentTarget(object) => object_assignment_targets(object, out),
        _ => {}
    }
}

fn array_assignment_targets(array: &ArrayAssignmentTarget<'_>, out: &mut HashSet<u32>) {
    for element in array.elements.iter().flatten() {
        maybe_default_targets(element, out);
    }
    if let Some(rest) = &array.rest {
        assignment_targets(&rest.target, out);
    }
}

fn object_assignment_targets(object: &ObjectAssignmentTarget<'_>, out: &mut HashSet<u32>) {
    for property in &object.properties {
        match property {
            AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) => {
                out.insert(p.binding.span.start);
            }
            AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                maybe_default_targets(&p.binding, out);
            }
        }
    }
    if let Some(rest) = &object.rest {
        assignment_targets(&rest.target, out);
    }
}

fn maybe_default_targets(element: &AssignmentTargetMaybeDefault<'_>, out: &mut HashSet<u32>) {
    match element {
        AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
            assignment_targets(&d.binding, out)
        }
        AssignmentTargetMaybeDefault::AssignmentTargetIdentifier(id) => {
            out.insert(id.span.start);
        }
        AssignmentTargetMaybeDefault::ArrayAssignmentTarget(array) => {
            array_assignment_targets(array, out)
        }
        AssignmentTargetMaybeDefault::ObjectAssignmentTarget(object) => {
            object_assignment_targets(object, out)
        }
        _ => {}
    }
}

/// `String.prototype.localeCompare` on identifiers, as the shared module's
/// export list is ordered: letters case-insensitively, lowercase first on a
/// tie, digits before letters, `$` and `_` before digits.
fn locale_order(a: &str, b: &str) -> std::cmp::Ordering {
    fn class(c: char) -> (u8, char, u8) {
        if c.is_ascii_alphabetic() {
            (2, c.to_ascii_lowercase(), u8::from(c.is_ascii_uppercase()))
        } else if c.is_ascii_digit() {
            (1, c, 0)
        } else {
            (0, c, 0)
        }
    }
    let primary = |s: &str| {
        s.chars()
            .map(|c| (class(c).0, class(c).1))
            .collect::<Vec<_>>()
    };
    primary(a).cmp(&primary(b)).then_with(|| {
        a.chars()
            .map(|c| class(c).2)
            .cmp(b.chars().map(|c| class(c).2))
    })
}

/// `expandTransitively`.
fn expand_transitively<'p>(names: &mut Vec<&'p str>, graph: &HashMap<&'p str, Vec<&'p str>>) {
    let mut queue: Vec<&'p str> = names.clone();
    let mut visited: HashSet<&'p str> = HashSet::new();
    while let Some(name) = queue.pop() {
        if !visited.insert(name) {
            continue;
        }
        if let Some(deps) = graph.get(name) {
            for dep in deps {
                if !names.contains(dep) {
                    names.push(dep);
                    queue.push(dep);
                }
            }
        }
    }
}

/// The names that depend on `root`, transitively
/// (`removeBindingsTransitivelyDependingOn`'s visited set).
fn depending_on<'p>(graph: &HashMap<&'p str, Vec<&'p str>>, root: &str) -> HashSet<&'p str> {
    let mut reverse: HashMap<&'p str, Vec<&'p str>> = HashMap::new();
    for (name, deps) in graph {
        for dep in deps {
            reverse.entry(dep).or_default().push(name);
        }
    }
    let mut visited: HashSet<&'p str> = HashSet::new();
    let mut queue: Vec<&'p str> = graph
        .keys()
        .copied()
        .chain(reverse.keys().copied())
        .filter(|n| *n == root)
        .collect();
    while let Some(current) = queue.pop() {
        if !visited.insert(current) {
            continue;
        }
        if let Some(parents) = reverse.get(current) {
            for p in parents {
                if !visited.contains(p) {
                    queue.push(p);
                }
            }
        }
    }
    visited
}

/// Every identifier name in the module: what `getUniqueProgramIdentifier`
/// avoids (bindings, references, globals).
struct Names<'a>(HashSet<&'a str>);

impl<'a> Names<'a> {
    fn of(program: &Program<'a>) -> Self {
        struct All<'a>(HashSet<&'a str>);
        impl<'a> Visit<'a> for All<'a> {
            fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
                self.0.insert(it.name.as_str());
            }
            fn visit_binding_identifier(&mut self, it: &oxc_ast::ast::BindingIdentifier<'a>) {
                self.0.insert(it.name.as_str());
            }
        }
        let mut all = All(HashSet::new());
        all.visit_program(program);
        Names(all.0)
    }

    fn unique(&self) -> Unique<'_, 'a> {
        Unique {
            names: self,
            taken: Vec::new(),
        }
    }
}

/// The names a compile introduces, beside the module's own.
struct Unique<'n, 'a> {
    names: &'n Names<'a>,
    taken: Vec<String>,
}

impl Unique<'_, '_> {
    /// `getUniqueProgramIdentifier`: `base`, else `base2`, `base3`...
    fn take(&mut self, base: &str) -> String {
        let mut name = base.to_string();
        let mut suffix = 2;
        while self.names.0.contains(name.as_str()) || self.taken.contains(&name) {
            name = format!("{base}{suffix}");
            suffix += 1;
        }
        self.taken.push(name.clone());
        name
    }
}

/// `scope.rename(from, to)` for a module-level binding: its declaration
/// and every reference, a shorthand property or export written out.
fn rename(parsed: &Parsed<'_>, from: &str, to: &str, edits: &mut Edits) {
    let program = parsed.program;
    let scoping = parsed.semantic().scoping();
    let root = scoping.root_scope_id();
    let Some(symbol) = scoping
        .get_bindings(root)
        .iter()
        .find(|(name, _)| name.as_str() == from)
        .map(|(_, s)| *s)
    else {
        return;
    };
    let decl = scoping.symbol_span(symbol);
    let ids: HashSet<_> = scoping
        .get_resolved_reference_ids(symbol)
        .iter()
        .copied()
        .collect();
    struct Sites {
        ids: HashSet<oxc_syntax::reference::ReferenceId>,
        /// The declaration's span: a shorthand pattern property declaring
        /// it is written out as `key: {}` (what Babel's `scope.rename` does
        /// to `const { key } = x`) instead of renamed in place.
        decl: Span,
        /// (span to replace, text template with `{}` for the new name).
        sites: Vec<(Span, &'static str)>,
    }
    impl<'a> Visit<'a> for Sites {
        fn visit_binding_property(&mut self, it: &BindingProperty<'a>) {
            if it.shorthand {
                // `{ key }` or `{ key = fallback }`.
                let id = match &it.value {
                    BindingPattern::BindingIdentifier(id) => Some(id),
                    BindingPattern::AssignmentPattern(a) => match &a.left {
                        BindingPattern::BindingIdentifier(id) => Some(id),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(id) = id {
                    if id.span == self.decl {
                        self.sites.push((id.span, "key: {}"));
                        return;
                    }
                }
            }
            walk::walk_binding_property(self, it);
        }
        fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
            if it.shorthand {
                if let Expression::Identifier(id) = &it.value {
                    if id.reference_id.get().is_some_and(|r| self.ids.contains(&r)) {
                        self.sites.push((it.span, "key: {}"));
                        return;
                    }
                }
            }
            walk::walk_object_property(self, it);
        }
        fn visit_export_specifier(&mut self, it: &oxc_ast::ast::ExportSpecifier<'a>) {
            if let ModuleExportName::IdentifierReference(id) = &it.local {
                if id.reference_id.get().is_some_and(|r| self.ids.contains(&r)) {
                    if it.local.span() == it.exported.span() {
                        self.sites.push((it.span, "{} as key"));
                    } else {
                        self.sites.push((id.span, "{}"));
                    }
                    return;
                }
            }
            walk::walk_export_specifier(self, it);
        }
        fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
            if it.reference_id.get().is_some_and(|r| self.ids.contains(&r)) {
                self.sites.push((it.span, "{}"));
            }
        }
    }
    let mut sites = Sites {
        ids,
        decl,
        sites: Vec::new(),
    };
    sites.visit_program(program);
    if !sites.sites.iter().any(|(span, _)| *span == decl) {
        edits.replace(decl, to.to_string());
    }
    for (span, template) in sites.sites {
        let text = template.replace("key", from).replace("{}", to);
        edits.replace(span, text);
    }
    // Babel's Renamer splits the declaration off its export first
    // (`maybeConvertFromExportDeclaration`, `splitExportDeclaration`): the
    // declaration stays without `export`, and `export { names }` of every
    // name it declares follows it, where the renamed one is exported under
    // its old name (`default` for `export default function name() {}`).
    if let Some((keyword, end, names, default)) = exported_declaration_of(program, decl) {
        edits.blank(keyword.start as usize, keyword.end as usize);
        let exported = if default { "default" } else { from };
        let specifiers: Vec<String> = names
            .iter()
            .map(|name| {
                if *name == from {
                    format!("{to} as {exported}")
                } else {
                    (*name).to_string()
                }
            })
            .collect();
        edits.insert(
            Insert {
                at: end,
                prefix: "",
            },
            format!("\nexport {{ {} }};", specifiers.join(", ")),
            0,
        );
    }
}

/// The export declaration declaring the binding at `decl`, as Babel's
/// `splitExportDeclaration` splits it: the span of its `export` (and
/// `default`) keyword, where the statement ends, the names the declaration
/// declares in order (`getOuterBindingIdentifiers`), and whether it is the
/// default export. `export default` of a function or class without a name
/// is no binding to rename; an `export { a }` list is no declaration.
fn exported_declaration_of<'a>(
    program: &'a Program<'a>,
    decl: Span,
) -> Option<(Span, usize, Vec<&'a str>, bool)> {
    let within = |span: Span| span.start <= decl.start && decl.end <= span.end;
    program.body.iter().find_map(|stmt| match stmt {
        Statement::ExportDeclaration(e) => {
            let d = &e.declaration;
            if !within(d.span()) {
                return None;
            }
            let names: Vec<&str> = match d {
                Declaration::VariableDeclaration(v) => v
                    .declarations
                    .iter()
                    .flat_map(|d| pattern_names(&d.id))
                    .collect(),
                Declaration::FunctionDeclaration(f) => {
                    f.id.iter().map(|id| id.name.as_str()).collect()
                }
                Declaration::ClassDeclaration(c) => {
                    c.id.iter().map(|id| id.name.as_str()).collect()
                }
                _ => return None,
            };
            Some((
                Span::new(e.span.start, d.span().start),
                e.span.end as usize,
                names,
                false,
            ))
        }
        Statement::ExportDefaultDeclaration(e) => {
            let (span, name) = match &e.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                    (f.span, f.id.as_ref()?.name.as_str())
                }
                ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                    (c.span, c.id.as_ref()?.name.as_str())
                }
                _ => return None,
            };
            within(span).then(|| {
                (
                    Span::new(e.span.start, span.start),
                    e.span.end as usize,
                    vec![name],
                    true,
                )
            })
        }
        _ => None,
    })
}

/// Statements unshifted into the body: the last unshifted first.
#[derive(Default)]
struct Head {
    parts: Vec<String>,
}

impl Head {
    fn unshift(&mut self, text: String) {
        self.parts.insert(0, text);
    }
}

/// Where an unshifted statement goes: after the hashbang's line and the
/// directive prologue (a `;` closes an unterminated directive first).
fn head_at(code: &str, program: &Program<'_>) -> Insert {
    if let Some(d) = program.directives.last() {
        let end = d.span.end as usize;
        let terminated =
            code[..end].trim_end().ends_with(';') || code[end..].trim_start().starts_with(';');
        return Insert {
            at: end,
            prefix: if terminated { "" } else { ";" },
        };
    }
    // A hashbang runs to its line's end: a statement put right after it
    // would be part of the comment.
    let Some(hashbang) = &program.hashbang else {
        return Insert { at: 0, prefix: "" };
    };
    let end = hashbang.span.end as usize;
    let rest = &code[end..];
    let newline = if rest.starts_with("\r\n") {
        2
    } else if rest.starts_with(['\n', '\r', '\u{2028}', '\u{2029}']) {
        rest.chars().next().map_or(0, char::len_utf8)
    } else {
        0
    };
    Insert {
        at: end + newline,
        prefix: if newline == 0 { "\n" } else { "" },
    }
}

#[derive(Clone, Copy)]
struct Insert {
    at: usize,
    prefix: &'static str,
}

/// Text with the stretches of the old code it keeps (old start, old end,
/// offset in the text).
type MovedText = (String, Vec<(usize, usize, usize)>);

/// One text replacement, with the stretches of the old code it keeps.
struct Edit {
    start: usize,
    end: usize,
    text: String,
    moved: Vec<(usize, usize, usize)>,
    /// Pure insertions at one position apply in rank order.
    rank: u8,
}

#[derive(Default)]
struct Edits {
    list: Vec<Edit>,
}

impl Edits {
    fn replace(&mut self, span: Span, text: String) {
        self.list.push(Edit {
            start: span.start as usize,
            end: span.end as usize,
            text,
            moved: Vec::new(),
            rank: 0,
        });
    }

    /// `start..end` goes, its lines kept.
    fn blank(&mut self, start: usize, end: usize) {
        self.list.push(Edit {
            start,
            end,
            text: String::new(),
            moved: Vec::new(),
            rank: 0,
        });
    }

    fn insert(&mut self, at: Insert, text: String, rank: u8) {
        self.list.push(Edit {
            start: at.at,
            end: at.at,
            text: format!("{}{text}", at.prefix),
            moved: Vec::new(),
            rank,
        });
    }

    /// `text` after the module's last statement, on lines of its own.
    fn append(&mut self, code: &str, text: String) {
        self.append_moved(code, text, Vec::new());
    }

    /// [`Edits::append`] with the stretches of the old code `text` keeps
    /// (old start, old end, offset in `text`), so they map back.
    fn append_moved(&mut self, code: &str, text: String, mut moved: Vec<(usize, usize, usize)>) {
        let at = code.len();
        let lead = if code.ends_with('\n') || code.is_empty() {
            ""
        } else {
            "\n"
        };
        for m in &mut moved {
            m.2 += lead.len();
        }
        self.list.push(Edit {
            start: at,
            end: at,
            text: format!("{lead}{text}\n"),
            moved,
            rank: 9,
        });
    }

    /// A property's value becomes `text` (`key: text` for a shorthand).
    /// `span` of `code` with the replacements recorded inside it so far
    /// applied (the renames of a function a hoist copies out).
    fn rendered(&self, code: &str, span: Span) -> String {
        let (start, end) = (span.start as usize, span.end as usize);
        let mut inner: Vec<&Edit> = self
            .list
            .iter()
            .filter(|e| e.start >= start && e.end <= end && e.start < e.end)
            .collect();
        inner.sort_by_key(|e| (e.start, std::cmp::Reverse(e.end)));
        let mut out = String::new();
        let mut at = start;
        for e in inner {
            if e.start < at {
                continue;
            }
            out.push_str(&code[at..e.start]);
            out.push_str(&e.text);
            at = e.end;
        }
        out.push_str(&code[at..end]);
        out
    }

    fn replace_value(&mut self, code: &str, prop: &ObjectProperty<'_>, text: &str) {
        if prop.shorthand {
            let key = code_of(code, prop.key.span());
            self.replace(prop.span, format!("{key}: {text}"));
        } else {
            self.replace(prop.value.span(), text.to_string());
        }
    }

    /// Item `i` of a comma-separated list between `open` and `close` goes
    /// with its comma.
    fn remove_list_item(&mut self, code: &str, items: &[Span], i: usize, open: u32, close: u32) {
        let item = items[i];
        let (start, end) = match items.get(i + 1) {
            Some(next) => (item.start, next.start),
            None => match i.checked_sub(1).and_then(|p| items.get(p)) {
                Some(prev) => (prev.end, item.end),
                None => (open, close),
            },
        };
        let _ = code;
        self.blank(start as usize, end as usize);
    }

    /// Declarator `j` of `decl` goes with its comma (never the last one
    /// standing: the caller removes the statement then).
    fn remove_declarator(&mut self, code: &str, decl: &VariableDeclaration<'_>, j: usize) {
        let items: Vec<Span> = decl.declarations.iter().map(|d| d.span).collect();
        self.remove_list_item(code, &items, j, decl.span.start, decl.span.end);
    }

    /// One specifier of an import with others goes, with its comma and,
    /// for the last named one, its braces.
    fn remove_import_specifier(
        &mut self,
        code: &str,
        decl: &ImportDeclaration<'_>,
        specifier: &ImportDeclarationSpecifier<'_>,
    ) {
        let specifiers: &[ImportDeclarationSpecifier<'_>] =
            decl.specifiers.as_ref().map_or(&[], |s| s.as_slice());
        let named: Vec<Span> = specifiers
            .iter()
            .filter(|s| matches!(s, ImportDeclarationSpecifier::ImportSpecifier(_)))
            .map(|s| s.span())
            .collect();
        let others: Vec<&ImportDeclarationSpecifier<'_>> = specifiers
            .iter()
            .filter(|s| !matches!(s, ImportDeclarationSpecifier::ImportSpecifier(_)))
            .collect();
        let span = specifier.span();
        let text = &code[decl.span.start as usize..decl.span.end as usize];
        let rel = |at: usize| at - decl.span.start as usize;
        match specifier {
            ImportDeclarationSpecifier::ImportSpecifier(_) => {
                if named.len() > 1 {
                    let open = text[..rel(named[0].start as usize)].rfind('{').unwrap_or(0) + 1;
                    let close = text[rel(named.last().unwrap().end as usize)..]
                        .find('}')
                        .map_or(text.len(), |c| rel(named.last().unwrap().end as usize) + c);
                    self.remove_list_item(
                        code,
                        &named,
                        named.iter().position(|s| s.start == span.start).unwrap(),
                        (decl.span.start as usize + open) as u32,
                        (decl.span.start as usize + close) as u32,
                    );
                } else {
                    // `import A, { x } from` -> `import A from`: from after
                    // A to the closing brace.
                    let from = others.last().map(|o| o.span().end).unwrap_or(span.start);
                    let close = text[rel(span.end as usize)..].find('}').unwrap_or(0);
                    self.blank(from as usize, span.end as usize + close + 1);
                }
            }
            _ => {
                // The default or namespace: to the next specifier's brace or
                // name.
                let after = rel(span.end as usize);
                let next = text[after..]
                    .find(['{', '*'])
                    .or_else(|| {
                        text[after..].find(|c: char| c.is_alphabetic() || c == '_' || c == '$')
                    })
                    .map_or(after, |n| after + n);
                self.blank(span.start as usize, decl.span.start as usize + next);
            }
        }
    }

    /// Statements by index go, each leaving what keeps its neighbours apart
    /// (a `;` where they would otherwise meet).
    fn remove_statements(&mut self, code: &str, program: &Program<'_>, removed: &HashSet<usize>) {
        if removed.is_empty() {
            return;
        }
        let edges = crate::dce::stmt_edges(code, &program.body);
        let starts: HashSet<u32> = removed
            .iter()
            .map(|&i| program.body[i].span().start)
            .collect();
        let leading_safe = crate::dce::directives_end_safe(code, &program.directives);
        let mut by_index: Vec<usize> = removed.iter().copied().collect();
        by_index.sort_unstable();
        for i in by_index {
            let span = program.body[i].span();
            let text = crate::dce::removed_statement_text(&edges, i, &starts, leading_safe);
            self.list.push(Edit {
                start: span.start as usize,
                end: span.end as usize,
                text: text.to_string(),
                moved: Vec::new(),
                rank: 0,
            });
        }
    }

    /// The route statement of a split module: `import` in place of its
    /// exports, the rest of the statement gone (its values the tail holds).
    fn rewrite_route_statement(
        &mut self,
        code: &str,
        stmt: Span,
        options: Span,
        import: Option<&str>,
    ) {
        let start = stmt.start as usize;
        let mut text = String::new();
        let mut moved = Vec::new();
        match import {
            Some(import) => text.push_str(import),
            None => {
                // No export to turn around: the statement stays, its options
                // emptied.
                let prefix = &code[start..options.start as usize];
                moved.push((start, options.start as usize, text.len()));
                text.push_str(prefix);
                text.push_str("{}");
                let after = &code[options.end as usize..stmt.end as usize];
                moved.push((options.end as usize, stmt.end as usize, text.len()));
                text.push_str(after);
                text.push(';');
            }
        }
        self.list.push(Edit {
            start,
            end: stmt.end as usize,
            text,
            moved,
            rank: 0,
        });
    }

    /// The edits applied to `code`, each keeping its lines, and the map
    /// from the old offsets.
    fn apply(mut self, code: &str) -> (String, EditMap) {
        // Overlapping edits: an inner one (inside a statement that goes
        // whole) is dropped. An insertion where a replacement starts goes
        // ahead of it (the head of a module whose first statement goes:
        // behind it, the code from the replacement's end back to its start
        // is no range), and insertions at one position apply in rank order.
        self.list.sort_by(|a, b| {
            a.start
                .cmp(&b.start)
                .then_with(|| (a.start < a.end).cmp(&(b.start < b.end)))
                .then_with(|| b.end.cmp(&a.end))
                .then_with(|| a.rank.cmp(&b.rank))
        });
        let mut kept: Vec<Edit> = Vec::with_capacity(self.list.len());
        let mut covered_until = 0usize;
        for e in self.list {
            let insertion = e.start == e.end;
            if !insertion && e.start < covered_until {
                continue;
            }
            if insertion
                && kept
                    .last()
                    .is_some_and(|k| k.start < e.start && e.start < k.end)
            {
                continue;
            }
            if !insertion {
                covered_until = e.end;
            }
            kept.push(e);
        }
        let mut out = String::with_capacity(code.len() + 256);
        let mut step: Vec<Replaced> = Vec::with_capacity(kept.len());
        let mut last = 0;
        for e in kept {
            out.push_str(&code[last..e.start]);
            let removed_lines = code[e.start..e.end].matches('\n').count();
            let text_lines = e.text.matches('\n').count();
            let mut text = e.text;
            if text_lines < removed_lines {
                text.push_str(&"\n".repeat(removed_lines - text_lines));
            }
            step.push(Replaced {
                start: e.start,
                end: e.end,
                len: text.len(),
                moved: e.moved,
            });
            out.push_str(&text);
            last = e.end;
        }
        out.push_str(&code[last..]);
        let mut map = EditMap::default();
        map.push(step);
        (out, map)
    }
}

/// `stripUnreferencedTopLevelExpressionStatements`, then the directives of
/// an emptied module.
fn strip_unreferenced_expression_statements(code: String, path: &str) -> String {
    /// The stripped module, or None when nothing goes.
    fn strip(code: &str, path: &str) -> Option<String> {
        let allocator = Allocator::default();
        let program = parse(&allocator, code, path)?;
        let bindings = Bindings::of(&program);
        let local: HashSet<&str> = bindings.declared_names().into_iter().collect();
        let mut removed = HashSet::new();
        for (i, stmt) in program.body.iter().enumerate() {
            let Statement::ExpressionStatement(expr) = stmt else {
                continue;
            };
            struct Reads<'a>(bool, &'a HashSet<&'a str>);
            impl<'a> Visit<'a> for Reads<'_> {
                fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
                    self.0 |= self.1.contains(it.name.as_str());
                }
            }
            let mut reads = Reads(false, &local);
            reads.visit_expression(&expr.expression);
            if !reads.0 {
                removed.insert(i);
            }
        }
        if removed.is_empty() {
            return directives_of_empty(code, &program);
        }
        let mut edits = Edits::default();
        edits.remove_statements(code, &program, &removed);
        let (out, _) = edits.apply(code);
        Some(strip_directives_of_empty(out, path))
    }
    strip(&code, path).unwrap_or(code)
}

/// A module with no statement left loses its directives too.
fn strip_directives_of_empty(code: String, path: &str) -> String {
    let stripped = {
        let allocator = Allocator::default();
        parse(&allocator, &code, path).and_then(|program| directives_of_empty(&code, &program))
    };
    stripped.unwrap_or(code)
}

/// `code` without its directives when no statement is left; None when some
/// is, or it has none.
fn directives_of_empty(code: &str, program: &Program<'_>) -> Option<String> {
    if !program.body.is_empty() || program.directives.is_empty() {
        return None;
    }
    let mut edits = Edits::default();
    for d in &program.directives {
        let end = d.span.end as usize;
        let semi = code[end..].starts_with(';') as usize;
        edits.blank(d.span.start as usize, end + semi);
    }
    Some(edits.apply(code).0)
}

/// Three shapes of a split value the installed router-plugin (1.168.43)
/// treats otherwise than this port did, found by running
/// `tests/installed_splitter/compile.mjs` and oj over the same route files:
/// a class as a component (the package throws `Unexpected splitNode type
/// ☝️: ClassDeclaration`, as it does on `satisfies` and `!`), an `as`
/// assertion (the package exports what is under it), parentheses (Babel
/// has no node for them). Each expectation is what the script prints for
/// the input, modulo Babel's reformatting; from the repository root, with
/// the input in route.tsx:
///
/// ```text
/// printf '[{"code":%s,"id":"route.tsx","routeId":"/x",
///   "deleteNodes":["ssr","server","headers"],"addHmr":false,"production":true}]' \
///   "$(jq -Rs . < route.tsx)" | node crates/oj_compiler/tests/installed_splitter/compile.mjs
/// ```
///
/// (`"addHmr":true,"production":false` for the client's dev compile.)
#[cfg(test)]
mod parity_fix_tests {
    use super::*;

    fn client(dev: bool) -> Module<'static> {
        Module {
            side: Side::Client,
            dev,
            is_route: true,
            groupings: None,
        }
    }

    /// The client's reference compile of `code` as route.tsx.
    fn reference(code: &str, dev: bool) -> Option<String> {
        split_module(code, "route.tsx", client(dev)).unwrap()
    }

    /// The client's split module of `code` for `node`'s group.
    fn split(code: &str, node: SplitNode, dev: bool) -> Option<String> {
        split_module(code, &split_id("route.tsx", &[node]), client(dev)).unwrap()
    }

    fn parses(code: &str) {
        let allocator = Allocator::default();
        assert!(
            parse(&allocator, code, "route.tsx").is_some(),
            "does not parse:\n{code}"
        );
    }

    /// `export class ErrView ...; errorComponent: ErrView`: the package's
    /// reference compile removes the class (its `hasExport` knows no
    /// class), its split compile throws on the ClassDeclaration. This port
    /// moved the class to the split module, and the route file's `ErrView`
    /// export with it. Now the option stays in place with its class, as a
    /// fallback value stays, and the other options split as before.
    #[test]
    fn a_class_component_keeps_its_option_and_its_export() {
        let code = r#"import * as React from 'react'
import { createFileRoute } from '@tanstack/react-router'
export class ErrView extends React.Component {
  render() { return <p>err</p> }
}
export const Route = createFileRoute('/x')({
  errorComponent: ErrView,
  component: () => <div />,
})
"#;
        for dev in [false, true] {
            let out = reference(code, dev).expect("the component splits");
            parses(&out);
            assert!(
                out.contains("export class ErrView extends React.Component {"),
                "{out}"
            );
            assert!(out.contains("errorComponent: ErrView,"), "{out}");
            assert!(!out.contains("$$splitErrorComponentImporter"), "{out}");
            assert!(!out.contains("console.warn"), "{out}");
            assert!(out.contains("import * as React from 'react'"), "{out}");
            if !dev {
                assert_eq!(out.lines().count(), code.lines().count(), "{out}");
                assert!(
                    out.contains(
                        "component: lazyRouteComponent($$splitComponentImporter, 'component'),"
                    ),
                    "{out}"
                );
            }
        }
        let err = split(code, SplitNode::ErrorComponent, false).unwrap();
        parses(&err);
        assert!(!err.contains("as errorComponent"), "{err}");
        let comp = split(code, SplitNode::Component, false).unwrap();
        assert!(
            comp.contains(
                "const SplitComponent = () => <div />;\nexport { SplitComponent as component };"
            ),
            "{comp}"
        );
    }

    /// A class alone, declared or inline, leaves the module as it is (the
    /// package throws on either).
    #[test]
    fn a_class_value_is_not_split() {
        let declared = r#"import * as React from 'react'
import { createFileRoute } from '@tanstack/react-router'
class ErrView extends React.Component {
  render() { return <p>err</p> }
}
export const Route = createFileRoute('/x')({
  errorComponent: ErrView,
})
"#;
        let inline = r#"import * as React from 'react'
import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({
  component: class extends React.Component {
    render() { return <p>c</p> }
  },
})
"#;
        for code in [declared, inline] {
            assert_eq!(reference(code, false), None, "{code}");
            let dev = reference(code, true).expect("the refresh pieces");
            assert!(dev.contains("extends React.Component {"), "{dev}");
            assert!(!dev.contains("Importer"), "{dev}");
            for node in [SplitNode::Component, SplitNode::ErrorComponent] {
                let out = split(code, node, false).unwrap();
                parses(&out);
                assert!(!out.contains("Component }"), "{out}");
            }
        }
    }

    /// A class kept in the route module is a kept option to the shared
    /// bindings: what it shares with a split option of the same group
    /// moves to the shared module instead of being initialized twice.
    #[test]
    fn a_kept_class_shares_with_its_own_group() {
        let code = r#"import * as React from 'react'
import { createFileRoute } from '@tanstack/react-router'
const fmt = (s: string) => s.trim()
class ErrView extends React.Component {
  render() { return <p>{fmt('err')}</p> }
}
export const Route = createFileRoute('/x')({
  errorComponent: ErrView,
  component: () => <div>{fmt('x')}</div>,
})
"#;
        let one_group = vec![vec![SplitNode::Component, SplitNode::ErrorComponent]];
        assert_eq!(
            compute_shared_bindings(code, "route.tsx", &one_group),
            vec!["fmt".to_string()]
        );
        let module = Module {
            groupings: Some(&one_group),
            ..client(false)
        };
        let out = split_module(code, "route.tsx", module).unwrap().unwrap();
        parses(&out);
        assert!(
            out.contains("import { fmt } from 'route.tsx?tsr-shared=1';"),
            "{out}"
        );
        assert!(
            out.contains("class ErrView extends React.Component {"),
            "{out}"
        );
        assert!(!out.contains("const fmt"), "{out}");
    }

    /// `component: Foo as any`: the package's split compile exports what
    /// is under the assertion, one level of it, `Foo`'s declaration kept
    /// where it is (the value is no identifier to it: nothing removed, no
    /// export check). The port kept the assertion on the copy.
    #[test]
    fn an_as_assertion_comes_off_the_split_value() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'
const Foo = () => <div />
export const Route = createFileRoute('/x')({
  component: Foo as any,
})
"#;
        let out = reference(code, false).unwrap();
        assert!(
            out.contains("component: lazyRouteComponent($$splitComponentImporter, 'component'),"),
            "{out}"
        );
        assert!(!out.contains("const Foo"), "{out}");
        let comp = split(code, SplitNode::Component, false).unwrap();
        assert!(comp.contains("const Foo = () => <div />"), "{comp}");
        assert!(
            comp.contains("const SplitComponent = Foo;\nexport { SplitComponent as component };"),
            "{comp}"
        );

        // One level: `Foo as any as React.FC` keeps `Foo as any`.
        let nested = code.replace("Foo as any,", "(Foo as any) as React.FC,");
        let comp = split(&nested, SplitNode::Component, false).unwrap();
        assert!(
            comp.contains("const SplitComponent = Foo as any;"),
            "{comp}"
        );

        // An exported `Foo` under an assertion splits all the same (the
        // package checks exports on an identifier alone); the split module
        // imports it back from the route module.
        let exported = code.replace("const Foo", "export const Foo");
        let out = reference(&exported, false).unwrap();
        assert!(out.contains("export const Foo = () => <div />"), "{out}");
        assert!(!out.contains("console.warn"), "{out}");
        let comp = split(&exported, SplitNode::Component, false).unwrap();
        assert!(comp.contains("import { Foo } from 'route.tsx';"), "{comp}");
        assert!(comp.contains("const SplitComponent = Foo;"), "{comp}");

        // `null as any` is no fallback value: `null` moves.
        let null = code.replace("Foo as any,", "null as any,");
        let out = reference(&null, false).unwrap();
        assert!(out.contains("component: lazyRouteComponent("), "{out}");
        let comp = split(&null, SplitNode::Component, false).unwrap();
        assert!(
            comp.contains("const SplitComponent = null;\nexport { SplitComponent as component };"),
            "{comp}"
        );
    }

    /// `component: Foo satisfies React.FC`, `component: Foo!`: the package
    /// throws (`Unexpected splitNode type ☝️: TSSatisfiesExpression`,
    /// `TSNonNullExpression`); oj keeps the option where it is.
    #[test]
    fn satisfies_and_non_null_values_stay_in_place() {
        for value in ["Foo satisfies React.FC", "Foo!"] {
            let code = format!(
                "import * as React from 'react'\n\
                 import {{ createFileRoute }} from '@tanstack/react-router'\n\
                 const Foo = () => <div />\n\
                 export const Route = createFileRoute('/x')({{\n  component: {value},\n}})\n"
            );
            assert_eq!(reference(&code, false), None, "{value}");
            let dev = reference(&code, true).expect("the refresh pieces");
            assert!(dev.contains(&format!("component: {value},")), "{dev}");
            assert!(dev.contains("const Foo = () => <div />"), "{dev}");
            assert!(!dev.contains("$$splitComponentImporter"), "{dev}");
            let comp = split(&code, SplitNode::Component, false).unwrap();
            parses(&comp);
            assert!(!comp.contains("as component"), "{comp}");
        }
    }

    /// Babel has no node for parentheses: `component: (Comp)` is the
    /// identifier (its declaration moves, an exported one is not split),
    /// `(null)` the fallback value, `(({...}))` the options object. The port
    /// split `(null)` into a lazy component of `null` and exported a copy
    /// of `(Comp)`.
    #[test]
    fn parentheses_around_a_value_are_seen_through() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'
const Comp = () => <div />
export const Route = createFileRoute('/x')({
  component: (Comp),
})
"#;
        let out = reference(code, false).unwrap();
        assert!(!out.contains("const Comp"), "{out}");
        assert!(
            out.contains("component: (lazyRouteComponent($$splitComponentImporter, 'component')),"),
            "{out}"
        );
        let comp = split(code, SplitNode::Component, false).unwrap();
        assert!(comp.contains("const Comp = () => <div />"), "{comp}");
        assert!(comp.contains("export { Comp as component };"), "{comp}");
        assert!(!comp.contains("SplitComponent"), "{comp}");

        let exported = code.replace("const Comp", "export const Comp");
        assert_eq!(reference(&exported, false), None);
        let dev = reference(&exported, true).unwrap();
        assert!(
            dev.contains("console.warn(") && dev.contains("- Comp"),
            "{dev}"
        );
        assert!(dev.contains("component: (Comp),"), "{dev}");
        assert!(!dev.contains("Importer"), "{dev}");

        let fallbacks = r#"import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({
  component: (null),
  errorComponent: (undefined),
  notFoundComponent: (false),
  loader: () => 1,
})
"#;
        assert_eq!(reference(fallbacks, false), None);
        assert_eq!(
            compute_shared_bindings(fallbacks, "route.tsx", &default_groupings()),
            Vec::<String>::new()
        );

        let options = code.replace(
            "({\n  component: (Comp),\n})",
            "(({\n  component: Comp,\n}))",
        );
        let out = reference(&options, false).unwrap();
        assert!(out.contains("component: lazyRouteComponent("), "{out}");
    }

    /// The client's refresh plugin reads through them too: `(pending)` is
    /// the local it renames, `(() => ...)` the function it hoists, and the
    /// split module's lowercase function in parentheses gets the stable
    /// name.
    #[test]
    fn the_refresh_pieces_see_through_parentheses() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'
const pending = () => <p />
export const Route = createFileRoute('/x')({
  pendingComponent: (pending),
  shellComponent: (() => pending()),
  component: () => <div />,
})
"#;
        let out = reference(code, true).unwrap();
        parses(&out);
        assert!(
            out.contains("const TSRPendingComponent = () => <p />"),
            "{out}"
        );
        assert!(
            out.contains("pendingComponent: (TSRPendingComponent),"),
            "{out}"
        );
        assert!(
            out.contains("shellComponent: (TSRShellComponent),"),
            "{out}"
        );
        assert!(
            out.contains("const TSRShellComponent = () => TSRPendingComponent();"),
            "{out}"
        );

        let code = r#"import { createFileRoute } from '@tanstack/react-router'
function comp() { return <div /> }
export const Route = createFileRoute('/x')({
  component: ((comp)),
})
"#;
        let comp = split(code, SplitNode::Component, true).unwrap();
        assert!(
            comp.contains("function SplitComponent() { return <div /> }"),
            "{comp}"
        );
        assert!(
            comp.contains("export { SplitComponent as component };"),
            "{comp}"
        );
        let comp = split(code, SplitNode::Component, false).unwrap();
        assert!(comp.contains("export { comp as component };"), "{comp}");
    }

    /// The import of a component used as a route option alone goes from
    /// the route module, and the head (the lazy import, the importer) is
    /// inserted where the module's statements start. An import on the
    /// first line starts at 0, where the head goes too: the edit order put
    /// the removal first, and `apply` sliced the code from the removal's
    /// end back to 0 (`byte range starts at 57 but ends at 0`), a panic
    /// that failed every request of the route. The head goes ahead of the
    /// removed import, on its line. (An import declaring both components
    /// loses them one specifier at a time, inside the statement, and the
    /// dead-bindings pass takes the rest: those two shapes never collided.)
    #[test]
    fn a_removed_import_on_the_first_line_has_the_head_ahead_of_it() {
        let rest = "import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({
  component: Page,
  errorComponent: RouteError,
})
";
        for first in [
            "import { RouteError } from './route-error'\nimport Page from './page'\n",
            "import Page from './page'\nimport { RouteError } from './route-error'\n",
            "import Page, { RouteError } from './page'\n",
            "import { RouteError, Page } from './page'\n",
        ] {
            let code = format!("{first}{rest}");
            for dev in [false, true] {
                let out = reference(&code, dev).expect("the options split");
                parses(&out);
                assert!(!out.contains("./page"), "{out}");
                assert!(!out.contains("./route-error"), "{out}");
                if dev {
                    assert!(out.contains("component: TSRSplitComponent,"), "{out}");
                    assert!(
                        out.contains("errorComponent: TSRSplitErrorComponent,"),
                        "{out}"
                    );
                } else {
                    assert!(
                        out.contains(
                            "component: lazyRouteComponent($$splitComponentImporter, 'component'),"
                        ),
                        "{out}"
                    );
                    assert!(
                        out.contains(
                            "errorComponent: lazyRouteComponent($$splitErrorComponentImporter, 'errorComponent'),"
                        ),
                        "{out}"
                    );
                }
                let first_line = out.lines().next().unwrap();
                assert!(
                    first_line.starts_with("const $$splitErrorComponentImporter = () => import("),
                    "the head takes the first line: {out}"
                );
                assert!(
                    first_line
                        .contains("import { lazyRouteComponent } from '@tanstack/react-router'"),
                    "{out}"
                );
                if !dev {
                    assert_eq!(out.lines().count(), code.lines().count(), "{out}");
                }
            }
            let err = split(&code, SplitNode::ErrorComponent, false).unwrap();
            parses(&err);
            assert!(err.contains("{ RouteError } from '"), "{err}");
            assert!(
                err.contains("const SplitErrorComponent = RouteError;"),
                "{err}"
            );
            assert!(
                err.contains("export { SplitErrorComponent as errorComponent };"),
                "{err}"
            );
            let comp = split(&code, SplitNode::Component, false).unwrap();
            parses(&comp);
            assert!(comp.contains(" from './page'"), "{comp}");
            assert!(comp.contains("const SplitComponent = Page;"), "{comp}");
            assert!(
                comp.contains("export { SplitComponent as component };"),
                "{comp}"
            );
        }
    }

    /// The head goes after the directive prologue and after a hashbang's
    /// line: where the removed import starts right there (a terminated
    /// directive and the import on one line, the line after a hashbang),
    /// the same two edits meet, and the head goes ahead. A directive on a
    /// line of its own meets nothing; the import's line stays blank.
    #[test]
    fn a_removed_import_right_after_a_directive_or_a_hashbang_has_the_head_ahead_of_it() {
        let rest = "import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({ errorComponent: RouteError })
";
        let import = "import { RouteError } from './route-error'";
        for (lead, head_prefix, head_line, import_line) in [
            ("'use client';", "'use client';", 0, 0),
            ("'use client'\n", "'use client';", 0, 1),
            ("#!/usr/bin/env node\n", "", 1, 1),
        ] {
            let code = format!("{lead}{import}\n{rest}");
            let out = reference(&code, false).unwrap();
            parses(&out);
            let lines: Vec<&str> = out.lines().collect();
            assert_eq!(lines.len(), code.lines().count(), "{out}");
            assert!(!out.contains("./route-error"), "{out}");
            let expected = format!("{head_prefix}const $$splitErrorComponentImporter");
            assert!(lines[head_line].starts_with(&expected), "{out}");
            if head_line > 0 {
                assert_eq!(lines[0], lead.trim_end_matches('\n'), "{out}");
            }
            if import_line > head_line {
                assert_eq!(lines[import_line], "", "the import's line: {out}");
            }
        }
    }

    /// The route statement first in the file, its options reading a shared
    /// binding: the split modules put the shared import at 0 and replace
    /// the statement at 0 (the shared import ahead), and the reference
    /// compile puts its head at 0 ahead of the statement's rewritten
    /// options.
    #[test]
    fn a_route_statement_on_the_first_line_has_the_split_modules_head_ahead_of_it() {
        let code = "export const Route = createFileRoute('/x')({
  component: () => <div>{label}</div>,
  errorComponent: () => <p>{label}</p>,
})
import { createFileRoute } from '@tanstack/react-router'
const label = 'x'
";
        for node in [SplitNode::Component, SplitNode::ErrorComponent] {
            let out = split(code, node, false).unwrap();
            parses(&out);
            assert!(
                out.starts_with("import { label } from '"),
                "the shared import takes the first line: {out}"
            );
            assert!(!out.contains("createFileRoute("), "{out}");
            assert!(out.contains("{label}"), "{out}");
        }
        for dev in [false, true] {
            let out = reference(code, dev).unwrap();
            parses(&out);
            assert!(
                out.starts_with("const $$splitErrorComponentImporter = "),
                "{out}"
            );
            assert!(
                out.contains("export const Route = createFileRoute('/x')({"),
                "{out}"
            );
        }
    }

    /// A stable component declared beside the route in one `export const`
    /// (exported, so not split, and renamed by the dev client, which blanks
    /// the statement's `export` and re-exports the names after it, as
    /// Babel's `splitExportDeclaration` does), with an option that splits:
    /// its refresh piece goes in ahead of the statement, at the blanked
    /// keyword's start. The piece goes first, whatever the statement's line.
    #[test]
    fn the_refresh_piece_goes_ahead_of_a_route_statement_whose_export_is_blanked() {
        let code = "import { createFileRoute } from '@tanstack/react-router'
export const page = () => <div />, Route = createFileRoute('/x')({
  component: page,
  errorComponent: () => <p />,
})
";
        let out = reference(code, true).unwrap();
        parses(&out);
        assert!(!out.contains("export const page"), "{out}");
        assert!(out.contains("component: TSRComponent,"), "{out}");
        assert!(
            out.contains("errorComponent: TSRSplitErrorComponent,"),
            "{out}"
        );
        assert!(
            out.contains("export { TSRComponent as page, Route };"),
            "{out}"
        );
        let statement = out
            .find("const TSRComponent = () => <div />, Route = ")
            .unwrap();
        let piece = out.find("const TSRSplitErrorComponent = ").unwrap();
        assert!(
            piece < statement,
            "the refresh piece ahead of the statement: {out}"
        );
    }

    /// A shared binding declared by the module's first statement: the
    /// split module imports it from the shared module, by a head inserted
    /// at 0, and replaces the declaration, at 0 too. The import goes ahead.
    #[test]
    fn a_shared_declaration_on_the_first_line_has_the_split_modules_head_ahead_of_it() {
        let code = "export const label = 'x'
import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({
  component: () => <div>{label}</div>,
  errorComponent: () => <p>{label}</p>,
})
";
        let shared = split_module(code, &shared_id("route.tsx"), client(false))
            .unwrap()
            .expect("label is shared");
        parses(&shared);
        assert!(shared.contains("const label = 'x'"), "{shared}");
        assert!(shared.contains("export { label };"), "{shared}");
        for node in [SplitNode::Component, SplitNode::ErrorComponent] {
            let out = split(code, node, false).unwrap();
            parses(&out);
            let first = out.lines().next().unwrap();
            assert!(
                first.starts_with("import { label } from '"),
                "the shared import takes the first line: {out}"
            );
            assert!(!out.contains("export const label"), "{out}");
            assert!(out.contains("{label}"), "{out}");
        }
        // The reference: head at 0, the removed export at 0. Nothing left in
        // it reads `label`, so the dead-bindings pass drops the shared import
        // the head led with, and the importers lead.
        let out = reference(code, false).unwrap();
        parses(&out);
        assert!(
            out.starts_with("const $$splitErrorComponentImporter = "),
            "{out}"
        );
        assert!(out.contains("export { label } from '"), "{out}");
        assert!(!out.contains("export const label"), "{out}");
    }

    /// `Edits::apply` with an insertion at a replaced range's start: the
    /// insertion lands ahead of the replacement, one at its end after it,
    /// and the positions map past them.
    #[test]
    fn an_insertion_at_a_replaced_ranges_start_goes_ahead_of_it() {
        let code = "aaa\nbbb\nccc\n";
        let mut edits = Edits::default();
        edits.blank(0, 4);
        edits.insert(Insert { at: 0, prefix: "" }, "head;".to_string(), 0);
        edits.insert(Insert { at: 4, prefix: "" }, "after;".to_string(), 1);
        edits.replace(Span::new(4, 7), "BBB".to_string());
        edits.insert(Insert { at: 4, prefix: "" }, "before;".to_string(), 0);
        let (out, map) = edits.apply(code);
        assert_eq!(out, "head;\nbefore;after;BBB\nccc\n");
        assert_eq!(map.map(0), None, "inside the removed range");
        assert_eq!(map.map(8).map(|at| &out[at as usize..]), Some("ccc\n"));
        assert_eq!(map.map(12), Some(out.len() as u32));

        // A removal at 0 alone, and insertions at 0 alone, as before.
        let mut edits = Edits::default();
        edits.blank(0, 4);
        assert_eq!(edits.apply(code).0, "\nbbb\nccc\n");
        let mut edits = Edits::default();
        edits.insert(Insert { at: 0, prefix: "" }, "b;".to_string(), 1);
        edits.insert(Insert { at: 0, prefix: "" }, "a;".to_string(), 0);
        assert_eq!(edits.apply(code).0, "a;b;aaa\nbbb\nccc\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(code: &str, hmr: bool) -> Option<String> {
        try_reference(code, hmr).unwrap()
    }

    fn try_reference(code: &str, hmr: bool) -> Result<Option<String>, String> {
        let groupings = default_groupings();
        let shared = compute_shared_bindings(code, "route.tsx", &groupings);
        compile_reference(
            code,
            "route.tsx",
            Reference {
                groupings: &groupings,
                delete: &[],
                hmr: hmr.then_some(Hmr {
                    module_id: "route.tsx",
                    route_id: Some("/"),
                }),
                shared: &shared,
                production: false,
            },
        )
    }

    /// A route naming `hot` itself keeps its binding: the refresh block's
    /// `hot` is the next free name (the plugin declares `const hot` at the
    /// top level and fails such a route with `Duplicate declaration "hot"`).
    #[test]
    fn the_refresh_blocks_hot_steps_aside_for_the_routes_own() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'
const hot = 1
const hotData = 2
export const Route = createFileRoute('/x')({
  loader: () => hot + hotData,
  component: () => <div>{hot}</div>,
})
"#;
        let out = reference(code, true).unwrap();
        parses(&out);
        assert!(
            out.contains("const hot2 = import.meta.hot\nif (hot2 && typeof window"),
            "{out}"
        );
        assert!(out.contains("hot2.data ??= {}"), "{out}");
        assert!(!out.contains("\nconst hot = import.meta.hot"), "{out}");
        // `hot` is shared with the split component and imported back: one
        // `hot` binding, the import.
        assert!(
            out.contains("import { hot } from 'route.tsx?tsr-shared=1'"),
            "{out}"
        );
        assert!(!out.contains("const hot = 1"), "{out}");
        // A route without one keeps the plugin's name.
        let plain = reference(
            r#"import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({ component: () => <div /> })
"#,
            true,
        )
        .unwrap();
        assert!(plain.contains("const hot = import.meta.hot"), "{plain}");
    }

    /// A hashbang runs to its line's end: the head of a compile goes on
    /// the next line, not into the comment.
    #[test]
    fn the_head_goes_after_a_hashbangs_line() {
        let code = "#!/usr/bin/env node\nimport { createFileRoute } from '@tanstack/react-router'\nexport const Route = createFileRoute('/x')({ component: () => <div /> })\n";
        let out = reference(code, false).unwrap();
        parses(&out);
        let mut lines = out.lines();
        assert_eq!(lines.next(), Some("#!/usr/bin/env node"));
        let second = lines.next().unwrap();
        assert!(
            second.starts_with("const $$splitComponentImporter = "),
            "{out}"
        );
        assert!(
            second.ends_with("import { createFileRoute } from '@tanstack/react-router'"),
            "the imports keep their line: {out}"
        );
        assert_eq!(out.lines().count(), code.lines().count(), "{out}");
        // No line after the hashbang: the head gets one of its own.
        let bare = "#!/usr/bin/env node";
        assert_eq!(head_at(bare, &parse_for(bare)).at, bare.len());
        let crlf = "#!/usr/bin/env node\r\nexport {}\r\n";
        assert_eq!(
            head_at(crlf, &parse_for(crlf)).at,
            "#!/usr/bin/env node\r\n".len()
        );
    }

    fn parse_for(code: &str) -> Program<'static> {
        let allocator: &'static Allocator = Box::leak(Box::new(Allocator::default()));
        let code: &'static str = Box::leak(code.to_string().into_boxed_str());
        Parser::new(allocator, code, SourceType::tsx())
            .parse()
            .program
    }

    /// Two `createFileRoute` calls in one file: every compile takes the
    /// first (the plugin splits both and exports the last call's values
    /// under the first's names, so the first route renders the second's
    /// component).
    #[test]
    fn two_route_calls_split_the_first_everywhere() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'
const shared = 'x'
export const Route = createFileRoute('/x')({
  loader: () => shared,
  component: () => <div>{shared}</div>,
})
export const Other = createFileRoute('/y')({ component: () => <div>y</div> })
"#;
        let groupings = default_groupings();
        assert_eq!(
            compute_shared_bindings(code, "route.tsx", &groupings),
            ["shared"]
        );
        let out = reference(code, false).unwrap();
        assert!(
            out.contains("import { shared } from 'route.tsx?tsr-shared=1'"),
            "{out}"
        );
        assert!(
            out.contains(
                "export const Other = createFileRoute('/y')({ component: () => <div>y</div> })"
            ),
            "{out}"
        );
        let split = compile_virtual(
            code,
            "route.tsx",
            &[SplitNode::Component],
            &["shared".to_string()],
            false,
        )
        .unwrap();
        assert!(split.contains("<div>{shared}</div>"), "{split}");
        assert!(!split.contains("<div>y</div>"), "{split}");
    }

    fn parses(code: &str) {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, code, SourceType::tsx()).parse();
        assert!(
            parsed.diagnostics.is_empty(),
            "does not parse: {:?}\n{code}",
            parsed.diagnostics
        );
    }

    #[test]
    fn the_split_ident_sorts_and_joins_the_group() {
        assert_eq!(split_ident(&[SplitNode::Component]), "component");
        assert_eq!(
            split_ident(&[SplitNode::NotFoundComponent, SplitNode::Component]),
            "component---notFoundComponent"
        );
        assert_eq!(
            decode_split_ident("component---notFoundComponent---component---bogus"),
            [SplitNode::Component, SplitNode::NotFoundComponent]
        );
        assert_eq!(
            split_query_of("/app/src/routes/a.tsx?tsr-split=component"),
            Some("component")
        );
        assert!(is_shared_id("/app/a.tsx?tsr-shared=1"));
        assert!(!is_shared_id("/app/a.tsx?tsr-split=component"));
    }

    #[test]
    fn an_inline_component_leaves_the_route_for_its_split_module() {
        let code = r#"import * as React from 'react'
import { createFileRoute } from '@tanstack/react-router'
import { TEST_DATA } from '../test.const'

const Button = (props: { children: any }) => <button>{props.children}</button>

export const Route = createFileRoute('/')({
  component: () => (
    <div className="p-2">
      <h3>{TEST_DATA.welcome}</h3>
      <Button>Click me</Button>
    </div>
  ),
})

export const test = 'test'
"#;
        let out = reference(code, false).expect("split");
        parses(&out);
        assert_eq!(out.lines().count(), code.lines().count(), "{out}");
        assert!(out.starts_with("const $$splitComponentImporter = () => import('route.tsx?tsr-split=component');import { lazyRouteComponent } from '@tanstack/react-router';import * as React"), "{out}");
        assert!(
            out.contains("component: lazyRouteComponent($$splitComponentImporter, 'component')"),
            "{out}"
        );
        assert!(
            !out.contains("TEST_DATA"),
            "the component's import went: {out}"
        );
        assert!(!out.contains("const Button"), "{out}");
        assert!(out.contains("export const test = 'test'"), "{out}");

        let split = compile_virtual(
            code,
            "route.tsx?tsr-split=component",
            &[SplitNode::Component],
            &[],
            false,
        )
        .unwrap();
        parses(&split);
        assert!(
            split.contains("import { TEST_DATA } from '../test.const'"),
            "{split}"
        );
        assert!(split.contains("const Button"), "{split}");
        assert!(split.contains("const SplitComponent = () => ("), "{split}");
        assert!(
            split.contains("export { SplitComponent as component };"),
            "{split}"
        );
        assert!(!split.contains("createFileRoute"), "{split}");
        assert!(!split.contains("export const test"), "{split}");

        let error = compile_virtual(
            code,
            "route.tsx?tsr-split=errorComponent",
            &[SplitNode::ErrorComponent],
            &[],
            false,
        )
        .unwrap();
        parses(&error);
        assert!(
            !error.contains("Button") && !error.contains("TEST_DATA"),
            "{error}"
        );
    }

    #[test]
    fn what_the_loader_and_the_component_share_moves_to_the_shared_module() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'

const collection = { name: 'todos', preload: async () => {} }

export const Route = createFileRoute('/todos')({
  loader: async () => {
    await collection.preload()
    return { data: 'loaded' }
  },
  component: () => <div>{collection.name}</div>,
})
"#;
        let groupings = default_groupings();
        let shared = compute_shared_bindings(code, "route.tsx", &groupings);
        assert_eq!(shared, ["collection"]);
        let out = reference(code, false).unwrap();
        parses(&out);
        assert!(
            out.starts_with(
                "import { collection } from 'route.tsx?tsr-shared=1';const $$splitComponentImporter"
            ),
            "{out}"
        );
        assert!(!out.contains("const collection ="), "{out}");
        let split = compile_virtual(
            code,
            "route.tsx?tsr-split=component",
            &[SplitNode::Component],
            &shared,
            false,
        )
        .unwrap();
        parses(&split);
        assert!(
            split.contains("import { collection } from 'route.tsx?tsr-shared=1'"),
            "{split}"
        );
        assert!(!split.contains("const collection ="), "{split}");
        let module = compile_shared(code, "route.tsx?tsr-shared=1", &shared).unwrap();
        parses(&module);
        assert!(module.contains("const collection ="), "{module}");
        assert!(module.contains("export { collection };"), "{module}");
        assert!(
            !module.contains("createFileRoute") && !module.contains("Route"),
            "{module}"
        );
    }

    #[test]
    fn the_clients_route_gets_the_refresh_pieces() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'
import { fetchPosts } from '../posts'

export const Route = createFileRoute('/posts')({
  loader: fetchPosts,
  component: PostsComponent,
  pendingComponent: () => <p>wait</p>,
})

const PostsComponent = () => <div>posts</div>
"#;
        let out = reference(code, true).unwrap();
        parses(&out);
        assert!(out.contains("const TSRSplitComponent = (() => {"), "{out}");
        assert!(out.contains("component: TSRSplitComponent"), "{out}");
        assert!(
            out.contains("const TSRPendingComponent = () => <p>wait</p>;"),
            "{out}"
        );
        assert!(
            out.contains("pendingComponent: TSRPendingComponent"),
            "{out}"
        );
        assert!(
            out.contains("ignoredExportsById.set(\"route.tsx\", ['Route'])"),
            "{out}"
        );
        assert!(
            out.contains("export function TSRFastRefreshAnchor() { return null }"),
            "{out}"
        );
        assert!(
            out.contains("const initialRouteId = \"/\" ?? hotData['tsr-route-id']"),
            "{out}"
        );
        assert!(!out.contains("const PostsComponent"), "{out}");
    }

    #[test]
    fn a_root_route_only_gets_the_refresh_pieces() {
        let code = r#"import { createRootRoute, Outlet } from '@tanstack/react-router'

export const Route = createRootRoute({
  component: () => <Outlet />,
})
"#;
        assert_eq!(reference(code, false), None);
        let groupings = default_groupings();
        let out = compile_reference(
            code,
            "route.tsx",
            Reference {
                groupings: &groupings,
                delete: &[],
                hmr: Some(Hmr {
                    module_id: "route.tsx",
                    route_id: None,
                }),
                shared: &[],
                production: false,
            },
        )
        .unwrap()
        .unwrap();
        parses(&out);
        assert!(
            out.contains("const TSRComponent = () => <Outlet />;"),
            "{out}"
        );
        assert!(
            out.contains("const initialRouteId = Route.id ?? hotData['tsr-route-id']"),
            "{out}"
        );
    }

    #[test]
    fn route_groupings_come_from_the_routes_own_options() {
        let code = "export const Route = createFileRoute('/')({ codeSplitGroupings: [['component', 'loader']], component: C })";
        assert_eq!(
            groupings_of(code, "r.tsx").unwrap(),
            Some(vec![vec![SplitNode::Component, SplitNode::Loader]])
        );
        let dup = "export const Route = createFileRoute('/')({ codeSplitGroupings: [['component'], ['component']] })";
        assert!(groupings_of(dup, "r.tsx").is_err());
        // The same checks over keys from a config.
        assert_eq!(
            groupings_from_keys(&[vec!["errorComponent", "notFoundComponent"]]).unwrap(),
            vec![vec![
                SplitNode::ErrorComponent,
                SplitNode::NotFoundComponent
            ]]
        );
        assert!(groupings_from_keys(&[vec!["component"], vec!["ssr"]])
            .unwrap_err()
            .contains("\"ssr\" is not one of"));
        assert!(groupings_from_keys(&[vec!["loader"], vec!["loader"]])
            .unwrap_err()
            .contains("appears more than once"));
    }

    // The plugin checks `t.isObjectProperty` at every site: a method or an
    // accessor option is an ObjectMethod to Babel, neither split, deleted,
    // hoisted nor renamed.
    #[test]
    fn method_and_accessor_options_stay_in_place() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'
import { fetchPosts } from '../posts'

export const Route = createFileRoute('/x')({
  async loader({ params }) {
    return fetchPosts(params)
  },
  component() {
    return <div>posts</div>
  },
  get errorComponent() { return ErrorView },
})

function ErrorView() { return <p>err</p> }
"#;
        assert_eq!(reference(code, false), None, "the server's compile");
        let out = reference(code, true).unwrap();
        parses(&out);
        for kept in [
            "  async loader({ params }) {\n    return fetchPosts(params)\n  },",
            "  component() {\n    return <div>posts</div>\n  },",
            "  get errorComponent() { return ErrorView },",
            "import { fetchPosts } from '../posts'",
            "function ErrorView() { return <p>err</p> }",
        ] {
            assert!(out.contains(kept), "{kept:?} in\n{out}");
        }
        assert!(!out.contains("TSRSplit"), "{out}");
        assert!(!out.contains("lazyRouteComponent"), "{out}");
        assert!(
            out.contains("export function TSRFastRefreshAnchor() { return null }"),
            "{out}"
        );
        let targets = [SplitNode::Component];
        let split = compile_virtual(code, "route.tsx?tsr-split=component", &targets, &[], true)
            .unwrap_or_default();
        assert!(
            !split.contains("SplitComponent"),
            "nothing to split:\n{split}"
        );
        assert!(!split.contains("export"), "nothing to split:\n{split}");
    }

    // deleteNodes: the client's `headers() {...}` in method form is no
    // ObjectProperty either, so it and what it imports stay.
    #[test]
    fn a_method_form_headers_option_stays_in_the_client() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'
import { secret } from '../server-only'

export const Route = createFileRoute('/x')({
  headers() { return { 'x-s': secret } },
  server: { handlers: {} },
  component: () => <div />,
})
"#;
        let groupings = default_groupings();
        let out = compile_reference(
            code,
            "route.tsx",
            Reference {
                groupings: &groupings,
                delete: crate::route_options::CLIENT_DELETED_ROUTE_OPTIONS,
                hmr: None,
                shared: &[],
                production: false,
            },
        )
        .unwrap()
        .unwrap();
        parses(&out);
        assert!(
            out.contains("  headers() { return { 'x-s': secret } },"),
            "{out}"
        );
        assert!(
            out.contains("import { secret } from '../server-only'"),
            "{out}"
        );
        assert!(!out.contains("server: { handlers: {} }"), "{out}");
        assert!(
            out.contains("component: lazyRouteComponent($$splitComponentImporter, 'component')"),
            "{out}"
        );
    }

    // scope.rename of a name a destructuring pattern declares: a shorthand
    // property is written out (`{ pending: TSRPendingComponent }`, with its
    // default kept), an array element renamed in place.
    #[test]
    fn a_renamed_shorthand_pattern_property_is_written_out() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'
import { indicators } from '../ui'

const { pending } = indicators
export { pending }

export const Route = createFileRoute('/x')({
  pendingComponent: pending,
  component: () => <div />,
})
"#;
        let out = reference(code, true).unwrap();
        parses(&out);
        assert!(
            out.contains("const { pending: TSRPendingComponent } = indicators"),
            "{out}"
        );
        assert!(
            out.contains("export { TSRPendingComponent as pending }"),
            "{out}"
        );
        assert!(
            out.contains("pendingComponent: TSRPendingComponent,"),
            "{out}"
        );

        let code = r#"import { createFileRoute } from '@tanstack/react-router'
import { indicators, fallback, list } from '../ui'

const { pending = fallback } = indicators
const [shell] = list

export const Route = createFileRoute('/x')({
  pendingComponent: pending,
  shellComponent: shell,
  component: () => <div />,
})
"#;
        let out = reference(code, true).unwrap();
        parses(&out);
        assert!(
            out.contains("const { pending: TSRPendingComponent = fallback } = indicators"),
            "{out}"
        );
        assert!(out.contains("const [TSRShellComponent] = list"), "{out}");
        assert!(out.contains("shellComponent: TSRShellComponent,"), "{out}");
    }

    // A renamed name declared with `export`: Babel's Renamer splits the
    // declaration off its export (`splitExportDeclaration`) before renaming,
    // so the module still exports the old name. Checked against the
    // compiler: `const TSRPendingComponent = ...; export { TSRPendingComponent
    // as pending };`, every name of a destructuring in the list, `as default`
    // for a default-exported function.
    // compiler-helpers' `collectIdentifiersFromNode` takes a name only where
    // Babel's `isReferenced` holds, so what a group assigns and never reads
    // is not its reference: a `let` the loader reads and the component only
    // writes is not shared (the reference keeps it in the file, the split
    // component gets its own copy), where a shared copy would be assigned
    // through an import, which no bundler takes. An update (`x++`) and a
    // member assignment's object read the name.
    #[test]
    fn what_a_group_only_assigns_is_not_its_reference() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'
let last: string | undefined
let pair: [number, number] = [0, 0]
let bag: { n: number } = { n: 0 }
export const Route = createFileRoute('/a')({
  loader: () => { if (last !== 'x') { last = 'x' } return last },
  component: Comp,
})
function Comp() {
  last = 'y'
  last += '!'
  ;[pair[0]] = [1]
  ;({ n: bag.n } = { n: 2 })
  return <div>{String(1)}</div>
}
"#;
        let groupings = default_groupings();
        assert_eq!(
            compute_shared_bindings(code, "route.tsx", &groupings),
            Vec::<String>::new(),
            "no group reads a name another group reads"
        );
        let out = reference(code, false).unwrap();
        parses(&out);
        assert!(out.contains("\nlet last: string | undefined\n"), "{out}");
        assert!(!out.contains("tsr-shared"), "{out}");

        let code = r#"import { createFileRoute } from '@tanstack/react-router'
let hits = 0
let box = { n: 0 }
export const Route = createFileRoute('/a')({
  loader: () => hits + box.n,
  component: Comp,
})
function Comp() { hits++; box.n = 1; return <div/> }
"#;
        let mut shared = compute_shared_bindings(code, "route.tsx", &groupings);
        shared.sort();
        assert_eq!(
            shared,
            ["box", "hits"],
            "an update and a member assignment read the name"
        );
    }

    // react-refresh-route-components renames a lowercase local, then hoists
    // the inline functions: a hoisted function that calls the renamed one
    // calls it by its new name, whichever option comes first.
    #[test]
    fn a_hoisted_function_carries_the_renames_inside_it() {
        for code in [
            r#"import { createFileRoute } from '@tanstack/react-router'

const pending = () => <p>wait</p>

export const Route = createFileRoute('/x')({
  pendingComponent: pending,
  shellComponent: () => <div>{pending()}</div>,
  loader: () => 1,
})
"#,
            r#"import { createFileRoute } from '@tanstack/react-router'

const pending = () => <p>wait</p>

export const Route = createFileRoute('/x')({
  shellComponent: () => <div>{pending()}</div>,
  pendingComponent: pending,
  loader: () => 1,
})
"#,
        ] {
            let out = reference(code, true).unwrap();
            parses(&out);
            assert!(
                out.contains("const TSRShellComponent = () => <div>{TSRPendingComponent()}</div>;"),
                "{out}"
            );
            assert!(
                out.contains("const TSRPendingComponent = () => <p>wait</p>"),
                "{out}"
            );
            assert!(!out.contains("pending()"), "{out}");
        }
    }

    #[test]
    fn an_exported_declaration_renamed_is_split_off_its_export() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'

export const pending = () => <p/>

export const Route = createFileRoute('/x')({
  pendingComponent: pending,
  component: () => <div />,
})
"#;
        let out = reference(code, true).unwrap();
        parses(&out);
        assert!(
            out.contains("\nconst TSRPendingComponent = () => <p/>"),
            "{out}"
        );
        assert!(
            out.contains("export { TSRPendingComponent as pending };"),
            "{out}"
        );
        assert!(!out.contains("export const TSRPendingComponent"), "{out}");
        assert!(
            out.contains("pendingComponent: TSRPendingComponent,"),
            "{out}"
        );

        let code = r#"import { createFileRoute } from '@tanstack/react-router'
import { indicators } from '../ui'

export const { pending, other } = indicators

export const Route = createFileRoute('/x')({
  pendingComponent: pending,
  component: () => <div />,
})
"#;
        let out = reference(code, true).unwrap();
        parses(&out);
        assert!(
            out.contains("\nconst { pending: TSRPendingComponent, other } = indicators"),
            "{out}"
        );
        assert!(
            out.contains("export { TSRPendingComponent as pending, other };"),
            "{out}"
        );

        let code = r#"import { createFileRoute } from '@tanstack/react-router'

export default function pending() { return <p/> }

export const Route = createFileRoute('/x')({
  pendingComponent: pending,
  component: () => <div />,
})
"#;
        let out = reference(code, true).unwrap();
        parses(&out);
        assert!(
            out.contains("\nfunction TSRPendingComponent() { return <p/> }"),
            "{out}"
        );
        assert!(
            out.contains("export { TSRPendingComponent as default };"),
            "{out}"
        );
        assert!(!out.contains("export default"), "{out}");
    }

    // A renamed name is no shared binding any more: its declarator stays
    // (renamed), and the shared import of the old name is dead.
    #[test]
    fn a_renamed_shared_name_keeps_its_declaration() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'
import { indicators } from '../ui'

const { pending } = indicators

export const Route = createFileRoute('/x')({
  pendingComponent: pending,
  component: () => <div>{pending}</div>,
})
"#;
        let groupings = default_groupings();
        assert_eq!(
            compute_shared_bindings(code, "route.tsx", &groupings),
            ["pending"]
        );
        let out = reference(code, true).unwrap();
        parses(&out);
        assert!(
            out.contains("const { pending: TSRPendingComponent } = indicators"),
            "{out}"
        );
        assert!(out.contains("import { indicators } from '../ui'"), "{out}");
        assert!(!out.contains("tsr-shared"), "{out}");
    }

    // A declarator kept for its renamed name while another of its names is
    // shared would declare that name twice (the shared import brings it
    // back): the compile fails as the plugin's does, instead of a module
    // that throws when it evaluates.
    #[test]
    fn a_shared_declarator_beside_a_renamed_name_fails_the_compile() {
        let code = r#"import { createFileRoute } from '@tanstack/react-router'
import { indicators } from '../ui'

const { pending, other } = indicators

export const Route = createFileRoute('/x')({
  pendingComponent: pending,
  component: () => <div>{other}</div>,
})
"#;
        let groupings = default_groupings();
        assert_eq!(
            compute_shared_bindings(code, "route.tsx", &groupings),
            ["pending", "other"]
        );
        assert_eq!(
            try_reference(code, true),
            Err("Duplicate declaration \"other\"".to_string())
        );
        // The server's compile renames nothing: the declarator goes whole.
        let out = reference(code, false).unwrap();
        parses(&out);
        assert!(!out.contains("= indicators"), "{out}");
        assert!(
            out.contains("import { pending } from 'route.tsx?tsr-shared=1';"),
            "{out}"
        );
    }

    // The HMR route id is the first factory call's literal, not the first
    // mention of `createFileRoute(` in the text.
    #[test]
    fn the_route_id_is_the_calls_not_a_comments() {
        let code = r#"// Like createFileRoute('/other') but for this route.
import { createFileRoute } from '@tanstack/react-router'
const note = "createFileRoute('/nor-this')"
export const Route = createFileRoute('/x')({ component: () => <div>{note}</div> })
"#;
        assert_eq!(route_id_of(code, "route.tsx").as_deref(), Some("/x"));
        let module = Module {
            side: Side::Client,
            dev: true,
            is_route: true,
            groupings: None,
        };
        let out = split_module(code, "route.tsx", module).unwrap().unwrap();
        assert!(
            out.contains("const initialRouteId = \"/x\" ?? hotData['tsr-route-id']"),
            "{out}"
        );
        assert_eq!(
            route_id_of("export const Route = createFileRoute(`/t`)({})", "r.tsx").as_deref(),
            Some("/t")
        );
        assert_eq!(
            route_id_of(
                "// createFileRoute('/x')\nexport const Route = createRootRoute({})",
                "r.tsx"
            )
            .as_deref(),
            Some("__root__")
        );
        assert_eq!(
            route_id_of(
                "export const Route = createRootRouteWithContext<C>()({})",
                "r.tsx"
            )
            .as_deref(),
            Some("__root__")
        );
        assert_eq!(route_id_of("const x = createFileRoute", "r.tsx"), None);
    }

    // ---- Parity with TanStack's own fixtures ---------------------------------
    //
    // The splitter runs over the plugin's own fixtures (the copy under
    // e2e/fixtures/tanstack-router-tests, or the checkout
    // `OJ_TANSTACK_ROUTER_TESTS=<router repo>/packages/router-plugin/tests`
    // names) and each output is compared with its snapshot statement by
    // statement, in order (printed by oxc on both sides, so formatting is no
    // difference).

    fn fixtures_dir() -> std::path::PathBuf {
        match std::env::var_os("OJ_TANSTACK_ROUTER_TESTS") {
            Some(dir) => std::path::PathBuf::from(dir),
            None => std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../e2e/fixtures/tanstack-router-tests/router-plugin/tests"),
        }
    }

    /// The statements of `code`, each printed by oxc without its comments
    /// (Babel moves a trailing comment to the next line and drops one
    /// inside an expression; oj keeps the text as written), in order; the
    /// refresh blocks (whose text differs from a snapshot by construction)
    /// counted apart, or kept among the statements when `with_refresh`
    /// (then the count is zero).
    fn statements_of(code: &str, path: &str, with_refresh: bool) -> (Vec<String>, usize) {
        let allocator = Allocator::default();
        let program =
            parse(&allocator, code, path).unwrap_or_else(|| panic!("parse {path}:\n{code}"));
        let options = oxc_codegen::CodegenOptions {
            comments: oxc_codegen::CommentOptions::disabled(),
            ..Default::default()
        };
        let printed = oxc_codegen::Codegen::new()
            .with_options(options)
            .build(&program)
            .code;
        let allocator2 = Allocator::default();
        let program2 = parse(&allocator2, &printed, path).expect("printed parses");
        let mut out = Vec::new();
        let mut refresh = 0;
        for stmt in &program2.body {
            if matches!(stmt, Statement::EmptyStatement(_)) {
                continue;
            }
            let text = code_of(&printed, stmt.span());
            if !with_refresh
                && (text.contains("__TSR_REACT_REFRESH__")
                    || text.contains("TSRFastRefreshAnchor")
                    || text.contains("handleRouteUpdate")
                    || text.contains("tsr-split-component:"))
            {
                refresh += 1;
                continue;
            }
            let normalized: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
            out.push(normalized);
        }
        (out, refresh)
    }

    /// The one snapshot oj differs from on purpose. In
    /// `retain-exports-destructured`, `component` and `loader` are both
    /// exported by one destructured declaration, in one split group with no
    /// shared module. TanStack removes the whole export for `component`,
    /// which leaves `loader` looking unexported; its binding is gone, so the
    /// split module ends as `export { SplitLoader as loader }` with no
    /// `SplitLoader` declared. Nothing imports that module (the route module
    /// keeps both values in place), and oj exports nothing from it.
    fn known_divergence(
        group: &str,
        stem: &str,
        ident: &str,
        expected: &str,
        actual: &str,
    ) -> bool {
        group == "3-all-combined-errorComponent-separate"
            && stem == "retain-exports-destructured"
            && ident == "component---loader---notFoundComponent---pendingComponent"
            && expected.trim() == "export { SplitLoader as loader };"
            && actual.trim().is_empty()
    }

    fn same(expected: &str, actual: &str, path: &str) -> Result<(), String> {
        same_of(expected, actual, path, false)
    }

    /// [`same`] with the refresh blocks compared as statements too: both
    /// sides were made with the same ids, so their text is the same by
    /// construction.
    fn exact(expected: &str, actual: &str, path: &str) -> Result<(), String> {
        same_of(expected, actual, path, true)
    }

    fn same_of(expected: &str, actual: &str, path: &str, with_refresh: bool) -> Result<(), String> {
        let (e, er) = statements_of(expected, path, with_refresh);
        let (a, ar) = statements_of(actual, path, with_refresh);
        if e == a && er == ar {
            return Ok(());
        }
        let missing: Vec<&String> = e.iter().filter(|s| !a.contains(s)).collect();
        let extra: Vec<&String> = a.iter().filter(|s| !e.contains(s)).collect();
        Err(format!(
            "expected but missing: {missing:#?}\nextra: {extra:#?}\nrefresh blocks {er} vs {ar}\n--- expected\n{expected}\n--- actual\n{actual}"
        ))
    }

    #[test]
    fn the_splitter_matches_tanstacks_fixtures() {
        let dir = fixtures_dir();
        assert!(
            dir.join("code-splitter/test-files/react").is_dir(),
            "no router-plugin fixtures at {}",
            dir.display()
        );
        let groups: [(&str, Groupings); 3] = [
            ("1-default", default_groupings()),
            (
                "2-components-combined-loader-separate",
                vec![
                    vec![SplitNode::Loader],
                    vec![
                        SplitNode::Component,
                        SplitNode::PendingComponent,
                        SplitNode::ErrorComponent,
                        SplitNode::NotFoundComponent,
                    ],
                ],
            ),
            (
                "3-all-combined-errorComponent-separate",
                vec![
                    vec![
                        SplitNode::Loader,
                        SplitNode::Component,
                        SplitNode::PendingComponent,
                        SplitNode::NotFoundComponent,
                    ],
                    vec![SplitNode::ErrorComponent],
                ],
            ),
        ];
        let files = dir.join("code-splitter/test-files/react");
        let mut names: Vec<String> = std::fs::read_dir(&files)
            .expect("fixtures")
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        let mut failures: Vec<String> = Vec::new();
        let mut checked = 0;
        for (group_name, groupings) in &groups {
            let snapshots = dir.join("code-splitter/snapshots/react").join(group_name);
            for name in &names {
                let code = std::fs::read_to_string(files.join(name)).unwrap();
                let shared = compute_shared_bindings(&code, name, groupings);
                let expected = std::fs::read_to_string(snapshots.join(name)).unwrap();
                let actual = compile_reference(
                    &code,
                    name,
                    Reference {
                        groupings,
                        delete: &[],
                        hmr: None,
                        shared: &shared,
                        production: false,
                    },
                )
                .unwrap()
                .unwrap_or_else(|| code.clone());
                checked += 1;
                if let Err(e) = same(&expected, &actual, name) {
                    failures.push(format!("{group_name}/{name} (reference): {e}"));
                }
                let stem = name.trim_end_matches(".tsx");
                for targets in groupings {
                    let ident = split_ident(targets);
                    let snapshot = snapshots.join(format!("{stem}@{ident}.tsx"));
                    let expected = std::fs::read_to_string(&snapshot).unwrap();
                    let actual =
                        compile_virtual(&code, &format!("{name}?{ident}"), targets, &shared, false)
                            .unwrap();
                    checked += 1;
                    if let Err(e) = same(&expected, &actual, name) {
                        if known_divergence(group_name, stem, &ident, &expected, &actual) {
                            continue;
                        }
                        failures.push(format!("{group_name}/{stem}@{ident} (virtual): {e}"));
                    }
                }
                let snapshot = snapshots.join(format!("{stem}@shared.tsx"));
                if let Ok(expected) = std::fs::read_to_string(&snapshot) {
                    let actual = if shared.is_empty() {
                        String::new()
                    } else {
                        compile_shared(&code, &format!("{name}?tsr-shared=1"), &shared).unwrap()
                    };
                    checked += 1;
                    if let Err(e) = same(&expected, &actual, name) {
                        failures.push(format!("{group_name}/{stem}@shared (shared): {e}"));
                    }
                }
            }
        }
        // add-hmr: the client's refresh pieces.
        let hmr_files = dir.join("add-hmr/test-files/react");
        let hmr_snapshots = dir.join("add-hmr/snapshots/react");
        let mut hmr_names: Vec<String> = std::fs::read_dir(&hmr_files)
            .expect("hmr fixtures")
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        hmr_names.sort();
        let groupings = default_groupings();
        for name in &hmr_names {
            let code = std::fs::read_to_string(hmr_files.join(name)).unwrap();
            let stem = name.trim_end_matches(".tsx");
            for (suffix, hmr) in [("true", true), ("false", false)] {
                let expected =
                    std::fs::read_to_string(hmr_snapshots.join(format!("{stem}@{suffix}.tsx")))
                        .unwrap();
                let actual = compile_reference(
                    &code,
                    name,
                    Reference {
                        groupings: &groupings,
                        delete: &[],
                        hmr: hmr.then_some(Hmr {
                            module_id: name,
                            route_id: None,
                        }),
                        shared: &[],
                        production: false,
                    },
                )
                .unwrap()
                .unwrap_or_else(|| code.clone());
                checked += 1;
                if let Err(e) = same(&expected, &actual, name) {
                    failures.push(format!("add-hmr/{stem}@{suffix}: {e}"));
                }
            }
        }
        eprintln!("{checked} outputs checked, {} differ", failures.len());
        for f in &failures {
            eprintln!("\n==== {f}");
        }
        assert!(
            failures.is_empty(),
            "{} of {checked} outputs differ from TanStack's snapshots",
            failures.len()
        );
    }

    // ---- Parity with the installed package ----------------------------------
    //
    // The splitter runs as Start's two splitter plugins run it, the client's
    // and the server's, in a dev server and in a build, over the plugin's
    // fixture inputs, the route files of the test apps and a corpus of
    // route files in the shapes an app may write
    // (tests/installed_splitter/corpus); the installed
    // @tanstack/router-plugin runs the same jobs under node
    // (tests/installed_splitter/compile.mjs) and every output is compared
    // statement by statement, the refresh blocks included. The snapshot test
    // above never deletes the client's `ssr`, `server` and `headers` options,
    // never compiles for production and never pairs the refresh pieces with
    // a split; this one does, against the package an app installs: the
    // config package fixture's, and the one `OJ_TANSTACK_CANARY_FIXTURE`
    // names when it is set.

    /// The route files of the test apps, by their path from the repository
    /// root.
    fn app_route_files(repo: &std::path::Path) -> Vec<(String, String)> {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path
                    .extension()
                    .is_some_and(|ext| ext == "ts" || ext == "tsx")
                {
                    out.push(path);
                }
            }
        }
        let mut dirs: Vec<std::path::PathBuf> =
            std::fs::read_dir(repo.join("crates/oj/tests/golden"))
                .expect("golden apps")
                .map(|e| e.unwrap().path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("start-"))
                })
                .map(|p| p.join("app/src/routes"))
                .collect();
        dirs.push(repo.join("e2e/fixtures/start-app/src/routes"));
        let mut files = Vec::new();
        for dir in dirs {
            walk(&dir, &mut files);
        }
        files.sort();
        files
            .into_iter()
            .map(|path| {
                let id = path
                    .strip_prefix(repo)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                (id, std::fs::read_to_string(&path).unwrap())
            })
            .collect()
    }

    /// The corpus (tests/installed_splitter/corpus, its README lists the
    /// shapes), each file by `corpus/<name>`. A name holding `.throws.`
    /// marks a route file the installed package throws on, on at least one
    /// of the configurations ([`package_throws_on`]).
    fn corpus_inputs() -> Vec<(String, String)> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/installed_splitter/corpus");
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .expect("the corpus directory")
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".ts") || n.ends_with(".tsx"))
            .collect();
        names.sort();
        assert!(
            names.len() > 50,
            "the corpus holds {} route files",
            names.len()
        );
        names
            .into_iter()
            .map(|name| {
                let code = std::fs::read_to_string(dir.join(&name)).unwrap();
                (format!("corpus/{name}"), code)
            })
            .collect()
    }

    /// Whether the corpus marks `id` as a route file the package throws on:
    /// a shape its compile rejects (a class as the component, a member
    /// expression, `satisfies`, a `!`, a call holding JSX it reparses
    /// without JSX, a destructured parameter with a default its dead code
    /// elimination does not know) or a module it cannot parse; oj compiles
    /// these, or leaves the module alone, and [`sound_without_the_package`]
    /// says what its output must hold.
    fn package_throws_on(id: &str) -> bool {
        id.starts_with("corpus/") && id.contains(".throws.")
    }

    /// The names a module exports (`default` for a default export), as a
    /// bundler sees them; the type-only exports left out. None when the
    /// module does not parse.
    fn exported_names(code: &str, path: &str) -> Option<Vec<String>> {
        let allocator = Allocator::default();
        let program = parse(&allocator, code, path)?;
        let mut out = Vec::new();
        for stmt in &program.body {
            match stmt {
                Statement::ExportDefaultDeclaration(_) => out.push("default".to_string()),
                Statement::ExportDeclaration(e) => match &e.declaration {
                    Declaration::VariableDeclaration(v) => {
                        for d in &v.declarations {
                            for id in d.id.get_binding_identifiers() {
                                out.push(id.name.to_string());
                            }
                        }
                    }
                    Declaration::FunctionDeclaration(f) => {
                        if let Some(id) = &f.id {
                            out.push(id.name.to_string());
                        }
                    }
                    Declaration::ClassDeclaration(c) => {
                        if let Some(id) = &c.id {
                            out.push(id.name.to_string());
                        }
                    }
                    _ => {}
                },
                Statement::ExportNamedDeclaration(e) if e.export_kind.is_value() => {
                    for s in &e.specifiers {
                        if s.export_kind.is_value() {
                            out.push(s.exported.name().to_string());
                        }
                    }
                }
                _ => {}
            }
        }
        out.sort();
        out.dedup();
        Some(out)
    }

    /// What oj's compile of a route file the package throws on must hold,
    /// for a bundler to take its modules: the reference module parses and
    /// exports what the route file exports, each split module and the
    /// shared module parse. A module oj leaves alone is the unsplit shape,
    /// every export kept, which is sound on its own (a route file that does
    /// not parse is one; the bundler reports it where it is).
    fn sound_without_the_package(
        code: &str,
        id: &str,
        module: Module<'_>,
        groupings: &Groupings,
    ) -> Result<(), String> {
        let Some(reference) = split_module(code, id, module)? else {
            return Ok(());
        };
        let before = exported_names(code, id).ok_or("the route file does not parse")?;
        let after = exported_names(&reference, id)
            .ok_or_else(|| format!("oj's reference module does not parse:\n{reference}"))?;
        let dropped: Vec<&String> = before.iter().filter(|n| !after.contains(n)).collect();
        if !dropped.is_empty() {
            return Err(format!(
                "oj's reference module lost the exports {dropped:?}:\n{reference}"
            ));
        }
        for group in groupings {
            let split = format!("{id}?{SPLIT_QUERY}={}", split_ident(group));
            if let Some(out) = split_module(code, &split, module)? {
                exported_names(&out, id)
                    .ok_or_else(|| format!("oj's split module {split} does not parse:\n{out}"))?;
            }
        }
        if let Some(out) = split_module(code, &shared_id(id), module)? {
            exported_names(&out, id)
                .ok_or_else(|| format!("oj's shared module does not parse:\n{out}"))?;
        }
        Ok(())
    }

    /// The statements of `expected` that `actual` lacks, and the other way
    /// round, the refresh blocks among them: what a listed divergence has
    /// to be made of.
    fn statement_diff(expected: &str, actual: &str, path: &str) -> (Vec<String>, Vec<String>) {
        let (e, _) = statements_of(expected, path, true);
        let (a, _) = statements_of(actual, path, true);
        let missing = e.iter().filter(|s| !a.contains(s)).cloned().collect();
        let extra = a.iter().filter(|s| !e.contains(s)).cloned().collect();
        (missing, extra)
    }

    /// The corpus outputs oj differs from the package on, on purpose, each
    /// accepted for the difference it is and no other. `output` is
    /// `reference`, a split module's ident, or `shared`.
    fn corpus_divergence(
        stem: &str,
        output: &str,
        expected: &str,
        actual: &str,
        path: &str,
    ) -> bool {
        let (missing, extra) = statement_diff(expected, actual, path);
        match stem {
            // The plugin splits every `createFileRoute` call in the file,
            // and its split module exports the last call's component under
            // the first's name; oj takes the first call alone, the second
            // stays as written.
            "corpus/two_route_calls" => {
                output != "shared"
                    && missing.iter().chain(&extra).all(|s| {
                        s.contains("Other")
                            || s.contains("TSRSplitComponent2")
                            || s.contains("<div>y</div>")
                            || s.contains("<div>x</div>")
                    })
            }
            // A `declare function` the plugin keeps in the route and split
            // modules and oj drops: a declaration without a value, gone
            // after type stripping either way.
            "corpus/declare_statements_shared" => {
                extra.is_empty()
                    && !missing.is_empty()
                    && missing.iter().all(|s| s.starts_with("declare function "))
            }
            // A top-level assignment to a binding a split module keeps
            // (`a = 2`): the plugin's
            // `stripUnreferencedTopLevelExpressionStatements` drops it, oj
            // keeps the value the component reads.
            "corpus/assigned_bindings" => {
                output != "reference"
                    && missing.is_empty()
                    && !extra.is_empty()
                    && extra.iter().all(|s| {
                        s.contains(" = ")
                            && !s.starts_with("const ")
                            && !s.starts_with("let ")
                            && !s.starts_with("var ")
                            && !s.starts_with("export ")
                    })
            }
            // A namespace body the plugin's dead code elimination empties
            // (`namespace X {}`) in a split module, oj keeps.
            "corpus/export_star_and_namespace" | "corpus/enum_and_namespace_shared" => {
                output != "reference"
                    && missing.len() == extra.len()
                    && missing.iter().zip(&extra).all(|(m, e)| {
                        m.ends_with("{}") && e.starts_with(m.trim_end_matches("{}").trim_end())
                    })
            }
            _ => false,
        }
    }

    /// The `@tanstack/router-plugin` line oj's splitter follows, as
    /// `oj_server::plugins::NATIVE_ROUTE_SPLIT_MINORS` and
    /// `NATIVE_ROUTE_SPLIT_FIRST_PATCH` (crates/oj_server/src/plugins/
    /// route_split_gate.rs) declare it: this crate cannot see them, so the
    /// bounds are copied here, and crates/oj/tests/start_splitter_gate.rs
    /// holds the copy to the gate. A canary outside the line is reported,
    /// not failed: oj hands such an app's routes to the package's splitter.
    const SPLIT_GATE_MINORS: std::ops::RangeInclusive<u64> = 168..=168;
    const SPLIT_GATE_FIRST_PATCH: u64 = 24;

    /// `native_route_split_version` in oj_server, over the copied bounds.
    fn inside_split_gate(version: &str) -> bool {
        let mut parts = version.split(['.', '-']).map(|p| p.parse::<u64>().ok());
        match (
            parts.next().flatten(),
            parts.next().flatten(),
            parts.next().flatten(),
        ) {
            (Some(1), Some(minor), Some(patch)) => {
                SPLIT_GATE_MINORS.contains(&minor)
                    && (minor != *SPLIT_GATE_MINORS.start() || patch >= SPLIT_GATE_FIRST_PATCH)
            }
            _ => false,
        }
    }

    /// `OJ_TANSTACK_CANARY_FIXTURE`: an installed Start app (a copy of
    /// e2e/fixtures/start-app on the latest TanStack packages) the parity
    /// runs over beside the pinned fixture, for a job that watches the
    /// latest release. None when unset; set to no such install, a failure.
    fn canary_fixture() -> Option<std::path::PathBuf> {
        let dir = std::path::PathBuf::from(std::env::var_os("OJ_TANSTACK_CANARY_FIXTURE")?);
        assert!(
            dir.is_absolute()
                && dir
                    .join("node_modules/@tanstack/react-start/package.json")
                    .is_file(),
            "OJ_TANSTACK_CANARY_FIXTURE={} is not an installed Start app",
            dir.display()
        );
        Some(dir.canonicalize().unwrap())
    }

    /// The splitter the Start app at `root` installs, run over `inputs`
    /// beside oj's: the differences, after one line summing the run up
    /// (`canary: ...` for the canary fixture). A canary whose router-plugin
    /// the gate does not admit has its differences printed and none
    /// returned: oj does not follow that splitter.
    fn installed_package_parity(
        root: &std::path::Path,
        canary: bool,
        inputs: &[(String, String)],
    ) -> Vec<String> {
        let groups: [(&str, Groupings); 3] = [
            ("1-default", default_groupings()),
            (
                "2-components-combined-loader-separate",
                vec![
                    vec![SplitNode::Loader],
                    vec![
                        SplitNode::Component,
                        SplitNode::PendingComponent,
                        SplitNode::ErrorComponent,
                        SplitNode::NotFoundComponent,
                    ],
                ],
            ),
            (
                "3-all-combined-errorComponent-separate",
                vec![
                    vec![
                        SplitNode::Loader,
                        SplitNode::Component,
                        SplitNode::PendingComponent,
                        SplitNode::NotFoundComponent,
                    ],
                    vec![SplitNode::ErrorComponent],
                ],
            ),
        ];
        // Start's splitter plugins: the client's deletes the server-only
        // options and adds the refresh pieces in dev, the server's splits
        // alone; a build writes no warning into the code.
        let configs: [(&str, Side, bool); 4] = [
            ("client-dev", Side::Client, true),
            ("client-build", Side::Client, false),
            ("server-dev", Side::Server, true),
            ("server-build", Side::Server, false),
        ];

        struct Job<'a> {
            config: usize,
            group: usize,
            input: &'a (String, String),
        }
        let mut jobs: Vec<Job> = Vec::new();
        let mut json: Vec<serde_json::Value> = Vec::new();
        for (c, (_, side, dev)) in configs.iter().enumerate() {
            for (g, (_, groupings)) in groups.iter().enumerate() {
                for input in inputs {
                    let (id, code) = input;
                    // The generator's id of the route, as Start's plugin hands
                    // it to the compile (`/__root` for the root route).
                    let route_id = route_id_of(code, id).map(|r| {
                        if r == "__root__" {
                            "/__root".to_string()
                        } else {
                            r
                        }
                    });
                    let delete: &[&str] = match side {
                        Side::Client => crate::route_options::CLIENT_DELETED_ROUTE_OPTIONS,
                        Side::Server => &[],
                    };
                    json.push(serde_json::json!({
                        "code": code,
                        "id": id,
                        "routeId": route_id,
                        "groupings": groupings
                            .iter()
                            .map(|group| group.iter().map(|n| n.key()).collect::<Vec<_>>())
                            .collect::<Vec<_>>(),
                        "deleteNodes": delete,
                        "addHmr": *side == Side::Client && *dev,
                        "production": !dev,
                    }));
                    jobs.push(Job {
                        config: c,
                        group: g,
                        input,
                    });
                }
            }
        }

        let driver = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/installed_splitter/compile.mjs");
        let mut child = std::process::Command::new("node")
            .arg(&driver)
            .arg(root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("node");
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().unwrap();
            stdin
                .write_all(serde_json::to_string(&json).unwrap().as_bytes())
                .unwrap();
        }
        let out = child.wait_with_output().expect("node output");
        assert!(
            out.status.success(),
            "{} failed on {}: {}",
            driver.display(),
            root.display(),
            out.status
        );
        let output: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("the driver's JSON");
        let versions = &output["versions"];
        let installed = |name: &str| versions[name].as_str().unwrap_or("?").to_string();
        let results = output["results"].as_array().expect("the driver's results");
        assert_eq!(results.len(), jobs.len());

        let mut failures: Vec<String> = Vec::new();
        let mut checked = 0;
        let mut divergences = 0;
        let mut compiled_alone = 0;
        let mut threw: HashSet<&str> = HashSet::new();
        for (job, result) in jobs.iter().zip(results) {
            let (config_name, side, dev) = configs[job.config];
            let (group_name, groupings) = &groups[job.group];
            let (id, code) = job.input;
            let label = format!("{config_name}/{group_name}/{id}");
            let module = Module {
                side,
                dev,
                is_route: true,
                groupings: Some(groupings),
            };
            let stem = id.rsplit_once('.').map_or(id.as_str(), |(stem, _)| stem);
            let reference = split_module(code, id, module);
            if let Some(error) = result.get("error").and_then(|e| e.as_str()) {
                checked += 1;
                match reference {
                    Err(_) => {}
                    Ok(_) if package_throws_on(id) => {
                        threw.insert(id);
                        compiled_alone += 1;
                        if let Err(e) = sound_without_the_package(code, id, module, groupings) {
                            failures.push(format!(
                                "{label}: the package throws ({error}), \
                                 oj's output is unsound: {e}"
                            ));
                        }
                    }
                    Ok(_) => failures.push(format!(
                        "{label} (reference): the package throws, oj compiles\n\
                         --- package\n{error}"
                    )),
                }
                continue;
            }
            let reference = match reference {
                Ok(r) => r,
                Err(e) => {
                    checked += 1;
                    failures.push(format!(
                        "{label} (reference): oj fails, the package compiles\n--- oj\n{e}"
                    ));
                    continue;
                }
            };
            let expected = result["reference"].as_str();
            checked += 1;
            match (expected, &reference) {
                (None, None) => {}
                (Some(expected), Some(actual)) => {
                    if let Err(e) = exact(expected, actual, id) {
                        if corpus_divergence(stem, "reference", expected, actual, id) {
                            divergences += 1;
                        } else {
                            failures.push(format!("{label} (reference): {e}"));
                        }
                    }
                }
                (None, Some(actual)) => failures.push(format!(
                    "{label} (reference): the package leaves the module alone, oj changes it\n\
                     --- oj\n{actual}"
                )),
                (Some(expected), None) => failures.push(format!(
                    "{label} (reference): oj leaves the module alone, the package changes it\n\
                     --- package\n{expected}"
                )),
            }
            for (ident, expected) in result["virtual"].as_object().unwrap() {
                let expected = expected.as_str().unwrap();
                let split = format!("{id}?{SPLIT_QUERY}={ident}");
                let actual = split_module(code, &split, module)
                    .unwrap()
                    .unwrap_or_default();
                checked += 1;
                if let Err(e) = exact(expected, &actual, id) {
                    if known_divergence(group_name, stem, ident, expected, &actual)
                        || corpus_divergence(stem, ident, expected, &actual, id)
                    {
                        divergences += 1;
                        continue;
                    }
                    failures.push(format!("{label}?{SPLIT_QUERY}={ident} (virtual): {e}"));
                }
            }
            let expected = result["shared"].as_str();
            let actual = split_module(code, &shared_id(id), module).unwrap();
            checked += 1;
            match (expected, actual) {
                (None, None) => {}
                (Some(expected), Some(actual)) => {
                    if let Err(e) = exact(expected, &actual, id) {
                        if corpus_divergence(stem, "shared", expected, &actual, id) {
                            divergences += 1;
                        } else {
                            failures.push(format!("{label}?{SHARED_QUERY}=1 (shared): {e}"));
                        }
                    }
                }
                (None, Some(actual)) => failures.push(format!(
                    "{label}?{SHARED_QUERY}=1 (shared): the package shares nothing, oj does\n\
                     --- oj\n{actual}"
                )),
                (Some(expected), None) => failures.push(format!(
                    "{label}?{SHARED_QUERY}=1 (shared): oj shares nothing, the package does\n\
                     --- package\n{expected}"
                )),
            }
        }
        // A `.throws.` mark the package no longer earns is stale: the input
        // is one to compare.
        for (id, _) in inputs {
            if package_throws_on(id) && !threw.contains(id.as_str()) {
                failures.push(format!(
                    "{id}: marked as a route file the package throws on, but the package \
                     compiled it under every configuration"
                ));
            }
        }
        let summary = format!(
            "@tanstack/router-plugin {} (react-start {}, start-plugin-core {}): {checked} outputs \
             over {} inputs, {} differ, {divergences} listed divergences, {compiled_alone} \
             compiles where the package throws",
            installed("@tanstack/router-plugin"),
            installed("@tanstack/react-start"),
            installed("@tanstack/start-plugin-core"),
            inputs.len(),
            failures.len()
        );
        let followed = !canary || inside_split_gate(&installed("@tanstack/router-plugin"));
        if canary {
            let gate = format!(
                "the gate (1.{}.{SPLIT_GATE_FIRST_PATCH} through 1.{})",
                SPLIT_GATE_MINORS.start(),
                SPLIT_GATE_MINORS.end()
            );
            let verdict = if !followed {
                format!(
                    "outside {gate}: not followed; {} of {checked} differ",
                    failures.len()
                )
            } else if failures.is_empty() {
                format!("inside {gate}: same")
            } else {
                format!("inside {gate}: differs")
            };
            eprintln!("canary: {summary}: {verdict}");
        } else {
            eprintln!("{summary}");
        }
        for f in &failures {
            eprintln!("\n==== {f}");
        }
        if followed {
            failures
        } else {
            Vec::new()
        }
    }

    #[test]
    fn the_splitter_matches_the_installed_package() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let repo = repo.canonicalize().unwrap_or(repo);
        let required = std::env::var_os("OJ_REQUIRE_FIXTURES").is_some();
        let pinned = repo.join("e2e/fixtures/start-config-package");
        let installed = pinned.join("node_modules/@tanstack/router-plugin/package.json");
        let node = std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !installed.is_file() || !node {
            let why = if node {
                format!("no install at {}", installed.display())
            } else {
                "no node on PATH".to_string()
            };
            assert!(
                !required,
                "the installed splitter parity test cannot run: {why}"
            );
            eprintln!("skipped: {why} (npm ci --prefix e2e/fixtures/start-config-package)");
            return;
        }

        // The inputs: the plugin's fixtures by their file name, the apps'
        // route files by their path, the corpus by `corpus/<name>`.
        let fixtures = fixtures_dir().join("code-splitter/test-files/react");
        let mut inputs: Vec<(String, String)> = Vec::new();
        let mut names: Vec<String> = std::fs::read_dir(&fixtures)
            .expect("fixtures")
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for name in &names {
            inputs.push((
                name.clone(),
                std::fs::read_to_string(fixtures.join(name)).unwrap(),
            ));
        }
        let fixture_count = inputs.len();
        inputs.extend(app_route_files(&repo));
        assert!(
            inputs.len() > fixture_count,
            "no app route files under {}",
            repo.display()
        );
        inputs.extend(corpus_inputs());

        let mut failures = installed_package_parity(&pinned, false, &inputs);
        let pinned_failures = failures.len();
        if let Some(canary) = canary_fixture() {
            failures.extend(installed_package_parity(&canary, true, &inputs));
        }
        assert!(
            failures.is_empty(),
            "{pinned_failures} outputs differ from the installed @tanstack/router-plugin, {} \
             from the canary's",
            failures.len() - pinned_failures
        );
    }
}

#[cfg(test)]
#[path = "route_split/ported_tests.rs"]
mod ported_tests;
