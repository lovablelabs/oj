// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! TanStack's dead-code pass, `deadCodeElimination(ast, refIdents)` from
//! babel-dead-code-elimination, which Start's compiler and the router's code
//! splitter run after their edits with `findReferencedIdentifiers` of the
//! module before them as candidates. Ported rule for rule:
//!
//! - candidates: the declared names (import specifiers, declarators,
//!   destructured names, function declarations, at every scope) that were
//!   read before the edit (an exported declaration counts: Babel's scope
//!   references it from its export), minus the module bindings already
//!   removable then;
//! - `findRemovableBindings`, over the module's bindings only: a reference
//!   inside another binding's node is an edge from it, one anywhere else (an
//!   export included) keeps it, as do a reassignment or a loop iterator; what
//!   nothing kept reaches is removable (a self-recursive helper, helpers that
//!   only call each other);
//! - `shouldBeRemoved`, for a candidate: removable, or not read, never
//!   reassigned (redeclared counts), not a `for…of`/`for…in` iterator, and
//!   Babel's rest rule in an object pattern; a function declaration's name is
//!   looked up from inside the function, as Babel's scope does;
//! - removal: import specifiers (an import left with none goes), declarators
//!   (a `for` head's included), dead names in patterns, function
//!   declarations; any pattern left empty in a declarator goes, as Babel's
//!   pattern visitors remove it; classes stay; repeated until nothing goes.
//!
//! Edits only delete and keep the module's line count. A removed statement
//! leaves nothing where the statements around it stay apart without it, and
//! `;` where an expression would continue into the next (`foo()` and
//! `[1].forEach()` must not meet); Babel's printer writes the semicolons
//! itself, oj splices the text as written. A nested binding is known
//! by its offset, carried through each pass's edits; a module one by name,
//! as Babel's program scope holds one binding per name.

use std::collections::{HashMap, HashSet};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingIdentifier, BindingPattern, ImportDeclarationSpecifier, Program, VariableDeclaration,
};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, Semantic, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::symbol::SymbolId;

/// What a caller's edit did to the code, so a candidate found before it is
/// found again after it: each step's replacements, with the stretches of the
/// old code a replacement carries over (Babel's candidates are the nodes
/// themselves, which an edit moves without changing).
#[derive(Default, Debug)]
pub(crate) struct EditMap {
    steps: Vec<Vec<Replaced>>,
}

/// A stretch of the old code a replacement carries over: `(old start, old
/// end, offset in the replacement)`.
pub(crate) type Moved = (usize, usize, usize);

/// One replacement: `start..end` of the old code became `len` bytes, which
/// hold the `moved` stretches.
#[derive(Debug, Clone)]
pub(crate) struct Replaced {
    pub start: usize,
    pub end: usize,
    pub len: usize,
    pub moved: Vec<Moved>,
}

impl EditMap {
    /// A step's replacements (disjoint), applied to the previous step's code.
    pub(crate) fn push(&mut self, mut step: Vec<Replaced>) {
        step.sort_by_key(|r| r.start);
        self.steps.push(step);
    }

    /// `at` in the code before every step, in the code after them; None when
    /// a replacement dropped it.
    pub(crate) fn map(&self, at: u32) -> Option<u32> {
        let mut at = at as usize;
        for step in &self.steps {
            let mut shift: isize = 0;
            let mut inside = None;
            for r in step {
                if r.end <= at {
                    shift += r.len as isize - (r.end - r.start) as isize;
                    continue;
                }
                if r.start <= at {
                    let new_start = (r.start as isize + shift) as usize;
                    let &(from, _, offset) =
                        r.moved.iter().find(|(s, e, _)| *s <= at && at < *e)?;
                    inside = Some(new_start + offset + (at - from));
                }
                break;
            }
            at = inside.unwrap_or((at as isize + shift) as usize);
        }
        Some(at as u32)
    }
}

/// `after` (what `map` made of `before`) with what only the edit's removed
/// code used gone, the candidates being the bindings `before` read.
pub(crate) fn drop_dead_bindings(before: &str, after: String, path: &str, map: &EditMap) -> String {
    let Some(start) = Analysis::of(before, path, |a| a.start_candidates()) else {
        return after;
    };
    drop_from(start, after, path, map)
}

/// [`drop_dead_bindings`] for a caller holding the parse of `before`: its
/// program and scoping stand in for the pass's own.
pub(crate) fn drop_dead_bindings_in<'a>(
    before: &str,
    program: &Program<'a>,
    semantic: &Semantic<'a>,
    after: String,
    path: &str,
    map: &EditMap,
) -> String {
    let start = Analysis::new(before, program, semantic).start_candidates();
    drop_from(start, after, path, map)
}

/// The passes over `after`, from the candidates `before` had.
fn drop_from(
    start: (HashSet<String>, Vec<(String, u32)>),
    mut after: String,
    path: &str,
    map: &EditMap,
) -> String {
    // No early exit without candidates: Babel's empty-pattern visitors run
    // regardless.
    let (module, nested_keys) = start;
    let mapped: Vec<(String, u32)> = nested_keys
        .into_iter()
        .filter_map(|(name, at)| map.map(at).map(|to| (name, to)))
        .collect();
    let Some(mut nested) = Analysis::of(&after, path, |a| a.nested_at(&mapped)) else {
        return after;
    };
    if let Some((out, edits)) = strip_type_exports(&after, path) {
        nested = remap(&nested, &edits);
        after = out;
    }
    while let Some((out, edits)) = drop_pass(&after, path, &module, &nested) {
        nested = remap(&nested, &edits);
        after = out;
    }
    after
}

fn source_type(path: &str) -> SourceType {
    SourceType::from_path(path.split('?').next().unwrap_or(path))
        .unwrap_or_else(|_| SourceType::tsx())
}

/// A declared name.
struct Decl {
    name: String,
    /// The binding identifier's start: a nested declaration's key.
    at: u32,
    symbol: SymbolId,
    /// Babel's `binding.path.node`: the import specifier, the declarator,
    /// the function or the class.
    container: Span,
    /// Declared in the module scope.
    module: bool,
    /// Inside an export declaration (at any depth: a namespace's included).
    exported: bool,
    /// A `for…of` / `for…in` head's (`isLoopIteratorBinding`).
    loop_iter: bool,
    is_class: bool,
}

/// One parse of a module: its declarations, references and the module
/// bindings `findRemovableBindings` finds removable.
struct Analysis<'s, 'a> {
    code: &'s str,
    scoping: &'s Scoping,
    decls: Vec<Decl>,
    reads: HashMap<SymbolId, Vec<Span>>,
    written: HashSet<SymbolId>,
    removable: HashSet<SymbolId>,
    by_at: HashMap<u32, usize>,
    type_refs: HashSet<oxc_syntax::reference::ReferenceId>,
    program: &'s Program<'a>,
}

impl<'s, 'a> Analysis<'s, 'a> {
    /// `f` over the analysis of `code`, or None when it does not parse.
    fn of<T>(code: &str, path: &str, f: impl FnOnce(&Analysis) -> T) -> Option<T> {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, code, source_type(path)).parse();
        if parsed.fatal_error {
            return None;
        }
        let semantic = SemanticBuilder::new().build(&parsed.program).semantic;
        let analysis = Analysis::new(code, &parsed.program, &semantic);
        Some(f(&analysis))
    }

    fn new(code: &'s str, program: &'s Program<'a>, semantic: &'s Semantic<'a>) -> Self {
        let scoping = semantic.scoping();
        let root = scoping.root_scope_id();
        let (spans, type_refs) = reference_spans(program);
        let mut collect = Collect {
            scoping,
            root,
            exported: 0,
            heads: HashSet::new(),
            out: Vec::new(),
        };
        collect.visit_program(program);
        let decls = collect.out;

        let mut reads: HashMap<SymbolId, Vec<Span>> = HashMap::new();
        let mut written = HashSet::new();
        let mut seen = HashSet::new();
        for d in &decls {
            if !seen.insert(d.symbol) {
                continue;
            }
            // A redeclaration is a constant violation in Babel's scope.
            if !scoping.symbol_redeclarations(d.symbol).is_empty() {
                written.insert(d.symbol);
            }
            for &rid in scoping.get_resolved_reference_ids(d.symbol) {
                let reference = scoping.get_reference(rid);
                if reference.is_write() {
                    written.insert(d.symbol);
                }
                // Babel's scope counts value references, and a type
                // reference outside a type annotation (see
                // `reference_spans`), not a type annotation's. A plain
                // write (`cached = 1`) is a constant violation, no
                // reference.
                if reference.is_read() || (type_refs.contains(&rid) && !reference.is_write()) {
                    // An export specifier's local has no identifier node: it
                    // sits outside every binding and keeps it.
                    let span = spans
                        .get(&rid)
                        .copied()
                        .unwrap_or(Span::new(u32::MAX, u32::MAX));
                    reads.entry(d.symbol).or_default().push(span);
                }
            }
        }
        let by_at = decls.iter().enumerate().map(|(i, d)| (d.at, i)).collect();
        let mut analysis = Analysis {
            code,
            scoping,
            by_at,
            type_refs,
            decls,
            reads,
            written,
            removable: HashSet::new(),
            program,
        };
        analysis.removable = analysis.find_removable();
        analysis
    }

    /// Babel's `binding.referenced`, for any binding (a parameter too).
    fn read(&self, symbol: SymbolId) -> bool {
        match self.reads.get(&symbol) {
            Some(r) => !r.is_empty(),
            None => self
                .scoping
                .get_resolved_reference_ids(symbol)
                .iter()
                .any(|&rid| {
                    let r = self.scoping.get_reference(rid);
                    r.is_read() || (self.type_refs.contains(&rid) && !r.is_write())
                }),
        }
    }

    /// Babel's `constantViolations` are not empty.
    fn reassigned(&self, symbol: SymbolId) -> bool {
        self.written.contains(&symbol)
            || (!self.reads.contains_key(&symbol)
                && (!self.scoping.symbol_redeclarations(symbol).is_empty()
                    || self
                        .scoping
                        .get_resolved_reference_ids(symbol)
                        .iter()
                        .any(|&rid| self.scoping.get_reference(rid).is_write())))
    }

    /// `findRemovableBindings` over the module's bindings, as Babel writes
    /// it: a reference inside another binding's node is an edge from that
    /// binding; one outside every binding node (an export's included), a
    /// reassignment or a loop iterator excludes the binding, and exclusion
    /// spreads to what an excluded binding references. Of the rest, a
    /// binding that references itself alone, or a strongly connected group
    /// nothing outside it references, is removable.
    fn find_removable(&self) -> HashSet<SymbolId> {
        let mut symbols: Vec<SymbolId> = Vec::new();
        let mut index: HashMap<SymbolId, usize> = HashMap::new();
        let mut excluded: Vec<bool> = Vec::new();
        for d in self.decls.iter().filter(|d| d.module) {
            if let Some(&i) = index.get(&d.symbol) {
                excluded[i] |= d.exported || d.loop_iter;
                continue;
            }
            index.insert(d.symbol, symbols.len());
            symbols.push(d.symbol);
            excluded.push(d.exported || d.loop_iter || self.written.contains(&d.symbol));
        }
        let n = symbols.len();
        // Module binding nodes never nest (an import specifier, a
        // module-scope declarator, a top-level function or class), so the
        // one holding a reference is found by its start. Babel maps a node to
        // one binding, the last declared in it (a destructuring declarator's).
        let mut containers: Vec<(Span, usize)> = Vec::new();
        let mut module: Vec<&Decl> = self.decls.iter().filter(|d| d.module).collect();
        module.sort_by_key(|d| (d.container.start, d.container.end, d.at));
        for d in module {
            let i = index[&d.symbol];
            match containers.last_mut() {
                Some((span, holder)) if *span == d.container => *holder = i,
                _ => containers.push((d.container, i)),
            }
        }
        let holder = |span: Span| -> Option<usize> {
            let k = containers.partition_point(|(c, _)| c.start <= span.start);
            let (c, i) = containers.get(k.checked_sub(1)?)?;
            (span.end <= c.end).then_some(*i)
        };
        let mut refs: Vec<Vec<usize>> = vec![Vec::new(); n];
        for i in 0..n {
            if excluded[i] {
                continue;
            }
            for &span in self
                .reads
                .get(&symbols[i])
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                match holder(span) {
                    Some(c) => {
                        if !refs[c].contains(&i) {
                            refs[c].push(i);
                        }
                    }
                    None => {
                        excluded[i] = true;
                        break;
                    }
                }
            }
        }
        let mut queue: Vec<usize> = (0..n).filter(|&i| excluded[i]).collect();
        while let Some(c) = queue.pop() {
            let targets = std::mem::take(&mut refs[c]);
            for &t in &targets {
                if !excluded[t] {
                    excluded[t] = true;
                    queue.push(t);
                }
            }
            refs[c] = targets;
        }
        let scc = strongly_connected(n, &refs, &excluded);
        let mut has_incoming = vec![false; scc.count];
        let mut size = vec![0usize; scc.count];
        for src in (0..n).filter(|&i| !excluded[i]) {
            size[scc.id[src]] += 1;
            for &dst in &refs[src] {
                if !excluded[dst] && scc.id[src] != scc.id[dst] {
                    has_incoming[scc.id[dst]] = true;
                }
            }
        }
        (0..n)
            .filter(|&i| !excluded[i])
            .filter(|&i| {
                let c = scc.id[i];
                if size[c] == 1 {
                    refs[i].contains(&i)
                } else {
                    !has_incoming[c]
                }
            })
            .map(|i| symbols[i])
            .collect()
    }

    /// The candidates: module names, and nested `(name, offset)`.
    fn start_candidates(&self) -> (HashSet<String>, Vec<(String, u32)>) {
        let mut module = HashSet::new();
        let mut nested = Vec::new();
        for d in &self.decls {
            // Babel's scope references an exported declaration from its
            // export (its collector's `ExportDeclaration`), so one is a
            // candidate: made local by the edit, as Start's provider compile
            // makes a module's exports, it goes when nothing reads it.
            if !(self.read(d.symbol) || d.exported) || self.removable.contains(&d.symbol) {
                continue;
            }
            if d.module {
                module.insert(d.name.clone());
            } else {
                nested.push((d.name.clone(), d.at));
            }
        }
        (module, nested)
    }

    /// The nested declarations at `offsets` that bind `name`.
    fn nested_at(&self, mapped: &[(String, u32)]) -> HashSet<u32> {
        mapped
            .iter()
            .filter(|(name, at)| {
                self.decl_at(*at)
                    .is_some_and(|d| !d.module && d.name == *name)
            })
            .map(|(_, at)| *at)
            .collect()
    }

    fn decl_at(&self, at: u32) -> Option<&Decl> {
        self.by_at.get(&at).map(|&i| &self.decls[i])
    }
}

struct Scc {
    id: Vec<usize>,
    count: usize,
}

/// Tarjan's strongly connected components over the nodes not `excluded`,
/// iteratively (a long chain of helpers must not overflow the stack).
fn strongly_connected(n: usize, edges: &[Vec<usize>], excluded: &[bool]) -> Scc {
    const UNSEEN: usize = usize::MAX;
    let mut index = vec![UNSEEN; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut id = vec![UNSEEN; n];
    let mut count = 0;
    let mut next = 0;
    for root in 0..n {
        if excluded[root] || index[root] != UNSEEN {
            continue;
        }
        // (node, how far through its edges)
        let mut work: Vec<(usize, usize)> = vec![(root, 0)];
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on_stack[root] = true;
        while let Some(top) = work.last_mut() {
            let v = top.0;
            if top.1 < edges[v].len() {
                let w = edges[v][top.1];
                top.1 += 1;
                if excluded[w] {
                    continue;
                }
                if index[w] == UNSEEN {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    work.push((w, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            work.pop();
            if let Some(&(parent, _)) = work.last() {
                low[parent] = low[parent].min(low[v]);
            }
            if low[v] == index[v] {
                while let Some(w) = stack.pop() {
                    on_stack[w] = false;
                    id[w] = count;
                    if w == v {
                        break;
                    }
                }
                count += 1;
            }
        }
    }
    Scc { id, count }
}

/// Every declared name, at every depth.
struct Collect<'s> {
    scoping: &'s Scoping,
    root: oxc_syntax::scope::ScopeId,
    /// Depth inside export declarations.
    exported: usize,
    /// `for…of` / `for…in` heads, by start.
    heads: HashSet<u32>,
    out: Vec<Decl>,
}

impl Collect<'_> {
    fn push(&mut self, id: &BindingIdentifier, container: Span, loop_iter: bool, is_class: bool) {
        let Some(symbol) = id.symbol_id.get() else {
            return;
        };
        self.out.push(Decl {
            name: id.name.to_string(),
            at: id.span.start,
            symbol,
            container,
            module: self.scoping.symbol_scope_id(symbol) == self.root,
            exported: self.exported > 0,
            loop_iter,
            is_class,
        });
    }
}

impl<'a> Visit<'a> for Collect<'_> {
    fn visit_import_declaration(&mut self, it: &oxc_ast::ast::ImportDeclaration<'a>) {
        if !it.import_kind.is_type() {
            for s in it.specifiers.iter().flatten() {
                self.push(s.local(), s.span(), false, false);
            }
        }
    }
    fn visit_export_declaration(&mut self, it: &oxc_ast::ast::ExportDeclaration<'a>) {
        self.exported += 1;
        walk::walk_export_declaration(self, it);
        self.exported -= 1;
    }
    fn visit_export_default_declaration(
        &mut self,
        it: &oxc_ast::ast::ExportDefaultDeclaration<'a>,
    ) {
        self.exported += 1;
        walk::walk_export_default_declaration(self, it);
        self.exported -= 1;
    }
    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        let loop_iter = self.heads.contains(&it.span.start);
        for d in &it.declarations {
            for id in pattern_names(&d.id) {
                self.push(id, d.span, loop_iter, false);
            }
        }
        // Inside a declarator's initializer a function or class is not
        // exported by the declaration around it.
        let exported = std::mem::take(&mut self.exported);
        walk::walk_variable_declaration(self, it);
        self.exported = exported;
    }
    fn visit_function(
        &mut self,
        it: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        if it.is_declaration() {
            if let Some(id) = &it.id {
                self.push(id, it.span, false, false);
            }
        }
        let exported = std::mem::take(&mut self.exported);
        walk::walk_function(self, it, flags);
        self.exported = exported;
    }
    fn visit_class(&mut self, it: &oxc_ast::ast::Class<'a>) {
        if it.is_declaration() {
            if let Some(id) = &it.id {
                self.push(id, it.span, false, true);
            }
        }
        let exported = std::mem::take(&mut self.exported);
        walk::walk_class(self, it);
        self.exported = exported;
    }
    fn visit_for_of_statement(&mut self, it: &oxc_ast::ast::ForOfStatement<'a>) {
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(v) = &it.left {
            self.heads.insert(v.span.start);
        }
        walk::walk_for_of_statement(self, it);
    }
    fn visit_for_in_statement(&mut self, it: &oxc_ast::ast::ForInStatement<'a>) {
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(v) = &it.left {
            self.heads.insert(v.span.start);
        }
        walk::walk_for_in_statement(self, it);
    }
    // A namespace's body has its own exports: what it does not export is not
    // exported by `export namespace N`.
    fn visit_ts_module_block(&mut self, it: &oxc_ast::ast::TSModuleBlock<'a>) {
        let exported = std::mem::take(&mut self.exported);
        walk::walk_ts_module_block(self, it);
        self.exported = exported;
    }
}

/// Every identifier reference's span, by reference id, and the ones in a
/// type position that Babel's scope counts as a reference (oxc resolves
/// them as type references, not reads): a type reference (`type R = Role`,
/// `z.infer<..>`'s `z`, `1 as Cls`, `implements A`, `interface I extends
/// B`, `<T extends C>`) or a `typeof` query in a type alias, a type
/// argument, an `as` / `satisfies` / `<T>` type, a type parameter's
/// constraint, an `extends` clause. Babel's scope collector records every
/// identifier but a qualified name's right side, and skips every
/// `TSTypeAnnotation` (`: T` of a parameter, variable, return, property or
/// method signature, a function type's parameter or return), so a type
/// under an annotation reads nothing.
fn reference_spans(
    program: &Program,
) -> (
    HashMap<oxc_syntax::reference::ReferenceId, Span>,
    HashSet<oxc_syntax::reference::ReferenceId>,
) {
    use oxc_ast::ast::IdentifierReference;
    #[derive(Default)]
    struct Spans {
        spans: HashMap<oxc_syntax::reference::ReferenceId, Span>,
        type_refs: HashSet<oxc_syntax::reference::ReferenceId>,
        in_annotation: usize,
    }
    impl<'a> Visit<'a> for Spans {
        fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
            if let Some(id) = it.reference_id.get() {
                self.spans.insert(id, it.span);
                if self.in_annotation == 0 {
                    self.type_refs.insert(id);
                }
            }
        }
        fn visit_ts_type_annotation(&mut self, it: &oxc_ast::ast::TSTypeAnnotation<'a>) {
            self.in_annotation += 1;
            walk::walk_ts_type_annotation(self, it);
            self.in_annotation -= 1;
        }
    }
    let mut s = Spans::default();
    s.visit_program(program);
    (s.spans, s.type_refs)
}

/// The names a binding pattern declares (Babel's `findVariables`).
fn pattern_names<'p, 'a>(pattern: &'p BindingPattern<'a>) -> Vec<&'p BindingIdentifier<'a>> {
    fn walk_p<'p, 'a>(p: &'p BindingPattern<'a>, out: &mut Vec<&'p BindingIdentifier<'a>>) {
        match p {
            BindingPattern::BindingIdentifier(id) => out.push(id),
            BindingPattern::ObjectPattern(o) => {
                for prop in &o.properties {
                    walk_p(&prop.value, out);
                }
                if let Some(rest) = &o.rest {
                    walk_p(&rest.argument, out);
                }
            }
            BindingPattern::ArrayPattern(a) => {
                for el in a.elements.iter().filter_map(|e| e.as_binding_pattern()) {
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

/// An edit: delete `start..end`, writing `with` (and the newlines it took).
#[derive(Clone)]
struct Edit {
    start: usize,
    end: usize,
    with: &'static str,
}

/// Nested candidate offsets carried through `edits` (sorted, disjoint): one
/// inside a deleted range is gone.
fn remap(offsets: &HashSet<u32>, edits: &[Applied]) -> HashSet<u32> {
    offsets
        .iter()
        .filter_map(|&at| {
            let at = at as usize;
            let mut shift: isize = 0;
            for &(start, end, written) in edits {
                if end <= at {
                    shift += written as isize - (end - start) as isize;
                } else if start <= at {
                    return None;
                } else {
                    break;
                }
            }
            Some((at as isize + shift) as u32)
        })
        .collect()
}

/// The last `{` in `code[from..to]` outside comments.
fn brace_before(code: &str, from: usize, to: usize) -> Option<usize> {
    outside_comments(code, from, to)
        .filter(|&i| code.as_bytes()[i] == b'{')
        .last()
}

/// The first `}` in `code[from..to]` outside comments.
fn brace_after(code: &str, from: usize, to: usize) -> Option<usize> {
    outside_comments(code, from, to).find(|&i| code.as_bytes()[i] == b'}')
}

/// The byte offsets of `code[from..to]` outside comments.
fn outside_comments(code: &str, from: usize, to: usize) -> impl Iterator<Item = usize> + '_ {
    let bytes = code.as_bytes();
    let mut i = from;
    std::iter::from_fn(move || {
        while i < to {
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                i = code[i + 2..].find("*/").map_or(to, |e| i + 2 + e + 2);
                continue;
            }
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
                i = code[i..].find('\n').map_or(to, |e| i + e);
                continue;
            }
            let at = i;
            i += 1;
            return Some(at);
        }
        None
    })
}

/// The deletions taking `removed` specifiers (not all of them) out of
/// `import`: the default, the namespace and the braced named group are one
/// comma list; the named ones are a list of their own inside the braces.
fn import_deletions(
    code: &str,
    import: &oxc_ast::ast::ImportDeclaration,
    removed: &[bool],
) -> Vec<(usize, usize)> {
    let Some(specifiers) = &import.specifiers else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let named: Vec<usize> = specifiers
        .iter()
        .enumerate()
        .filter(|(_, s)| matches!(s, ImportDeclarationSpecifier::ImportSpecifier(_)))
        .map(|(i, _)| i)
        .collect();
    let mut clauses: Vec<Span> = Vec::new();
    let mut clause_removed: Vec<bool> = Vec::new();
    for (i, s) in specifiers.iter().enumerate() {
        if !named.contains(&i) {
            clauses.push(s.span());
            clause_removed.push(removed[i]);
        }
    }
    if let (Some(&first), Some(&last)) = (named.first(), named.last()) {
        let first_start = specifiers[first].span().start as usize;
        let last_end = specifiers[last].span().end as usize;
        let open =
            brace_before(code, import.span.start as usize, first_start).unwrap_or(first_start);
        let close = brace_after(code, last_end, import.source.span.start as usize)
            .map_or(last_end, |c| c + 1);
        let group_gone = named.iter().all(|&i| removed[i]);
        clauses.push(Span::new(open as u32, close as u32));
        clause_removed.push(group_gone);
        if !group_gone {
            let spans: Vec<Span> = named.iter().map(|&i| specifiers[i].span()).collect();
            let flags: Vec<bool> = named.iter().map(|&i| removed[i]).collect();
            out.extend(list_deletions(&spans, &flags));
        }
    }
    out.extend(list_deletions(&clauses, &clause_removed));
    out
}

/// `@tanstack/router-utils`' `stripTypeExports`, which its
/// `deadCodeElimination` runs first: type-only imports and exports go, as
/// do the type-only specifiers of the others (a statement left with none
/// goes). The new code and its edits, or None when there are none.
fn strip_type_exports(code: &str, path: &str) -> Option<(String, Vec<Applied>)> {
    use oxc_ast::ast::{Declaration, Statement};
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, source_type(path)).parse();
    if parsed.fatal_error {
        return None;
    }
    let mut edits: Vec<Edit> = Vec::new();
    // A whole statement removed: what it leaves is decided once every
    // removal is known (see `removed_statement_text`), `;` for now.
    let mut whole_statements: Vec<(usize, u32)> = Vec::new();
    fn whole(edits: &mut Vec<Edit>, whole_statements: &mut Vec<(usize, u32)>, span: Span) {
        whole_statements.push((edits.len(), span.start));
        edits.push(Edit {
            start: span.start as usize,
            end: span.end as usize,
            with: ";",
        });
    }
    fn specifier_list(
        specifiers: &[oxc_ast::ast::ExportSpecifier],
        span: Span,
        edits: &mut Vec<Edit>,
        whole_statements: &mut Vec<(usize, u32)>,
    ) {
        let removed: Vec<bool> = specifiers.iter().map(|s| s.export_kind.is_type()).collect();
        if !removed.iter().any(|r| *r) {
            return;
        }
        if removed.iter().all(|r| *r) {
            return whole(edits, whole_statements, span);
        }
        let spans: Vec<Span> = specifiers.iter().map(|s| s.span).collect();
        for (start, end) in list_deletions(&spans, &removed) {
            edits.push(Edit {
                start,
                end,
                with: "",
            });
        }
    }
    for statement in &parsed.program.body {
        match statement {
            Statement::ImportDeclaration(i) => {
                if i.import_kind.is_type() {
                    whole(&mut edits, &mut whole_statements, i.span);
                    continue;
                }
                let Some(specifiers) = &i.specifiers else {
                    continue;
                };
                let removed: Vec<bool> = specifiers
                    .iter()
                    .map(|s| matches!(s, ImportDeclarationSpecifier::ImportSpecifier(n) if n.import_kind.is_type()))
                    .collect();
                if !removed.iter().any(|r| *r) {
                    continue;
                }
                if removed.iter().all(|r| *r) {
                    whole(&mut edits, &mut whole_statements, i.span);
                    continue;
                }
                for (start, end) in import_deletions(code, i, &removed) {
                    edits.push(Edit {
                        start,
                        end,
                        with: "",
                    });
                }
            }
            Statement::ExportNamedDeclaration(e) => {
                if e.export_kind.is_type() {
                    whole(&mut edits, &mut whole_statements, e.span);
                } else {
                    specifier_list(&e.specifiers, e.span, &mut edits, &mut whole_statements);
                }
            }
            Statement::ExportFromDeclaration(e) => {
                if e.export_kind.is_type() {
                    whole(&mut edits, &mut whole_statements, e.span);
                } else {
                    specifier_list(&e.specifiers, e.span, &mut edits, &mut whole_statements);
                }
            }
            Statement::ExportAllDeclaration(e) if e.export_kind.is_type() => {
                whole(&mut edits, &mut whole_statements, e.span);
            }
            // `export declare const|function|class|enum|namespace …` is
            // type-only too: Babel's parser gives an `export declare` the
            // export kind `type`.
            Statement::ExportDeclaration(e)
                if matches!(
                    e.declaration,
                    Declaration::TSTypeAliasDeclaration(_) | Declaration::TSInterfaceDeclaration(_)
                ) || e.declaration.declare() =>
            {
                whole(&mut edits, &mut whole_statements, e.span);
            }
            _ => {}
        }
    }
    if edits.is_empty() {
        return None;
    }
    let edges = stmt_edges(code, &parsed.program.body);
    let leading = directives_end_safe(code, &parsed.program.directives);
    let removed: HashSet<u32> = whole_statements.iter().map(|(_, start)| *start).collect();
    for (edit, start) in whole_statements {
        if let Some(at) = edges.iter().position(|e| e.start == start) {
            edits[edit].with = removed_statement_text(&edges, at, &removed, leading);
        }
    }
    Some(apply_edits(code, edits))
}

/// How a statement of a list meets its neighbours, for
/// [`removed_statement_text`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct StmtEdge {
    pub(crate) start: u32,
    /// The statement ends in `;`, or in a `}` that ends it: a declaration's
    /// or a block's (`const f = function () {}` and `export default {}` end
    /// in an expression `(g)()` would continue).
    ends_safe: bool,
    /// An import or export, which no expression continues into, so ASI ends
    /// the statement before.
    starts_safe: bool,
}

/// What a removed statement, the `at`th of a list, leaves: nothing when the
/// statements around it stay apart without it (none before it and the list
/// `leading_safe`, or one before that ends safe, or one after it that starts
/// safe), else `;` (`foo()` and `[1].forEach()` must not meet). The
/// statements in `removed` go with it, so a run of them is looked past as
/// one. Babel's printer writes the semicolons itself; oj splices the text as
/// written.
pub(crate) fn removed_statement_text(
    edges: &[StmtEdge],
    at: usize,
    removed: &HashSet<u32>,
    leading_safe: bool,
) -> &'static str {
    let next_safe = edges[at + 1..]
        .iter()
        .find(|e| !removed.contains(&e.start))
        .is_none_or(|e| e.starts_safe);
    let prev_safe = edges[..at]
        .iter()
        .rev()
        .find(|e| !removed.contains(&e.start))
        .map_or(leading_safe, |e| e.ends_safe);
    if next_safe || prev_safe {
        ""
    } else {
        ";"
    }
}

/// Whether a list's directive prologue (which oxc keeps apart from its
/// statements) lets its first statement go without a `;`: no directive, or
/// the last one ends in `;` (`"use client"` then `[a].forEach()` after a
/// removed import would read as a call on the string).
pub(crate) fn directives_end_safe(code: &str, directives: &[oxc_ast::ast::Directive<'_>]) -> bool {
    directives
        .last()
        .is_none_or(|d| code[..d.span.end as usize].trim_end().ends_with(';'))
}

/// The edges of a statement list's statements, in order.
pub(crate) fn stmt_edges(code: &str, body: &[oxc_ast::ast::Statement<'_>]) -> Vec<StmtEdge> {
    use oxc_ast::ast::{Declaration, ExportDefaultDeclarationKind, Statement};
    let block_declaration = |d: &Declaration<'_>| {
        matches!(
            d,
            Declaration::FunctionDeclaration(_)
                | Declaration::ClassDeclaration(_)
                | Declaration::TSInterfaceDeclaration(_)
                | Declaration::TSEnumDeclaration(_)
                | Declaration::TSNamespaceDeclaration(_)
                | Declaration::TSGlobalDeclaration(_)
                | Declaration::TSExternalModuleDeclaration(_)
        )
    };
    body.iter()
        .map(|stmt| {
            let starts_safe = matches!(
                stmt,
                Statement::ImportDeclaration(_)
                    | Statement::ExportAllDeclaration(_)
                    | Statement::ExportDefaultDeclaration(_)
                    | Statement::ExportDeclaration(_)
                    | Statement::ExportNamedDeclaration(_)
                    | Statement::ExportFromDeclaration(_)
            );
            let text = code[..stmt.span().end as usize].trim_end();
            let ends_safe = text.ends_with(';')
                || (text.ends_with('}')
                    && match stmt {
                        Statement::FunctionDeclaration(_)
                        | Statement::ClassDeclaration(_)
                        | Statement::BlockStatement(_)
                        | Statement::IfStatement(_)
                        | Statement::ForStatement(_)
                        | Statement::ForInStatement(_)
                        | Statement::ForOfStatement(_)
                        | Statement::WhileStatement(_)
                        | Statement::TryStatement(_)
                        | Statement::SwitchStatement(_)
                        | Statement::ExportNamedDeclaration(_)
                        | Statement::TSEnumDeclaration(_)
                        | Statement::TSInterfaceDeclaration(_)
                        | Statement::TSNamespaceDeclaration(_)
                        | Statement::TSGlobalDeclaration(_)
                        | Statement::TSExternalModuleDeclaration(_) => true,
                        Statement::ExportDeclaration(d) => block_declaration(&d.declaration),
                        Statement::ExportDefaultDeclaration(d) => matches!(
                            d.declaration,
                            ExportDefaultDeclarationKind::FunctionDeclaration(_)
                                | ExportDefaultDeclarationKind::ClassDeclaration(_)
                                | ExportDefaultDeclarationKind::TSInterfaceDeclaration(_)
                        ),
                        _ => false,
                    });
            StmtEdge {
                start: stmt.span().start,
                ends_safe,
                starts_safe,
            }
        })
        .collect()
}

/// `code` with `edits` applied (an edit inside an earlier one is skipped),
/// each padded with the newlines it removed, and what each one did.
fn apply_edits(code: &str, mut edits: Vec<Edit>) -> (String, Vec<Applied>) {
    edits.sort_by_key(|e| (e.start, std::cmp::Reverse(e.end)));
    let mut out = String::with_capacity(code.len());
    let mut applied = Vec::new();
    let mut last = 0;
    for Edit { start, end, with } in edits {
        if start < last {
            continue;
        }
        out.push_str(&code[last..start]);
        let newlines = code[start..end].matches('\n').count();
        out.push_str(with);
        out.push_str(&"\n".repeat(newlines));
        applied.push((start, end, with.len() + newlines));
        last = end;
    }
    out.push_str(&code[last..]);
    (out, applied)
}

/// Deletions removing `removed` items of a comma-separated list (`items` in
/// order): an item before a kept one goes with what follows it up to the
/// next item; a trailing run goes from the last kept item's end.
fn list_deletions(items: &[Span], removed: &[bool]) -> Vec<(usize, usize)> {
    let last_kept = removed.iter().rposition(|r| !r);
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if !removed[i] {
            continue;
        }
        match last_kept {
            Some(k) if i < k => out.push((item.start as usize, items[i + 1].start as usize)),
            Some(k) => {
                if i == k + 1 {
                    out.push((items[k].end as usize, items.last().unwrap().end as usize));
                }
            }
            None => out.push((item.start as usize, item.end as usize)),
        }
    }
    out
}

/// Where an identifier sits in its pattern, for Babel's rest rule.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    /// A declarator's id, an array element, a default's left side.
    Plain,
    /// An object property's value; `true` when the pattern ends in a rest.
    PropertyValue(bool),
    /// An object pattern's rest argument.
    Rest,
}

/// An applied edit: `(start, end, bytes written in its place)`.
type Applied = (usize, usize, usize);

/// One pass: the new code and its edits, or None when nothing is dead.
fn drop_pass(
    code: &str,
    path: &str,
    module: &HashSet<String>,
    nested: &HashSet<u32>,
) -> Option<(String, Vec<Applied>)> {
    let edits = Analysis::of(code, path, |a| {
        let mut walk = Removals {
            a,
            module,
            nested,
            for_inits: HashSet::new(),
            labels: HashMap::new(),
            block_slots: HashSet::new(),
            heads: HashSet::new(),
            lists: Vec::new(),
            list_of: HashMap::new(),
            whole_statements: Vec::new(),
            edits: Vec::new(),
        };
        walk.visit_program(a.program);
        walk.settle_whole_statements()
    })?;
    if edits.is_empty() {
        return None;
    }
    let (out, applied) = apply_edits(code, edits);
    (out != code).then_some((out, applied))
}

struct Removals<'r, 's, 'a> {
    a: &'r Analysis<'s, 'a>,
    module: &'r HashSet<String>,
    nested: &'r HashSet<u32>,
    /// A `for` statement's init declaration, by start.
    for_inits: HashSet<u32>,
    /// A labeled statement's body, by start: the label statement's span.
    labels: HashMap<u32, Span>,
    /// An `if` consequent's or a loop body's start (Babel's removal hooks
    /// leave an empty block there).
    block_slots: HashSet<u32>,
    /// `for…of` / `for…in` heads, by start.
    heads: HashSet<u32>,
    /// The statement lists walked (the module's body, a block's, a
    /// function's, a case's), each as its statements' edges.
    lists: Vec<Vec<StmtEdge>>,
    /// Each statement's list and index in it, by start.
    list_of: HashMap<u32, (usize, usize)>,
    /// The edits removing a whole statement, with the statement's start:
    /// what each leaves is settled once every removal of the pass is known.
    whole_statements: Vec<(usize, u32)>,
    edits: Vec<Edit>,
}

impl Removals<'_, '_, '_> {
    /// The pass's edits, each whole-statement removal leaving what
    /// [`removed_statement_text`] says, the removals of the pass looked past
    /// as one; `;` for a statement in no list (an `else` branch).
    fn settle_whole_statements(mut self) -> Vec<Edit> {
        let removed: HashSet<u32> = self.whole_statements.iter().map(|(_, s)| *s).collect();
        for &(edit, start) in &self.whole_statements {
            if let Some(&(list, at)) = self.list_of.get(&start) {
                // A nested list's directive prologue (a function body's
                // `"use strict"`) is taken as ending safe: a removed first
                // statement before one led by `[` or `(` there is not met.
                self.edits[edit].with =
                    removed_statement_text(&self.lists[list], at, &removed, true);
            }
        }
        self.edits
    }

    /// Babel's `shouldBeRemoved`.
    fn dead(
        &self,
        id: &BindingIdentifier,
        place: Place,
        own_scope: Option<oxc_syntax::scope::ScopeId>,
    ) -> bool {
        let Some(decl) = self.a.decl_at(id.span.start) else {
            return false;
        };
        let candidate = if decl.module {
            self.module.contains(&decl.name)
        } else {
            self.nested.contains(&decl.at)
        };
        if !candidate || decl.exported || decl.is_class {
            return false;
        }
        // `ident.scope.getBinding(name)`: a function declaration's name is
        // looked up from inside the function, where a parameter or a local
        // of the same name answers.
        let symbol = own_scope
            .and_then(|scope| self.a.scoping.get_binding(scope, id.name))
            .unwrap_or(decl.symbol);
        if self.a.removable.contains(&symbol) {
            return true;
        }
        if self.a.read(symbol) || self.a.reassigned(symbol) || decl.loop_iter {
            return false;
        }
        match place {
            Place::Rest => true,
            Place::PropertyValue(rest_last) => !rest_last,
            Place::Plain => true,
        }
    }

    /// A declarator id's deletions and whether nothing of it is left.
    fn pattern(&self, p: &BindingPattern, place: Place, out: &mut Vec<(usize, usize)>) -> bool {
        match p {
            BindingPattern::BindingIdentifier(id) => self.dead(id, place, None),
            BindingPattern::AssignmentPattern(a) => match &a.left {
                // A default's identifier goes with its property (or element).
                BindingPattern::BindingIdentifier(id) => self.dead(id, Place::Plain, None),
                left => self.pattern(left, Place::Plain, out),
            },
            BindingPattern::ObjectPattern(o) => {
                let rest_last = o.rest.is_some();
                let mut items: Vec<Span> = o.properties.iter().map(|p| p.span).collect();
                let mut removed: Vec<bool> = o
                    .properties
                    .iter()
                    .map(|prop| {
                        let mut inner = Vec::new();
                        let gone =
                            self.pattern(&prop.value, Place::PropertyValue(rest_last), &mut inner);
                        if !gone {
                            out.extend(inner);
                        }
                        gone
                    })
                    .collect();
                if let Some(rest) = &o.rest {
                    items.push(rest.span);
                    let mut inner = Vec::new();
                    let gone = self.pattern(&rest.argument, Place::Rest, &mut inner);
                    if !gone {
                        out.extend(inner);
                    }
                    removed.push(gone);
                }
                if removed.iter().all(|r| *r) {
                    // Empty, or left empty: Babel's ObjectPattern visitor.
                    return true;
                }
                out.extend(list_deletions(&items, &removed));
                false
            }
            BindingPattern::ArrayPattern(arr) => {
                let mut any_left = false;
                for el in arr.elements.iter().filter_map(|e| e.as_binding_pattern()) {
                    let mut inner = Vec::new();
                    if self.pattern(el, Place::Plain, &mut inner) {
                        // A hole keeps its comma.
                        let s = el.span();
                        out.push((s.start as usize, s.end as usize));
                    } else {
                        out.extend(inner);
                        any_left = true;
                    }
                }
                if let Some(rest) = &arr.rest {
                    let mut inner = Vec::new();
                    if self.pattern(&rest.argument, Place::Plain, &mut inner) {
                        out.push((rest.span.start as usize, rest.span.end as usize));
                    } else {
                        out.extend(inner);
                        any_left = true;
                    }
                }
                // Empty, or every element a hole: Babel's ArrayPattern visitor.
                !any_left
            }
        }
    }

    /// Babel's `path.remove()` with its removal hooks: a labeled statement
    /// goes with its body; an `if` consequent or a loop body becomes `{}`; a
    /// `for` head's declaration leaves nothing; anything else leaves what
    /// keeps the statements around it apart (see [`removed_statement_text`]):
    /// nothing where they are apart already, else `;` (`foo()` and
    /// `;[1].forEach()`). An import among the leading run leaves nothing in
    /// particular: oxc's transformer adds the imports it needs (the JSX
    /// runtime's) after the last import of that run, so a `;` among them
    /// would put the new import before the rest, and the chunk's modules in
    /// another order than under Vite.
    fn remove_statement(&mut self, span: Span) {
        let mut span = span;
        while let Some(&label) = self.labels.get(&span.start) {
            span = label;
        }
        let with = if self.for_inits.contains(&span.start) {
            ""
        } else if self.block_slots.contains(&span.start) {
            "{}"
        } else {
            self.whole_statements.push((self.edits.len(), span.start));
            ";"
        };
        self.edits.push(Edit {
            start: span.start as usize,
            end: span.end as usize,
            with,
        });
    }
}

impl<'a> Visit<'a> for Removals<'_, '_, 'a> {
    fn visit_statements(&mut self, stmts: &oxc_allocator::Vec<'a, oxc_ast::ast::Statement<'a>>) {
        let edges = stmt_edges(self.a.code, stmts);
        let list = self.lists.len();
        for (at, edge) in edges.iter().enumerate() {
            self.list_of.insert(edge.start, (list, at));
        }
        self.lists.push(edges);
        walk::walk_statements(self, stmts);
    }

    fn visit_import_declaration(&mut self, import: &oxc_ast::ast::ImportDeclaration<'a>) {
        if import.import_kind.is_type() {
            return;
        }
        let Some(specifiers) = &import.specifiers else {
            return;
        };
        let removed: Vec<bool> = specifiers
            .iter()
            .map(|s| self.dead(s.local(), Place::Plain, None))
            .collect();
        if !removed.iter().any(|r| *r) {
            return;
        }
        if removed.iter().all(|r| *r) {
            return self.remove_statement(import.span);
        }
        for (start, end) in import_deletions(self.a.code, import, &removed) {
            self.edits.push(Edit {
                start,
                end,
                with: "",
            });
        }
    }

    fn visit_variable_declaration(&mut self, var: &VariableDeclaration<'a>) {
        if self.heads.contains(&var.span.start) {
            return walk::walk_variable_declaration(self, var);
        }
        let mut removed = Vec::with_capacity(var.declarations.len());
        let mut inner = Vec::new();
        for d in &var.declarations {
            let mut parts = Vec::new();
            let gone = self.pattern(&d.id, Place::Plain, &mut parts);
            if !gone {
                inner.extend(parts);
            }
            removed.push(gone);
        }
        if removed.iter().all(|r| *r) && !var.declarations.is_empty() {
            return self.remove_statement(var.span);
        }
        let spans: Vec<Span> = var.declarations.iter().map(|d| d.span).collect();
        let mut edits: Vec<(usize, usize)> = list_deletions(&spans, &removed);
        edits.extend(inner);
        if edits.is_empty() {
            return walk::walk_variable_declaration(self, var);
        }
        for (start, end) in edits {
            self.edits.push(Edit {
                start,
                end,
                with: "",
            });
        }
        // What changes inside a kept declarator waits for the next pass.
    }

    fn visit_function(
        &mut self,
        f: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        if f.is_declaration() {
            if let Some(id) = &f.id {
                if self.dead(id, Place::Plain, f.scope_id.get()) {
                    return self.remove_statement(f.span);
                }
            }
        }
        walk::walk_function(self, f, flags);
    }

    fn visit_for_statement(&mut self, it: &oxc_ast::ast::ForStatement<'a>) {
        if let Some(oxc_ast::ast::ForStatementInit::VariableDeclaration(v)) = &it.init {
            self.for_inits.insert(v.span.start);
        }
        self.block_slots.insert(it.body.span().start);
        walk::walk_for_statement(self, it);
    }
    fn visit_labeled_statement(&mut self, it: &oxc_ast::ast::LabeledStatement<'a>) {
        self.labels.insert(it.body.span().start, it.span);
        walk::walk_labeled_statement(self, it);
    }
    fn visit_if_statement(&mut self, it: &oxc_ast::ast::IfStatement<'a>) {
        self.block_slots.insert(it.consequent.span().start);
        walk::walk_if_statement(self, it);
    }
    fn visit_while_statement(&mut self, it: &oxc_ast::ast::WhileStatement<'a>) {
        self.block_slots.insert(it.body.span().start);
        walk::walk_while_statement(self, it);
    }
    fn visit_do_while_statement(&mut self, it: &oxc_ast::ast::DoWhileStatement<'a>) {
        self.block_slots.insert(it.body.span().start);
        walk::walk_do_while_statement(self, it);
    }
    fn visit_for_of_statement(&mut self, it: &oxc_ast::ast::ForOfStatement<'a>) {
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(v) = &it.left {
            self.heads.insert(v.span.start);
        }
        self.block_slots.insert(it.body.span().start);
        walk::walk_for_of_statement(self, it);
    }
    fn visit_for_in_statement(&mut self, it: &oxc_ast::ast::ForInStatement<'a>) {
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(v) = &it.left {
            self.heads.insert(v.span.start);
        }
        self.block_slots.insert(it.body.span().start);
        walk::walk_for_in_statement(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `before` with `remove` cut out (the edit), then the pass.
    fn dce(before: &str, remove: &str) -> String {
        assert!(before.contains(remove), "{remove} not in {before}");
        let after = before.replacen(remove, "", 1);
        let at = before.find(remove).unwrap();
        let mut map = EditMap::default();
        map.push(vec![Replaced {
            start: at,
            end: at + remove.len(),
            len: 0,
            moved: Vec::new(),
        }]);
        let out = drop_dead_bindings(before, after, "src/x.ts", &map);
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, &out, SourceType::ts()).parse();
        assert!(
            parsed.diagnostics.is_empty(),
            "{:?}\n{out}",
            parsed.diagnostics
        );
        assert_eq!(out.lines().count(), before.lines().count(), "lines:\n{out}");
        out
    }

    // Babel's printer writes no empty statement for a removed one; oj splices
    // the text as written, so a removed statement leaves nothing where the
    // statements around it stay apart without it, and a run of removed
    // statements is looked past as one. Start's output for the first module
    // (a probe run through its compiler) is
    //   import { createServerFn } from '@tanstack/react-start';
    //   import './polyfill';
    //   import { other } from './lib';
    //   export const fn = createServerFn().handler(createClientRpc("…"));
    //   console.log(other);
    // with no `;` line, where oj wrote three. The second keeps the
    // statements apart: `foo()` and `(0, g)()` must not meet.
    #[test]
    fn a_removed_statement_leaves_no_stray_semicolon() {
        let before = "import { createServerFn } from '@tanstack/react-start'\nimport './polyfill'\nimport def, { named, other } from './lib'\nimport * as ns from './ns'\nconst a = () => b()\nconst b = () => a()\nfunction helper() { return ns.thing(named) }\nexport const fn = createServerFn().handler(() => helper() + a() + def)\nconsole.log(other)\n";
        let out = dce(before, "() => helper() + a() + def");
        assert!(!out.lines().any(|l| l.trim() == ";"), "{out}");
        assert!(out.contains("import { other } from './lib'\n"), "{out}");
        assert!(!out.contains("helper") && !out.contains("* as ns"), "{out}");
        let before = "export const s = keep(() => helper)\nfoo()\nfunction helper() { return 1 }\n(0, g)()\n";
        let out = dce(before, "() => helper");
        assert!(out.contains("foo()\n;\n(0, g)()"), "{out}");
        // Nested statements too, and the type exports the pass strips.
        let before = "export function make() {\n  const h = () => 1\n  foo()\n  return keep(() => h)\n}\nexport type T = string\nexport interface I {}\n";
        let out = dce(before, "() => h");
        assert!(!out.lines().any(|l| l.trim() == ";"), "{out}");
        assert!(!out.contains("const h") && !out.contains("type T"), "{out}");
    }

    // router-utils' `stripTypeExports` drops every `ExportNamedDeclaration`
    // whose `exportKind` is `type`, which Babel's parser gives an `export
    // declare …` of any kind; a plain `export const` stays. An import only
    // a declaration's type annotation named stays as Babel's scope leaves
    // it (a type annotation's reference is no reference to it, so the
    // import was never a candidate), while one a type alias read goes.
    #[test]
    fn an_export_declare_is_a_type_export() {
        let before = "import type { T } from './t'\nimport { U } from './u'\nimport { V } from './v'\nimport { W } from './w'\nexport declare const x: U\nexport declare function f(v: V): void\nexport declare class C {}\nexport declare enum E { A }\nexport declare namespace N { const n: number }\nexport declare type A = W\nexport const keep = keep1(() => 1)\nexport const s = keep(() => helper)\nfunction helper() { return 1 }\n";
        let out = dce(before, "() => helper");
        for gone in [
            "export declare",
            "declare const x",
            "declare function f",
            "declare class C",
            "declare enum E",
            "declare namespace N",
            "type A",
            "import type { T }",
            "import { W }",
            "helper",
        ] {
            assert!(!out.contains(gone), "{gone} left in:\n{out}");
        }
        assert!(
            out.contains("import { U } from './u'\nimport { V } from './v'\n"),
            "{out}"
        );
        assert!(out.contains("export const keep = keep1(() => 1)"), "{out}");
        assert_eq!(out.split('\n').count(), before.split('\n').count(), "{out}");
    }

    // The reviewer's cases, each with what babel-dead-code-elimination
    // makes of it after the same edit (Babel ran on each one).

    // A multi-line destructure only the removed code used goes whole, and a
    // later binding in the same function is still found: oj's own edits
    // never move lines or offsets out from under the candidates.
    #[test]
    fn babel_a_multi_line_destructure_goes_whole() {
        let before = "export function make() {\n  const {\n    a,\n    b,\n  } = pick();\n  const h = () => b;\n  return keep(() => [a, h()]);\n}\n";
        let out = dce(before, "() => [a, h()]");
        assert!(!out.contains("pick") && !out.contains("const h"), "{out}");
    }

    #[test]
    fn babel_a_multi_line_destructure_and_a_server_helper_go() {
        let before = "import { getRequest } from \"@tanstack/react-start/server\";\nexport function make() {\n  const {\n    a,\n    b,\n  } = pick();\n  const h = () => b;\n  const g = () => getRequest();\n  return [keep(() => [a, h(), g()])];\n}\n";
        let out = dce(before, "() => [a, h(), g()]");
        for gone in ["pick", "const h", "const g", "getRequest"] {
            assert!(!out.contains(gone), "{gone} left in:\n{out}");
        }
    }

    // A redeclared `var` is a constant violation: both declarations stay.
    #[test]
    fn babel_a_redeclared_var_stays() {
        let before =
            "export function make() {\n  var a = 1;\n  var a = 2;\n  return keep(() => a);\n}\n";
        let out = dce(before, "() => a");
        assert_eq!(out.matches("var a").count(), 2, "{out}");
    }

    // Only assigned, never read: never a candidate.
    #[test]
    fn babel_a_binding_only_assigned_stays() {
        let before =
            "export function make() {\n  let cached;\n  return keep(() => { cached = 1; });\n}\n";
        let out = dce(before, "() => { cached = 1; }");
        assert!(out.contains("let cached;"), "{out}");
    }

    // Two declarations of one name on one line are two candidates.
    #[test]
    fn babel_same_named_declarations_on_one_line_stay_apart() {
        let before = "export function make() { const a = g(); function k() { const a = side(); } return [k, keep(() => a)]; }\n";
        let out = dce(before, "() => a");
        assert!(!out.contains("g()"), "{out}");
        assert!(out.contains("const a = side();"), "{out}");
    }

    // A module-level `var` declared in a block is a module binding.
    #[test]
    fn babel_a_block_var_at_module_level_goes_with_its_import() {
        let before = "import { getRequest } from \"@tanstack/react-start/server\";\nif (globalThis.x) { var helper = getRequest; }\nexport const fn = keep(() => helper());\n";
        let out = dce(before, "() => helper()");
        assert!(
            !out.contains("helper =") && !out.contains("getRequest"),
            "{out}"
        );
        assert!(out.contains("if (globalThis.x) {"), "{out}");
    }

    // Babel's rest rule reaches only a property whose value is the name: a
    // defaulted one goes even with a rest after it.
    #[test]
    fn babel_a_defaulted_property_goes_before_a_rest() {
        let before = "export function make(obj: any) {\n  const { a = 1, ...rest } = obj;\n  return [rest, keep(() => a)];\n}\n";
        let out = dce(before, "() => a");
        assert!(
            out.contains("...rest } = obj;") && !out.contains("a = 1"),
            "{out}"
        );
    }

    // An empty pattern in a declarator goes, even one empty from the start.
    #[test]
    fn babel_an_empty_pattern_goes() {
        let before = "export function make(obj: any) {\n  const {} = obj;\n  const [] = obj;\n  return keep(() => 1);\n}\n";
        let out = dce(before, "() => 1");
        assert!(!out.contains("= obj"), "{out}");
    }

    // A class in a cycle with a helper: the helper (and its import) goes,
    // the class stays (Babel has no class visitor).
    #[test]
    fn babel_a_class_cycle_drops_the_helper_and_keeps_the_class() {
        let before = "import { getRequest } from \"@tanstack/react-start/server\";\nclass C { m() { return h(); } }\nfunction h() { getRequest(); return new C(); }\nexport const fn = keep(() => h());\n";
        let out = dce(before, "() => h()");
        assert!(
            !out.contains("function h") && !out.contains("getRequest"),
            "{out}"
        );
        assert!(out.contains("class C"), "{out}");
    }

    // Babel looks a function declaration's name up from inside it: a
    // parameter of the same name that is read keeps the function.
    #[test]
    fn babel_a_function_whose_parameter_shares_its_name_stays() {
        let before = "export function make() {\n  function req(req: number) { return req; }\n  return keep(() => req(1));\n}\n";
        let out = dce(before, "() => req(1)");
        assert!(out.contains("function req(req: number)"), "{out}");
    }

    #[test]
    fn babel_one_declarator_of_a_list_goes() {
        let before = "import { getRequest } from \"@tanstack/react-start/server\";\nconst a = getRequest,\n  b = 2;\nexport const fn = keep(() => a());\n";
        let out = dce(before, "() => a()");
        assert!(
            !out.contains("getRequest") && out.contains("b = 2;"),
            "{out}"
        );
    }

    // An export inside a namespace is an export.
    #[test]
    fn babel_a_namespace_export_stays() {
        let before =
            "export namespace N {\n  export const x = 1;\n  export const f = keep(() => x);\n}\n";
        let out = dce(before, "() => x");
        assert!(out.contains("export const x = 1;"), "{out}");
    }

    // A `typeof` type query in a type alias reads the binding.
    #[test]
    fn babel_a_type_reference_keeps_its_binding() {
        let before = "export function make() {\n  const schema = mk();\n  type T = typeof schema;\n  let v: T | undefined;\n  return [v, keep(() => schema)];\n}\n";
        let out = dce(before, "() => schema");
        assert!(out.contains("const schema = mk();"), "{out}");
    }

    // Babel's scope collector skips every `TSTypeAnnotation`, so a `typeof
    // x` in a parameter's, variable's, return's, property's or method
    // signature's annotation, or a function type's, reads nothing, while one
    // in a type alias's body, an `as` type, a type argument, a type
    // parameter's constraint or an `extends` clause does. Babel's output for
    // the first module starts `import { y, z } from "./m";`; the second
    // keeps `import { x, y, z } from "./m";`.
    #[test]
    fn babel_a_typeof_under_a_type_annotation_does_not_keep_its_binding() {
        let before = "import { x, y, z } from \"./m\";\nexport const s = keep(() => [x, y, z]);\nexport function f(a: typeof x): typeof x { return null as any; }\nlet v: typeof x;\ninterface I { a: typeof x; m(): typeof x }\ntype T = { a: typeof x; b: (p: typeof x) => typeof x };\ntype U = typeof y;\nexport const w = 1 as typeof z;\n";
        let out = dce(before, "() => [x, y, z]");
        assert!(out.starts_with("import { y, z } from \"./m\";\n"), "{out}");
        let before = "import { x, y, z } from \"./m\";\nexport const s = keep(() => [x, y, z]);\nf<typeof x>();\ninterface I extends Array<typeof y> {}\nexport function g<T extends typeof z>() {}\n";
        let out = dce(before, "() => [x, y, z]");
        assert!(
            out.starts_with("import { x, y, z } from \"./m\";\n"),
            "{out}"
        );
    }

    // Babel's scope records every identifier but a `TSQualifiedName`'s right
    // side, so a type reference outside a type annotation (`type R = Role`,
    // `z.infer<string>`'s `z`, `1 as Cls`, `implements A`, `interface I
    // extends B`, `<T extends C>`) keeps its import as a `typeof` query
    // does; one under an annotation (`let v: Role`) does not. Babel's output
    // for both modules keeps the whole import (an earlier oj counted only
    // value reads and `typeof` queries, and dropped the three).
    #[test]
    fn babel_a_type_reference_outside_an_annotation_keeps_its_import() {
        let before = "import { Role, z, Cls } from \"./m\";\nexport const s = keep(() => [Role, z, Cls]);\ntype R = Role;\ntype V = z.infer<string>;\nexport const w = 1 as Cls;\n";
        let out = dce(before, "() => [Role, z, Cls]");
        assert!(
            out.starts_with("import { Role, z, Cls } from \"./m\";\n"),
            "{out}"
        );
        let before = "import { A, B, C } from \"./m\";\nexport const s = keep(() => [A, B, C]);\nclass K implements A {}\ninterface I extends B {}\nfunction g<T extends C>() {}\nexport { K, g };\n";
        let out = dce(before, "() => [A, B, C]");
        assert!(
            out.starts_with("import { A, B, C } from \"./m\";\n"),
            "{out}"
        );
        // Under an annotation alone: gone, as before.
        let before = "import { Role } from \"./m\";\nexport const s = keep(() => [Role]);\nlet v: Role;\nexport function f(a: Role): Role { return a; }\n";
        let out = dce(before, "() => [Role]");
        assert!(!out.contains("import { Role }"), "{out}");
    }

    // Start's provider compile makes the module's exports local
    // (`safeRemoveExports`) and runs the pass with the candidates found
    // before: an exported declaration is one (Babel's scope references it
    // from its export), so `export const Route`, made local and read by
    // nothing, goes with its component and import; `const unused =
    // sideEffect();` was never read and `selfRec` was removable already, so
    // neither is a candidate and both stay. Babel's output:
    // `const unused = sideEffect();\nfunction selfRec() {\n  return selfRec();\n}`.
    #[test]
    fn babel_an_export_made_local_goes_while_non_candidates_stay() {
        let before = "import { createFileRoute } from \"@tanstack/react-router\";\nconst unused = sideEffect();\nfunction selfRec() { return selfRec(); }\nfunction Comp() { return 1 }\nexport const Route = createFileRoute(\"/\")({ component: Comp });\n";
        let out = dce(before, "export ");
        for gone in ["createFileRoute", "Comp", "Route"] {
            assert!(!out.contains(gone), "{gone}:\n{out}");
        }
        assert!(
            out.contains(
                "const unused = sideEffect();\nfunction selfRec() { return selfRec(); }\n"
            ),
            "{out}"
        );
    }

    // A `for` head's declarator goes like any other; a loop iterator stays.
    #[test]
    fn babel_a_for_head_declarator_goes() {
        let before = "import { getRequest } from \"@tanstack/react-start/server\";\nexport function make(xs: number[]) {\n  for (let i = 0, req = getRequest; i < 1; i++) { keep(() => req()); }\n  for (const x of xs) keep(() => x);\n}\n";
        let out = dce(before, "() => req()");
        assert!(out.contains("for (let i = 0; i < 1; i++)"), "{out}");
        assert!(!out.contains("getRequest"), "{out}");
        assert!(out.contains("for (const x of xs)"), "{out}");
    }

    // On one line, the edit removes a read declaration of `a`; a later
    // declaration of `a` that nothing read is not taken for it (and its
    // side effect stays), as Babel's candidates are the nodes themselves.
    #[test]
    fn a_later_same_named_declaration_on_the_edited_line_is_not_a_candidate() {
        let before = "export function make() { const o = [keep(() => { const a = 1; return a; }), () => { const a = side2(); }]; return o; }\n";
        let out = dce(before, "() => { const a = 1; return a; }");
        assert!(out.contains("const a = side2();"), "{out}");
    }

    #[test]
    fn offsets_map_through_replacements_and_what_they_carry() {
        // `keep(() => handler())` -> `keep((() => handler()))`'s shape: the
        // call becomes `(` + its argument + `)`, the argument carried over.
        let before = "const x = 1; f(() => { const a = 1; }); const y = 2;";
        let call = before.find("f(").unwrap();
        let arg = before.find("() =>").unwrap();
        let arg_end = before.find("})").unwrap() + 1;
        let end = arg_end + 1;
        let mut map = EditMap::default();
        map.push(vec![Replaced {
            start: call,
            end,
            len: 2 + (arg_end - arg),
            moved: vec![(arg, arg_end, 1)],
        }]);
        let after = format!(
            "{}({}){}",
            &before[..call],
            &before[arg..arg_end],
            &before[end..]
        );
        let at = |code: &str, s: &str| code.find(s).unwrap() as u32;
        assert_eq!(map.map(at(before, "x =")), Some(at(&after, "x =")));
        assert_eq!(map.map(at(before, "a =")), Some(at(&after, "a =")));
        assert_eq!(map.map(at(before, "y =")), Some(at(&after, "y =")));
        assert_eq!(map.map(at(before, "f(")), None);
    }

    /// `code` printed the same way whatever produced it: no comments, and no
    /// empty statements in a statement list (oj leaves `;` where a statement
    /// went, Babel's printer drops the node).
    fn normalized(code: &str, path: &str) -> String {
        use oxc_ast_visit::VisitMut;
        struct NoEmpty;
        impl<'a> VisitMut<'a> for NoEmpty {
            fn visit_statements(
                &mut self,
                it: &mut oxc_allocator::Vec<'a, oxc_ast::ast::Statement<'a>>,
            ) {
                it.retain(|s| !matches!(s, oxc_ast::ast::Statement::EmptyStatement(_)));
                oxc_ast_visit::walk_mut::walk_statements(self, it);
            }
        }
        let allocator = Allocator::default();
        let mut parsed = Parser::new(&allocator, code, source_type(path)).parse();
        assert!(
            parsed.diagnostics.is_empty(),
            "{path} does not parse: {:?}\n{code}",
            parsed.diagnostics
        );
        NoEmpty.visit_program(&mut parsed.program);
        oxc_codegen::Codegen::new()
            .with_options(oxc_codegen::CodegenOptions {
                comments: oxc_codegen::CommentOptions::disabled(),
                ..Default::default()
            })
            .build(&parsed.program)
            .code
    }

    // The parity corpus (tests/dce_parity): each case marks the expression
    // the edit replaces with `undefined`, and its `.babel.*` file is what
    // babel-dead-code-elimination, run as @tanstack/router-utils runs it,
    // makes of it (generate.mjs). oj's pass must agree on every one.
    #[test]
    fn matches_babel_dead_code_elimination_on_the_parity_corpus() {
        const OPEN: &str = "/*<*/";
        const CLOSE: &str = "/*>*/";
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/dce_parity");
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| (n.ends_with(".ts") || n.ends_with(".tsx")) && !n.contains(".babel."))
            .collect();
        names.sort();
        assert!(names.len() >= 30, "the corpus is missing: {names:?}");
        let mut failures = Vec::new();
        for name in &names {
            let marked = std::fs::read_to_string(dir.join(name)).unwrap();
            let start = marked.find(OPEN).expect("an opening marker");
            let end = marked.find(CLOSE).expect("a closing marker") - OPEN.len();
            let code = marked.replacen(OPEN, "", 1).replacen(CLOSE, "", 1);
            let after = format!("{}undefined{}", &code[..start], &code[end..]);
            let mut map = EditMap::default();
            map.push(vec![Replaced {
                start,
                end,
                len: "undefined".len(),
                moved: Vec::new(),
            }]);
            let out = drop_dead_bindings(&code, after, name, &map);
            let golden_name = name.replacen(".ts", ".babel.ts", 1);
            let golden = std::fs::read_to_string(dir.join(&golden_name)).unwrap_or_else(|_| {
                panic!("{golden_name} missing: run tests/dce_parity/generate.mjs")
            });
            let (ours, theirs) = (normalized(&out, name), normalized(&golden, name));
            if ours != theirs {
                failures.push(format!("== {name}\n-- oj\n{ours}\n-- babel\n{theirs}"));
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {} differ from Babel:\n{}",
            failures.len(),
            names.len(),
            failures.join("\n")
        );
    }

    #[test]
    fn what_only_the_removed_code_used_goes_transitively() {
        let before = "import { getRequest } from \"@tanstack/react-start/server\";\n\
                      import { keep } from \"./keep\";\n\
                      const header = () => getRequest()?.headers.get(\"x\");\n\
                      function meta() { return header(); }\n\
                      export const a = keep(() => meta());\n";
        let out = dce(before, "() => meta()");
        for gone in ["getRequest", "header", "meta"] {
            assert!(!out.contains(gone), "{gone} left in:\n{out}");
        }
        assert!(out.contains("import { keep } from \"./keep\";"), "{out}");
    }

    // findRemovableBindings: a self-recursive helper the removed code was the
    // only user of goes, and the import only it used goes with it.
    #[test]
    fn a_self_recursive_helper_goes_with_its_import() {
        let before = "import { getRequest } from \"@tanstack/react-start/server\";\n\
                      function hdr(n: string, d = 0): string | null { return d > 2 ? null : getRequest()?.headers.get(n) ?? hdr(n, d + 1); }\n\
                      export const f = wrap(() => hdr(\"x\"));\n";
        let out = dce(before, "() => hdr(\"x\")");
        assert!(!out.contains("hdr") && !out.contains("getRequest"), "{out}");
    }

    #[test]
    fn helpers_that_only_call_each_other_go_together() {
        let before = "import { getRequest } from \"@tanstack/react-start/server\";\n\
                      const a = (n: number): unknown => (n ? b(n - 1) : null);\n\
                      const b = (n: number): unknown => a(n) ?? getRequest();\n\
                      export const f = wrap(() => a(3));\n";
        let out = dce(before, "() => a(3)");
        for gone in ["const a", "const b", "getRequest"] {
            assert!(!out.contains(gone), "{gone} left in:\n{out}");
        }
    }

    // A cycle something live still uses stays.
    #[test]
    fn a_cycle_a_live_binding_uses_stays() {
        let before = "const a = (n: number): unknown => (n ? b(n - 1) : null);\n\
                      const b = (n: number): unknown => a(n);\n\
                      export const live = () => b(1);\n\
                      export const f = wrap(() => a(3));\n";
        let out = dce(before, "() => a(3)");
        assert!(out.contains("const a") && out.contains("const b"), "{out}");
    }

    #[test]
    fn destructured_names_go_and_an_emptied_pattern_takes_its_declarator() {
        let before = "import * as S from \"@tanstack/react-start/server\";\n\
                      import { cfg } from \"./cfg\";\n\
                      const { getRequest } = S;\n\
                      const { host, port } = cfg;\n\
                      const [first, second] = list();\n\
                      export const f = wrap(() => getRequest() + port + first);\n\
                      export const g = host + second;\n";
        let out = dce(before, "() => getRequest() + port + first");
        assert!(!out.contains("getRequest") && !out.contains(" S;"), "{out}");
        assert!(!out.contains("@tanstack/react-start/server"), "{out}");
        assert!(out.contains("const { host } = cfg;"), "{out}");
        assert!(out.contains("const [, second] = list();"), "{out}");
    }

    // Babel's rest rule: with a rest element, the other properties stay (the
    // rest would gather them); a dead rest itself goes.
    #[test]
    fn a_rest_element_keeps_the_properties_before_it() {
        let before = "const { a, ...others } = obj;\n\
                      const { b, ...gone } = obj;\n\
                      export const f = wrap(() => a + gone.x);\n\
                      export const g = others + b;\n";
        let out = dce(before, "() => a + gone.x");
        assert!(out.contains("const { a, ...others } = obj;"), "{out}");
        assert!(out.contains("const { b } = obj;"), "{out}");
    }

    #[test]
    fn exports_reassigned_and_already_dead_bindings_stay() {
        let before = "import { side } from \"./side\";\n\
                      import \"./effect\";\n\
                      import { unusedFromStart } from \"./unused\";\n\
                      export function exported() { return 1; }\n\
                      let counter = 0;\n\
                      function bump() { counter = counter + 1; }\n\
                      function deadAlready() { return 2; }\n\
                      export const f = wrap(() => exported() + side() + counter);\n\
                      bump();\n";
        let out = dce(before, "() => exported() + side() + counter");
        assert!(out.contains("export function exported()"), "{out}");
        assert!(out.contains("let counter = 0;"), "reassigned: {out}");
        assert!(out.contains("import \"./effect\";"), "{out}");
        assert!(
            out.contains("unusedFromStart"),
            "dead before the edit: {out}"
        );
        assert!(
            out.contains("function deadAlready"),
            "dead before the edit: {out}"
        );
        assert!(!out.contains("import { side }"), "{out}");
    }

    // Babel's visitors reach every scope: a helper declared inside a factory
    // that only the removed code used goes, then the import only it used.
    #[test]
    fn a_nested_helper_only_the_removed_code_used_goes() {
        let before = "import { getRequest } from \"@tanstack/react-start/server\";\n\
                      export function makeFns() {\n\
                      \x20 const req = () => getRequest();\n\
                      \x20 function header() { return req(); }\n\
                      \x20 const kept = 1;\n\
                      \x20 return wrap(() => header(), kept);\n\
                      }\n";
        let out = dce(before, "() => header(), ");
        for gone in ["getRequest", "const req", "function header"] {
            assert!(!out.contains(gone), "{gone} left in:\n{out}");
        }
        assert!(out.contains("const kept = 1;"), "{out}");
    }

    #[test]
    fn nested_reassigned_loop_and_already_unused_bindings_stay() {
        let before = "export function f(xs: number[]) {\n\
                      \x20 let n = 0;\n\
                      \x20 n = n + 1;\n\
                      \x20 for (const x of xs) use(x);\n\
                      \x20 for (let i = 0; i < 2; i++) use(i);\n\
                      \x20 const unusedFromStart = 1;\n\
                      \x20 return wrap(() => n);\n\
                      }\n";
        let out = dce(before, "() => n");
        assert!(out.contains("let n = 0;"), "reassigned: {out}");
        assert!(out.contains("for (const x of xs)"), "{out}");
        assert!(out.contains("for (let i = 0;"), "{out}");
        assert!(out.contains("const unusedFromStart = 1;"), "{out}");
    }

    // A nested declaration that is an `if`'s whole consequent becomes an
    // empty block, as Babel's removal hooks replace it.
    #[test]
    fn a_nested_declaration_as_a_whole_body_becomes_an_empty_block() {
        let before = "export function f(x: boolean) {\n\
                      \x20 if (x) var a = 1;\n\
                      \x20 return wrap(() => a);\n\
                      }\n";
        let out = dce(before, "() => a");
        assert!(out.contains("if (x) {}"), "{out}");
    }

    #[test]
    fn an_import_keeps_its_live_specifiers() {
        let before = "import def, { a, b as c } from \"./m\";\n\
                      export const f = wrap(() => a + def);\n\
                      export const g = c;\n";
        let out = dce(before, "() => a + def");
        assert!(out.contains("import { b as c } from \"./m\";"), "{out}");
    }
}
