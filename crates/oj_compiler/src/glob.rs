// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::path::{Component, Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, CallExpression, Expression, ImportExpression, NewExpression,
    ObjectPropertyKind, Program, PropertyKey, Statement, TemplateLiteral,
};
use oxc_ast_visit::{walk, walk_mut, Visit, VisitMut};
use oxc_parser::Parser;
use oxc_span::{SourceType, Span};

use crate::meta_glob::{inject_query, split_postfix};

/// The app's `resolve.alias` as a glob pattern reaches it: Vite's
/// toAbsoluteGlob hands a pattern that is not `/`, `./`, `../` or `**`-led to
/// resolveId, where the alias plugin rewrites it. The rewritten pattern, or
/// `None` when no entry matches.
pub type GlobAlias<'a> = &'a (dyn Fn(&str) -> Option<String> + Sync);

/// No `resolve.alias`.
pub fn no_alias(_: &str) -> Option<String> {
    None
}

/// @rollup/plugin-alias over the `resolve.alias` list: the first entry that
/// takes the id (a string `find` as the id or a `find/` prefix, a RegExp as
/// it tests), see [`oj_resolver::alias`].
pub fn string_alias(entries: &[(String, String)], id: &str) -> Option<String> {
    oj_resolver::alias::first_rewrite(entries, id).map(|path| normalize_posix(&path))
}

/// Node's `path.posix.normalize`, as the native import-glob plugin
/// normalizes what the resolver answers (`path_posix::normalize`): runs of
/// `/` fold (an alias replacement ending in `/` ahead of a `/`-led pattern
/// tail gave `//`, which matches nothing), a `.` part goes, a `..` part
/// takes the part before it (and stays at the start of a relative path),
/// and a trailing `/` stays.
fn normalize_posix(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(&last) if last != ".." => {
                    parts.pop();
                }
                _ if absolute => {}
                _ => parts.push(".."),
            },
            other => parts.push(other),
        }
    }
    let mut out = String::with_capacity(path.len());
    if absolute {
        out.push('/');
    }
    out.push_str(&parts.join("/"));
    if out.is_empty() {
        out.push('.');
    }
    if trailing && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// Vite's virtual-module convention, as the native import-glob plugin reads
/// an importer's id: `virtual:`-led, NUL-led, or without any `/`. Such a
/// module's patterns resolve from the root and its entries import
/// root-relative (`/src/x.ts`) paths.
pub fn is_virtual_id(id: &str) -> bool {
    id.starts_with("virtual:") || id.starts_with('\0') || !id.contains('/')
}

/// The conditions Vite's client environment resolves a conditional
/// `imports` target with: its default `resolve.conditions` (`module`,
/// `browser`, and `development` or `production` by the mode) and the
/// `import` and `default` conditions of an ES import.
pub fn client_conditions(production: bool) -> [&'static str; 5] {
    [
        "module",
        "browser",
        if production {
            "production"
        } else {
            "development"
        },
        "import",
        "default",
    ]
}

/// A `#`-led pattern through the nearest package.json `imports` above
/// `importer_dir` (Vite's resolveSubpathImports for a glob, the native
/// resolve plugin's sub-imports pattern): the key that matches, exact or
/// with one `*`, maps the pattern onto its target, kept as a pattern (a
/// `*` in the pattern's tail stays), and a `./` target is absolute under
/// the package's directory. A conditional target is resolved with the
/// production client's conditions ([`client_conditions`]); see
/// [`subpath_imports_glob_with`] for another environment's. None when no
/// key takes it or the target is not a path of the package.
pub fn subpath_imports_glob(importer_dir: &Path, pattern: &str) -> Option<String> {
    subpath_imports_glob_with(importer_dir, pattern, &client_conditions(true))
}

/// [`subpath_imports_glob`] with the environment's `conditions`: a
/// conditional target's keys are walked in their own order and the first
/// that is one of them, or `default`, is taken (resolve.exports, as Vite's
/// resolver reads an `imports` map).
pub fn subpath_imports_glob_with(
    importer_dir: &Path,
    pattern: &str,
    conditions: &[&str],
) -> Option<String> {
    if !pattern.starts_with('#') {
        return None;
    }
    let (pkg_dir, imports) = nearest_package_imports(importer_dir)?;
    let target = subpath_imports_target(&imports, pattern, conditions)?;
    let rel = target.strip_prefix("./")?;
    Some(normalize_posix(&pkg_dir.join(rel).to_string_lossy()))
}

/// The nearest package.json with an `imports` map, walking up from `dir`.
fn nearest_package_imports(
    dir: &Path,
) -> Option<(PathBuf, serde_json::Map<String, serde_json::Value>)> {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        let file = d.join("package.json");
        if let Ok(text) = std::fs::read_to_string(&file) {
            if let Ok(serde_json::Value::Object(pkg)) =
                serde_json::from_str::<serde_json::Value>(&text)
            {
                if let Some(serde_json::Value::Object(imports)) = pkg.get("imports") {
                    return Some((d.to_path_buf(), imports.clone()));
                }
                // Node stops at the nearest package.json (no `imports`: unresolved).
                return None;
            }
        }
        cur = d.parent();
    }
    None
}

/// Node's PACKAGE_IMPORTS_RESOLVE over a pattern: an exact key, else the
/// longest `*` key whose prefix and suffix enclose the id, its target with
/// `*` filled. A conditional target's keys are walked in their order and
/// the first that is one of `conditions`, or `default`, is taken (nested
/// objects the same way, an array's first entry that resolves); a key that
/// is no condition of the environment is skipped whatever its order.
fn subpath_imports_target(
    imports: &serde_json::Map<String, serde_json::Value>,
    id: &str,
    conditions: &[&str],
) -> Option<String> {
    fn target_string(v: &serde_json::Value, conditions: &[&str]) -> Option<String> {
        match v {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Array(items) => items
                .iter()
                .find_map(|item| target_string(item, conditions)),
            serde_json::Value::Object(o) => o
                .iter()
                .filter(|(k, _)| *k == "default" || conditions.contains(&k.as_str()))
                .find_map(|(_, v)| target_string(v, conditions)),
            _ => None,
        }
    }
    let target_string = |v: &serde_json::Value| target_string(v, conditions);
    if let Some(v) = imports.get(id) {
        return target_string(v);
    }
    let mut best: Option<(usize, String)> = None;
    for (key, v) in imports {
        let Some((prefix, suffix)) = key.split_once('*') else {
            continue;
        };
        if suffix.contains('*') || id.len() < prefix.len() + suffix.len() {
            continue;
        }
        if !(id.starts_with(prefix) && id.ends_with(suffix)) {
            continue;
        }
        if best.as_ref().is_some_and(|(len, _)| *len >= prefix.len()) {
            continue;
        }
        let middle = &id[prefix.len()..id.len() - suffix.len()];
        if let Some(target) = target_string(v) {
            best = Some((prefix.len(), target.replace('*', middle)));
        }
    }
    best.map(|(_, t)| t)
}

/// `root` is the app root (Vite's `config.root`) that `/` patterns resolve
/// against; see [`expand`].
pub fn expand_source(source: &str, path: &Path, root: Option<&Path>) -> String {
    expand_source_aliased(source, path, root, &no_alias)
}

/// [`expand_source`] with the app's `resolve.alias`.
pub fn expand_source_aliased(
    source: &str,
    path: &Path,
    root: Option<&Path>,
    alias: GlobAlias,
) -> String {
    if !source.contains("import.meta.glob") {
        return source.to_string();
    }
    rewrite_source(source, path, |allocator, _, program| {
        expand(allocator, path, root, alias, program);
        true
    })
}

/// The `import.meta.glob` calls a module makes, resolved the way `expand`
/// resolves them (`<dir>/pages/*.tsx`, `<root>/src/*.ts`). The dev server's
/// watcher keeps their matchers per importer: a file created or deleted that
/// one matches changes what the glob expands to, so the importer is updated as
/// if it had been edited (Vite's importMetaGlob `hotUpdate`).
pub fn glob_patterns(source: &str, path: &Path, root: Option<&Path>) -> Vec<GlobCall> {
    glob_patterns_aliased(source, path, root, &no_alias)
}

/// [`glob_patterns`] with the app's `resolve.alias`.
pub fn glob_patterns_aliased(
    source: &str,
    path: &Path,
    root: Option<&Path>,
    alias: GlobAlias,
) -> Vec<GlobCall> {
    if !source.contains("import.meta.glob") {
        return Vec::new();
    }
    let allocator = Allocator::default();
    let Some(program) = parse_program(&allocator, source, path) else {
        return Vec::new();
    };
    let mut collector = PatternCollector {
        dir: path.parent().unwrap_or(path),
        root,
        alias,
        out: Vec::new(),
    };
    collector.visit_program(&program);
    collector.out
}

pub fn expand_new_url_asset_source(source: &str, path: &Path) -> String {
    if !source.contains("import.meta.url") {
        return source.to_string();
    }
    rewrite_source(source, path, |allocator, dir, program| {
        expand_new_url_asset(allocator, dir, program, source)
    })
}

pub fn expand_dynamic_import_vars_source(source: &str, path: &Path) -> String {
    if !has_dynamic_import(source) {
        return source.to_string();
    }
    rewrite_source(source, path, |allocator, dir, program| {
        expand_dynamic_import_vars(allocator, dir, program, source)
    })
}

/// Whether `code` may hold a dynamic import, as the native dynamic-import-vars
/// plugin decides which modules to parse (`has_dynamic_import`,
/// `/\bimport\s*[(/]/`): the word `import`, then whitespace, then `(` or a
/// `/` (a comment between the word and its parenthesis). `source.contains("import(")`
/// missed `import (` and `import /* x */ (`, which the plugin rewrites.
pub fn has_dynamic_import(code: &str) -> bool {
    let bytes = code.as_bytes();
    let mut from = 0;
    while let Some(found) = memchr::memmem::find(&bytes[from..], b"import") {
        let at = from + found;
        let word_before = at > 0 && {
            let prev = bytes[at - 1];
            prev.is_ascii_alphanumeric() || prev == b'_'
        };
        let mut after = at + "import".len();
        if !word_before {
            while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                after += 1;
            }
            if after < bytes.len() && (bytes[after] == b'(' || bytes[after] == b'/') {
                return true;
            }
        }
        from = after.max(at + 1);
    }
    false
}

/// Vite's dynamic-import-vars as `vite build` writes it (rolldown's native
/// `builtin:vite-dynamic-import-vars`, which Vite 8 runs in a build): a
/// variable import becomes
/// `__variableDynamicImportRuntimeHelper(import.meta.glob(..), \`..\`, n)`
/// and the helper's import ([`DYNAMIC_IMPORT_HELPER_ID`]) is prepended; the
/// glob call is left for the import-glob expansion that runs after, and a
/// template that matches no file is rewritten all the same (the helper
/// rejects at run time). An import the plugin leaves as written (no `./` or
/// `../` start, no file extension in the static part, a `*` in a literal, a
/// `/* @vite-ignore */` comment, an `http:`/`https:`/`data:` URL) is left
/// here too. The dev server keeps [`expand_dynamic_import_vars_source`]: it
/// expands globs first and has no helper module to serve.
///
/// The edit is spliced into the source as the plugin's MagicString splices
/// it: each rewritten `import(..)` is replaced where it stands and the
/// helper's import is prepended without a line break, so every other byte
/// of the module (whitespace, comments, quotes) is as written.
pub fn expand_dynamic_import_vars_vite_source(source: &str, path: &Path) -> String {
    expand_dynamic_import_vars_vite_source_aliased(source, path, &no_alias)
}

/// [`expand_dynamic_import_vars_vite_source`] with the app's `resolve.alias`:
/// a template whose static part an alias rewrites to an absolute path
/// (`import(\`@/pages/${n}.tsx\`)`) is expanded as the native plugin expands
/// it through the resolver, relative to the importer.
pub fn expand_dynamic_import_vars_vite_source_aliased(
    source: &str,
    path: &Path,
    alias: GlobAlias,
) -> String {
    if !has_dynamic_import(source) {
        return source.to_string();
    }
    let allocator = Allocator::default();
    let Some(program) = parse_program(&allocator, source, path) else {
        return source.to_string();
    };
    let mut v = DynImportVars {
        allocator: &allocator,
        dir: path.parent().unwrap_or(path),
        vite: true,
        alias,
        source,
        ignored: Vec::new(),
        changed: false,
        edits: Vec::new(),
    };
    Visit::visit_program(&mut v, &program);
    if v.edits.is_empty() {
        return source.to_string();
    }
    // The helper's id spelled with its NUL escaped (`"\0rolldown_…"`), the
    // same string value as the plugin's text, which carries the byte raw.
    let mut out = format!(
        "import __variableDynamicImportRuntimeHelper from \"\\0{}\";",
        DYNAMIC_IMPORT_HELPER_ID.trim_start_matches('\0')
    );
    out.reserve(source.len());
    let mut last = 0;
    for (start, end, text) in v.edits {
        out.push_str(&source[last..start]);
        out.push_str(&text);
        last = end;
    }
    out.push_str(&source[last..]);
    out
}

/// The id of rolldown's dynamic import helper module, which Vite's
/// dynamic-import-vars (native in a build) imports as
/// `__variableDynamicImportRuntimeHelper`; see [`DYNAMIC_IMPORT_HELPER_JS`].
pub const DYNAMIC_IMPORT_HELPER_ID: &str = "\0rolldown_dynamic_import_helper.js";

/// rolldown's dynamic import helper (`dynamic-import-helper.js`, which the
/// native plugin's `load` hook serves), text for text: given the glob's
/// object, the path the variables resolved to and the pattern's segment
/// count, the matching module's import, or a rejection naming the path.
pub const DYNAMIC_IMPORT_HELPER_JS: &str = r#"export default (glob, path, segments) => {
  const query = path.lastIndexOf('?');
  const v = glob[query === -1 || query < path.lastIndexOf('/') ? path : path.slice(0, query)];
  if (v) {
    return typeof v === 'function' ? v() : Promise.resolve(v);
  }
  return new Promise((_, reject) => {
    (typeof queueMicrotask === 'function' ? queueMicrotask : setTimeout)(
      reject.bind(
        null,
        new Error(
          'Unknown variable dynamic import: ' +
            path +
            (path.split('/').length !== segments
              ? '. Note that variables only represent file names one level deep.'
              : ''),
        ),
      ),
    );
  });
};
"#;

/// Parses `source` as the file at `path`, applies `rewrite` with the file's
/// directory, and prints the program when `rewrite` reports a change.
/// Unparsable or unchanged input comes back as is.
fn rewrite_source(
    source: &str,
    path: &Path,
    rewrite: impl for<'a> FnOnce(&'a Allocator, &Path, &mut Program<'a>) -> bool,
) -> String {
    let allocator = Allocator::default();
    let Some(mut program) = parse_program(&allocator, source, path) else {
        return source.to_string();
    };
    if rewrite(&allocator, path.parent().unwrap_or(path), &mut program) {
        oxc_codegen::Codegen::new().build(&program).code
    } else {
        source.to_string()
    }
}

fn parse_program<'a>(
    allocator: &'a Allocator,
    source: &'a str,
    path: &Path,
) -> Option<Program<'a>> {
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(allocator, source, source_type).parse();
    (!parsed.fatal_error).then_some(parsed.program)
}

/// Parses a synthesized expression into the arena.
fn parse_expr<'a>(allocator: &'a Allocator, source: &str) -> Option<Expression<'a>> {
    let source: &'a str = allocator.alloc_str(source);
    let parsed = Parser::new(allocator, source, SourceType::mjs()).parse();
    match parsed.program.body.into_iter().next() {
        Some(Statement::ExpressionStatement(es)) => Some(es.unbox().expression),
        _ => None,
    }
}

/// Parses the synthesized import statements and puts them, in order, at the
/// top of `program`.
fn prepend_hoisted<'a>(allocator: &'a Allocator, program: &mut Program<'a>, hoisted: &[String]) {
    let src: &'a str = allocator.alloc_str(&hoisted.join("\n"));
    let parsed = Parser::new(allocator, src, SourceType::mjs()).parse();
    for (i, stmt) in parsed.program.body.into_iter().enumerate() {
        program.body.insert(i, stmt);
    }
}

fn is_relative(spec: &str) -> bool {
    spec.starts_with("./") || spec.starts_with("../")
}

/// The glob a relative template literal with substitutions implies, each
/// `${...}` becoming `*` (`./img/${n}.png` -> `./img/*.png`).
fn template_glob(tpl: &TemplateLiteral) -> Option<String> {
    if tpl.expressions.is_empty() {
        return None;
    }
    let mut pattern = String::new();
    for (i, q) in tpl.quasis.iter().enumerate() {
        let piece = q.value.cooked.map_or(q.value.raw.as_str(), crate::lit_str);
        pattern.push_str(piece);
        if i < tpl.expressions.len() {
            pattern.push('*');
        }
    }
    is_relative(&pattern).then_some(pattern)
}

fn span_text(source: &str, span: Span) -> Option<&str> {
    source.get(span.start as usize..span.end as usize)
}

struct PatternCollector<'d> {
    dir: &'d Path,
    root: Option<&'d Path>,
    alias: GlobAlias<'d>,
    out: Vec<GlobCall>,
}

impl<'a> Visit<'a> for PatternCollector<'_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if is_import_meta_glob(call) {
            let patterns = call.arguments.first().and_then(collect_patterns);
            let opts = match call.arguments.get(1) {
                Some(arg) => collect_options(arg),
                None => Some(GlobOptions::default()),
            };
            if let Some(found) = patterns
                .zip(opts)
                .and_then(|(p, o)| GlobCall::resolve(&p, &o, self.dir, self.root, self.alias))
            {
                self.out.push(found);
            }
        }
        walk::walk_call_expression(self, call);
    }
}

/// One `import.meta.glob` call as Vite matches files against it: its patterns
/// resolved to absolute globs (`!`-led for negatives, path prefixes
/// glob-escaped, Vite's globsResolved) and the options its matchers and walk
/// take. The Start client bundler writes the same shape (glob-scopes.json).
#[derive(Clone, Debug, PartialEq)]
pub struct GlobCall {
    pub patterns: Vec<String>,
    pub exhaustive: bool,
    pub case_sensitive: bool,
}

impl GlobCall {
    /// Vite's toAbsoluteGlob over a call's patterns, with `base` applied.
    /// `None` when `base` is root-led and no root is known.
    fn resolve(
        patterns: &[String],
        opts: &GlobOptions,
        dir: &Path,
        root: Option<&Path>,
        alias: GlobAlias,
    ) -> Option<GlobCall> {
        let base_dir = match opts.base.as_deref() {
            Some(b) => Some(match b.strip_prefix('/') {
                Some(rest) => join_normalized(&escaped(root?), rest),
                None => join_normalized(&escaped(dir), b),
            }),
            None => None,
        };
        let dir = base_dir.unwrap_or_else(|| escaped(dir));
        let root = root.map(escaped);
        Some(GlobCall {
            patterns: patterns
                .iter()
                .filter_map(|p| absolute_glob(p, &dir, root.as_deref(), alias))
                .collect(),
            exhaustive: opts.exhaustive,
            case_sensitive: opts.case_sensitive,
        })
    }

    /// The shape glob-scopes.json holds (`{ patterns, exhaustive,
    /// caseSensitive }`); `None` when it is not one.
    pub fn from_json(v: &serde_json::Value) -> Option<GlobCall> {
        Some(GlobCall {
            patterns: v["patterns"]
                .as_array()?
                .iter()
                .map(|p| p.as_str().map(str::to_string))
                .collect::<Option<_>>()?,
            exhaustive: v["exhaustive"].as_bool().unwrap_or(false),
            case_sensitive: v["caseSensitive"].as_bool().unwrap_or(true),
        })
    }

    pub fn matcher(&self) -> GlobMatcher {
        GlobMatcher::new(self)
    }

    /// The files the call expands to, absolute and lexically normalized, in
    /// the order rolldown's native import-glob plugin (Vite 8's build) walks
    /// them: a walk from the patterns' common scan base (the plugin's
    /// `get_common_base`), each directory's entries sorted by file name and
    /// a directory's files where the directory stands (so `about/index.tsx`
    /// precedes `about.tsx`), kept where the matcher matches. Like the
    /// plugin's `walk_files`, the walk skips every dot-led entry and every
    /// `node_modules` below the base unless the call is exhaustive; the base
    /// itself may be either.
    pub fn files(&self) -> Vec<PathBuf> {
        self.files_from(None)
    }

    /// [`files`](Self::files) for a call made in the project at `root`
    /// (Vite's `config.root`): the walk starts at the patterns' common scan
    /// base, or at the root when they share none (the plugin's
    /// `get_common_base` answers the root then), so a pattern an alias
    /// takes outside the root matches nothing beside one inside it.
    pub fn files_in(&self, root: &Path) -> Vec<PathBuf> {
        self.files_from(Some(root))
    }

    /// The walk from the common base; with no root to fall back to, bases
    /// that share nothing are each walked on their own (every file a
    /// pattern matches lies under its base), never the filesystem's root.
    fn files_from(&self, root: Option<&Path>) -> Vec<PathBuf> {
        let matcher = self.matcher();
        let bases: Vec<String> = matcher.bases().map(str::to_string).collect();
        if bases.is_empty() {
            return Vec::new();
        }
        let starts: Vec<String> = match (common_base(&bases), root) {
            (Some(common), _) => vec![common],
            (None, Some(root)) => vec![slash(root)],
            (None, None) => bases,
        };
        let mut found = Vec::new();
        for start in &starts {
            walk_files(
                Path::new(start),
                self.exhaustive,
                &mut Vec::new(),
                &mut found,
            );
        }
        found
            .into_iter()
            .filter(|file| matcher.is_match(&slash(file)))
            .collect()
    }
}

/// A [`GlobCall`]'s matcher, as Vite's importMetaGlob builds one per call
/// (picomatch with `dot: !!exhaustive`, `nocase: !caseSensitive`,
/// `ignore: ['**/node_modules/**']` unless exhaustive, no extglobs): a file
/// matches when an affirmed pattern does and no negated one does. `*` and
/// `**` stop at a dot-led part the pattern does not spell, and a
/// `node_modules` part below the pattern's scan base is ignored.
#[derive(Debug)]
pub struct GlobMatcher {
    affirmed: Vec<Affirmed>,
    negated: globset::GlobSet,
    exhaustive: bool,
}

#[derive(Debug)]
struct Affirmed {
    glob: globset::GlobMatcher,
    /// pm.scan's base, unescaped: the literal directory the pattern starts in.
    base: String,
    pattern: String,
}

impl GlobMatcher {
    fn new(call: &GlobCall) -> GlobMatcher {
        let build = |p: &str| {
            globset::GlobBuilder::new(&picomatch_class_negation(p))
                .literal_separator(true)
                .backslash_escape(true)
                .empty_alternates(true)
                .case_insensitive(!call.case_sensitive)
                .build()
                .ok()
        };
        let mut affirmed = Vec::new();
        let mut negated = globset::GlobSetBuilder::new();
        for p in &call.patterns {
            match p.strip_prefix('!') {
                Some(neg) => {
                    if let Some(g) = build(neg) {
                        negated.add(g);
                    }
                }
                None => {
                    if let Some(g) = build(p) {
                        affirmed.push(Affirmed {
                            glob: g.compile_matcher(),
                            base: scan_base(p),
                            pattern: p.clone(),
                        });
                    }
                }
            }
        }
        GlobMatcher {
            affirmed,
            negated: negated
                .build()
                .unwrap_or_else(|_| globset::GlobSet::empty()),
            exhaustive: call.exhaustive,
        }
    }

    /// Vite's pluginFilter matcher for a string `filter.id` already joined to
    /// its cwd (`picomatch(glob, { dot: true })`): no `node_modules` ignore,
    /// dot-led parts matched. None for what picomatch reads there and
    /// globset cannot spell: an extglob (`@(..)`, `!(..)`, ...), a POSIX
    /// class (`[[:alpha:]]`), a brace range (`{1..3}`), a `[!..]` class
    /// (picomatch's set of `!` and the rest, globset's negation) or a leading
    /// `!` (picomatch's `**` skips `.` parts there, so `./x.js` escapes it).
    pub fn plugin_id_filter(glob: &str) -> Option<GlobMatcher> {
        if ["@(", "!(", "+(", "?(", "*(", "[[:", "[!"]
            .iter()
            .any(|x| glob.contains(x))
            || glob.starts_with('!')
            || has_brace_range(glob)
        {
            return None;
        }
        Some(GlobMatcher::new(&GlobCall {
            patterns: vec![glob.to_string()],
            exhaustive: true,
            case_sensitive: true,
        }))
    }

    /// The literal directories the affirmed patterns start in (picomatch's
    /// scan base of each): a file a pattern matches lives under one of them,
    /// so a watcher on these sees every file the call can expand to.
    pub fn bases(&self) -> impl Iterator<Item = &str> {
        self.affirmed.iter().map(|a| a.base.as_str())
    }

    /// Whether `file` (absolute, `/`-separated) is in the call's expansion.
    pub fn is_match(&self, file: &str) -> bool {
        let affirmed = self.affirmed.is_empty()
            || self.affirmed.iter().any(|a| {
                a.glob.is_match(file)
                    && (self.exhaustive || {
                        let rel = file
                            .strip_prefix(a.base.as_str())
                            .and_then(|r| r.strip_prefix('/'))
                            .unwrap_or(file);
                        !hidden_by_default(rel, &a.pattern)
                    })
            });
        affirmed && !self.negated.is_match(file)
    }
}

/// Whether a `{..}` group holds a `..` range, which picomatch expands.
fn has_brace_range(glob: &str) -> bool {
    glob.split('{')
        .skip(1)
        .any(|rest| rest.split('}').next().is_some_and(|g| g.contains("..")))
}

/// picomatch reads `[^...]` as a negated class, globset only `[!...]`.
fn picomatch_class_negation(pattern: &str) -> std::borrow::Cow<'_, str> {
    if pattern.contains("[^") {
        std::borrow::Cow::Owned(pattern.replace("[^", "[!"))
    } else {
        std::borrow::Cow::Borrowed(pattern)
    }
}

/// pm.scan's base: the pattern up to the last `/` before its first unescaped
/// glob character, unescaped. A pattern with none names a file, and its
/// directory is the base (Vite's getCommonBase reads a dotted last part so).
fn scan_base(pattern: &str) -> String {
    let mut last_slash = None;
    let mut chars = pattern.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '*' | '?' | '[' | '{' => break,
            '/' => last_slash = Some(i),
            _ => {}
        }
    }
    unescape(last_slash.map_or("", |i| &pattern[..i]))
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A literal path as a glob prefix: Vite's globSafePath (tinyglobby
/// escapePath), so a `[id]` or `(group)` directory matches itself.
/// `path` as a glob's literal prefix: its glob syntax escaped, so a
/// directory named `app [v2]` or `{work}` matches itself.
pub fn escape_glob_path(path: &Path) -> String {
    escaped(path).to_string_lossy().into_owned()
}

fn escaped(path: &Path) -> PathBuf {
    let mut out = String::new();
    for c in slash(path).chars() {
        if matches!(
            c,
            '*' | '?' | '[' | ']' | '{' | '}' | '(' | ')' | '!' | '\\'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    PathBuf::from(out)
}

/// The native import-glob plugin's `get_common_base` over the affirmed
/// patterns' scan bases: the longest directory every base is or lies under.
/// None when they share no part (the plugin walks from the project root
/// then; an earlier oj walked from `/`).
fn common_base(bases: &[String]) -> Option<String> {
    let first = bases.first()?;
    let parts: Vec<&str> = first.split('/').collect();
    let mut common = String::new();
    for i in 0..parts.len() {
        let candidate = parts[..=i].join("/");
        if bases
            .iter()
            .all(|b| *b == candidate || b.starts_with(&format!("{candidate}/")))
        {
            common = candidate;
        } else {
            break;
        }
    }
    (!common.is_empty()).then_some(common)
}

/// The native import-glob plugin's `walk_files`: `dir`'s entries by file
/// name (walkdir's `sort_by(file_name)`), a directory walked where it
/// stands, and below the walk's root neither a dot-led entry nor
/// `node_modules` unless `exhaustive` (its `filter_entry`). A symlinked
/// directory is walked where the link stands, its files under the link's
/// path (the plugin's `follow_link` opens a walk per link), unless it leads
/// back into a directory the walk is inside (walkdir's loop check, the
/// plugin's `walked` pairs): `chain` holds the canonical directories of
/// the descent.
fn walk_files(dir: &Path, exhaustive: bool, chain: &mut Vec<PathBuf>, out: &mut Vec<PathBuf>) {
    let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if chain.iter().any(|walked| walked.starts_with(&canonical)) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    chain.push(canonical);
    for entry in entries {
        let name = entry.file_name();
        if !exhaustive && (name.as_encoded_bytes().first() == Some(&b'.') || name == "node_modules")
        {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            walk_files(&path, exhaustive, chain, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
    chain.pop();
}

/// Expands every literal `import.meta.glob` in the module at `importer`, as
/// Vite's importMetaGlob does: `./` and `../` patterns resolve from the
/// importer's directory and `/` ones from `root` (`None`: no root is known,
/// and a `/` pattern matches nothing). Import specifiers are always relative
/// to the importer; keys are too when every pattern is relative, and
/// root-absolute (`/src/x.ts`) otherwise.
pub fn expand<'a>(
    allocator: &'a Allocator,
    importer: &Path,
    root: Option<&Path>,
    alias: GlobAlias,
    program: &mut Program<'a>,
) {
    let mut expander = GlobExpander {
        allocator,
        importer,
        dir: importer.parent().unwrap_or(importer),
        root,
        alias,
        hoisted: Vec::new(),
        uid: 0,
    };
    expander.visit_program(program);
    if !expander.hoisted.is_empty() {
        prepend_hoisted(allocator, program, &expander.hoisted);
    }
}

struct GlobExpander<'a, 'd> {
    allocator: &'a Allocator,
    importer: &'d Path,
    dir: &'d Path,
    root: Option<&'d Path>,
    alias: GlobAlias<'d>,
    hoisted: Vec<String>,
    uid: usize,
}

struct GlobOptions {
    eager: bool,
    import: Option<String>,
    query: String,
    /// Vite's `base`: globs resolve against, and keys are relative to, this
    /// directory (`./x` / `../x` from the importer, `/x` from the root).
    base: Option<String>,
    /// Vite's `exhaustive`: also match dotfiles and `node_modules`.
    exhaustive: bool,
    /// Vite's `caseSensitive` (default true): false matches with nocase.
    case_sensitive: bool,
}

impl Default for GlobOptions {
    fn default() -> Self {
        GlobOptions {
            eager: false,
            import: None,
            query: String::new(),
            base: None,
            exhaustive: false,
            case_sensitive: true,
        }
    }
}

impl GlobOptions {
    /// The named export to pick, or None for the whole namespace (`"*"`).
    fn named_import(&self) -> Option<&str> {
        self.import.as_deref().filter(|name| *name != "*")
    }
}

/// `to` as an import specifier relative to `from_dir` (`./x` or `../x`),
/// both lexical paths under the same root.
fn relative_spec(from_dir: &Path, to: &Path) -> String {
    let from: Vec<_> = from_dir.components().collect();
    let to_parts: Vec<_> = to.components().collect();
    let common = from
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = String::new();
    for _ in common..from.len() {
        out.push_str("../");
    }
    if out.is_empty() {
        out.push_str("./");
    }
    let rest: Vec<String> = to_parts[common..]
        .iter()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    out.push_str(&rest.join("/"));
    out
}

/// `dir/rel` normalized lexically (`.` and `..` folded); `rel` is relative.
fn join_normalized(dir: &Path, rel: &str) -> PathBuf {
    let mut out = normalize(dir);
    for c in Path::new(rel).components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            other => out.push(other),
        }
    }
    out
}

/// `path` with `.` and `..` folded lexically.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Vite's toAbsoluteGlob for one pattern of a call made from `importer_dir`:
/// `/x` is project-root relative, `./x` and `../x` resolve against the
/// importer's directory or, with `base`, against that base (itself
/// root-relative when it starts with `/`), a `!**` negation stays as written,
/// anything else goes through the app's `alias` (Vite hands it to resolveId)
/// and, when no alias makes it absolute, joins the importer's directory. Path prefixes are glob-escaped (Vite's
/// globSafePath), so a `(group)` or `[id]` directory matches literally. Like
/// oj's dev server, a positive `**` pattern walks from the root, where Vite
/// walks from `/`.
pub fn to_absolute_glob(
    pattern: &str,
    importer_dir: &Path,
    root: &Path,
    base: Option<&str>,
    alias: GlobAlias,
) -> String {
    let (pre, glob) = match pattern.strip_prefix('!') {
        Some(rest) => ("!", rest),
        None => ("", pattern),
    };
    let safe_root = escaped(root);
    let safe_dir = escaped(importer_dir);
    let dir = match base {
        Some(b) => match b.strip_prefix('/') {
            Some(rest) => join_normalized(&safe_root, rest),
            None => join_normalized(&safe_dir, b),
        },
        None => safe_dir.clone(),
    };
    let joined = if let Some(rest) = glob.strip_prefix('/') {
        join_normalized(&safe_root, rest)
    } else if let Some(rest) = glob.strip_prefix("./") {
        join_normalized(&dir, rest)
    } else if glob.starts_with("../") {
        join_normalized(&dir, glob)
    } else if glob.starts_with("**") {
        if pre.is_empty() {
            join_normalized(&safe_root, glob)
        } else {
            return format!("{pre}{glob}");
        }
    } else if let Some(aliased) = aliased_glob(glob, alias) {
        return format!("{pre}{aliased}");
    } else {
        join_normalized(&safe_dir, glob)
    };
    format!("{pre}{}", joined.to_string_lossy())
}

/// The native import-glob plugin's `needs_resolve`: a pattern that is not
/// `/`, `**`, `./` or `../`-led goes through the resolver (here, the app's
/// alias), and the call is left as written when that resolves nothing.
pub(crate) fn glob_needs_resolve(glob: &str) -> bool {
    !(glob.starts_with('/')
        || glob.starts_with("**")
        || glob.starts_with("./")
        || glob.starts_with("../"))
}

/// A pattern the app's alias rewrites to an absolute path, with only that
/// path's static part escaped: Vite's globSafeResolvedPath walks both strings
/// back to their first difference and keeps the user's glob suffix as written.
pub(crate) fn aliased_glob(pattern: &str, alias: GlobAlias) -> Option<String> {
    let resolved = alias(pattern)?;
    if !Path::new(&resolved).is_absolute() {
        return None;
    }
    let same = resolved
        .bytes()
        .rev()
        .zip(pattern.bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let split = resolved.len() - same;
    let (head, tail) = (&resolved[..split], &resolved[split..]);
    Some(format!(
        "{}{tail}",
        escaped(Path::new(head)).to_string_lossy()
    ))
}

/// `to` as an import specifier relative to `from_dir`: `./x` inside it,
/// `../x` above it.
pub fn relative_import(from_dir: &Path, to: &Path) -> String {
    relative_spec(&normalize(from_dir), &normalize(to))
}

/// Vite's toAbsoluteGlob: a `/` pattern joins the root, `./` and `../` ones
/// the directory they are relative to (the importer's, or `base`'s), and a
/// `**` one is matched from the root as it stands, and anything else is what
/// the app's alias rewrites it to. `None` for a root-led pattern without a
/// root, or one no alias turns into an absolute path (a bare package path).
fn absolute_glob(
    pattern: &str,
    dir: &Path,
    root: Option<&Path>,
    alias: GlobAlias,
) -> Option<String> {
    let (pre, pattern) = match pattern.strip_prefix('!') {
        Some(p) => ("!", p),
        None => ("", pattern),
    };
    let abs = if let Some(rest) = pattern.strip_prefix('/') {
        join_normalized(root?, rest)
    } else if pattern.starts_with("**") {
        join_normalized(root?, pattern)
    } else if pattern.starts_with("./") || pattern.starts_with("../") {
        join_normalized(dir, pattern)
    } else {
        return aliased_glob(pattern, alias).map(|a| format!("{pre}{a}"));
    };
    // Not `slash`: the prefix is already `/`-separated, and its backslashes
    // are glob escapes.
    Some(format!("{pre}{}", abs.to_string_lossy()))
}

/// Vite's resolvePaths key for `file` outside `base`: relative to the root,
/// `/`-led unless it climbs out of it.
fn root_key(root: &Path, file: &Path) -> String {
    let rel = relative_spec(root, file);
    match rel.strip_prefix("./") {
        Some(inside) => format!("/{inside}"),
        None => rel,
    }
}

impl<'a> GlobExpander<'a, '_> {
    fn build_replacement(&mut self, args: &[Argument<'a>]) -> Option<String> {
        let patterns = collect_patterns(args.first()?)?;
        let opts = match args.get(1) {
            Some(arg) => collect_options(arg)?,
            None => GlobOptions::default(),
        };

        // Vite's importMetaGlob resolvePaths: with `base`, globs resolve
        // against and keys are relative to the base directory; without it,
        // keys are importer-relative when every pattern is relative and
        // root-absolute otherwise. Import specifiers are importer-relative.
        let base_dir = match opts.base.as_deref() {
            Some(b) => Some(match b.strip_prefix('/') {
                Some(rest) => join_normalized(self.root?, rest),
                None => join_normalized(self.dir, b),
            }),
            None => None,
        };
        let is_relative = patterns
            .iter()
            .all(|p| p.starts_with('.') || p.starts_with('!'));
        let mut entries: Vec<String> = Vec::new();
        let files = GlobCall::resolve(&patterns, &opts, self.dir, self.root, self.alias)?
            .files_from(self.root);
        let importer = normalize(self.importer);
        for file in files.into_iter().filter(|f| *f != importer) {
            let import_path = relative_spec(self.dir, &file);
            let key = match (&base_dir, self.root) {
                (Some(b), _) => relative_spec(b, &file),
                (None, _) if is_relative => import_path.clone(),
                (None, Some(root)) => root_key(root, &file),
                (None, None) => import_path.clone(),
            };
            let spec = format!("{import_path}{}", opts.query);
            let value = self.entry_value(&spec, &opts);
            entries.push(format!("{key:?}: {value}"));
        }
        Some(format!("({{{}}})", entries.join(", ")))
    }

    /// One map value: a hoisted import binding when eager, else a lazy loader.
    fn entry_value(&mut self, spec: &str, opts: &GlobOptions) -> String {
        let import = opts.named_import();
        if !opts.eager {
            return match import {
                Some(name) => format!("() => import({spec:?}).then((m) => m[{name:?}])"),
                None => format!("() => import({spec:?})"),
            };
        }
        let ident = format!("__oj_glob_{}", self.uid);
        self.uid += 1;
        self.hoisted.push(match import {
            Some(name) => format!("import {{ {name} as {ident} }} from {spec:?};"),
            None => format!("import * as {ident} from {spec:?};"),
        });
        ident
    }
}

impl<'a> VisitMut<'a> for GlobExpander<'a, '_> {
    fn visit_expression(&mut self, expr: &mut Expression<'a>) {
        let replacement = match &*expr {
            Expression::CallExpression(call) if is_import_meta_glob(call) => {
                self.build_replacement(&call.arguments)
            }
            _ => None,
        };
        if let Some(new_expr) = replacement.and_then(|r| parse_expr(self.allocator, &r)) {
            *expr = new_expr;
            return;
        }
        walk_mut::walk_expression(self, expr);
    }
}

pub fn expand_dynamic_import_vars<'a>(
    allocator: &'a Allocator,
    dir: &Path,
    program: &mut Program<'a>,
    source_text: &str,
) -> bool {
    let mut v = DynImportVars {
        allocator,
        dir,
        vite: false,
        alias: &no_alias,
        source: source_text,
        ignored: Vec::new(),
        changed: false,
        edits: Vec::new(),
    };
    VisitMut::visit_program(&mut v, program);
    v.changed
}

/// Rewrites `new URL("./asset", import.meta.url)` into a hoisted `?url` asset
/// import referenced in place, so the asset flows through oj's normal asset
/// pipeline (Vite's asset-import-meta-url). A template literal
/// (`new URL(\`./img/${name}.png\`, import.meta.url)`) becomes a lookup over
/// the files matching its glob, falling back to the original url; and
/// `new Worker(new URL("./w.ts", import.meta.url), ...)` becomes a
/// `?worker&url` import so the worker is bundled as its own chunk (Vite's
/// worker-import-meta-url). Returns whether anything changed.
pub fn expand_new_url_asset<'a>(
    allocator: &'a Allocator,
    dir: &Path,
    program: &mut Program<'a>,
    source: &str,
) -> bool {
    let mut v = NewUrlAsset {
        allocator,
        dir,
        source,
        hoisted: Vec::new(),
        uid: 0,
    };
    v.visit_program(program);
    if v.hoisted.is_empty() {
        return false;
    }
    prepend_hoisted(allocator, program, &v.hoisted);
    true
}

/// An expression without its TS wrappers and parentheses (`x as const`,
/// `x satisfies T`, `x!`, `<T>x`, `(x)`).
fn strip_ts<'b, 'a>(mut e: &'b Expression<'a>) -> &'b Expression<'a> {
    loop {
        e = match e {
            Expression::TSAsExpression(x) => &x.expression,
            Expression::TSSatisfiesExpression(x) => &x.expression,
            Expression::TSNonNullExpression(x) => &x.expression,
            Expression::TSTypeAssertion(x) => &x.expression,
            Expression::ParenthesizedExpression(x) => &x.expression,
            _ => return e,
        };
    }
}

struct NewUrlAsset<'a, 'd, 's> {
    allocator: &'a Allocator,
    dir: &'d Path,
    source: &'s str,
    hoisted: Vec<String>,
    uid: usize,
}

enum UrlSpec {
    /// `new URL("./a.png", import.meta.url)`
    Literal(String),
    /// `new URL(\`./img/${n}.png\`, import.meta.url)`: the glob it implies and
    /// the template's source text.
    Template { pattern: String, arg: String },
}

impl<'a> NewUrlAsset<'a, '_, '_> {
    fn is_import_meta_url(arg: &Argument<'a>) -> bool {
        match arg.as_expression() {
            Some(Expression::StaticMemberExpression(m)) => {
                m.property.name == "url" && matches!(&m.object, Expression::ImportMeta(_))
            }
            _ => false,
        }
    }

    fn asset_spec(&self, n: &NewExpression<'a>) -> Option<UrlSpec> {
        let Expression::Identifier(id) = &n.callee else {
            return None;
        };
        if id.name != "URL" || n.arguments.len() != 2 || !Self::is_import_meta_url(&n.arguments[1])
        {
            return None;
        }
        match n.arguments[0].as_expression()? {
            Expression::StringLiteral(spec) => {
                let spec = crate::lit_str(spec.value);
                is_relative(spec).then(|| UrlSpec::Literal(spec.to_string()))
            }
            Expression::TemplateLiteral(tpl) => {
                let pattern = template_glob(tpl)?;
                let arg = span_text(self.source, tpl.span)?.to_string();
                Some(UrlSpec::Template { pattern, arg })
            }
            _ => None,
        }
    }

    /// `new Worker(new URL("./w.ts", import.meta.url), opts)` (or SharedWorker):
    /// the worker entry, to import as `?worker&url`.
    fn worker_url_spec(&self, n: &NewExpression<'a>) -> Option<(String, &'static str)> {
        let Expression::Identifier(id) = &n.callee else {
            return None;
        };
        let kind = match id.name.as_str() {
            "Worker" => "worker",
            "SharedWorker" => "sharedworker",
            _ => return None,
        };
        let Expression::NewExpression(url) = n.arguments.first()?.as_expression()? else {
            return None;
        };
        match self.asset_spec(url)? {
            UrlSpec::Literal(spec) => Some((spec, kind)),
            UrlSpec::Template { .. } => None,
        }
    }

    /// Vite's getWorkerType for a worker constructor, on the options as the
    /// TS transform leaves them (`{ type: "module" } as const` is static):
    /// `classic` with no options, `ignore` when the text after the URL's comma
    /// holds `/* @vite-ignore */`, else the last static `type` of `module` or
    /// `classic`, and `classic` otherwise. Vite rejects options that are not
    /// static; oj takes them as `classic`.
    fn worker_type(&self, n: &NewExpression<'a>) -> &'static str {
        let first_end = oxc_span::GetSpan::span(&n.arguments[0]).end as usize;
        // The text up to the constructor's closing paren.
        let call_end = (n.span.end as usize).saturating_sub(1);
        let tail = self.source.get(first_end..call_end).unwrap_or("");
        // Vite's `clean.indexOf(',')`: a comma inside a comment is not one.
        let Some(comma) = crate::meta_glob::strip_literals(tail).find(',') else {
            return "classic";
        };
        static IGNORE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let ignore = IGNORE.get_or_init(|| regex::Regex::new(r"/\*\s*@vite-ignore\s*\*/").unwrap());
        if ignore.is_match(&tail[comma + 1..]) {
            return "ignore";
        }
        let Some(Expression::ObjectExpression(obj)) = n
            .arguments
            .get(1)
            .and_then(|o| o.as_expression())
            .map(strip_ts)
        else {
            return "classic";
        };
        let mut found = "classic";
        for prop in &obj.properties {
            let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(p) = prop else {
                continue;
            };
            if !p
                .key
                .static_name()
                .is_some_and(|name| name.as_str() == Some("type"))
            {
                continue;
            }
            let value = match strip_ts(&p.value) {
                Expression::StringLiteral(s) => Some(crate::lit_str(s.value)),
                // A substitution-free template is as static as a string.
                Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
                    let span = t.span;
                    self.source
                        .get(span.start as usize + 1..(span.end as usize).saturating_sub(1))
                }
                _ => None,
            };
            // The last key wins, as in the evaluated object.
            found = if value == Some("module") {
                "module"
            } else {
                "classic"
            };
        }
        found
    }

    /// Hoists `import <ident> from "<spec>"` and returns the fresh binding.
    fn hoist_import(&mut self, prefix: &str, spec: String) -> String {
        let ident = format!("{prefix}_{}", self.uid);
        self.uid += 1;
        self.hoisted.push(format!("import {ident} from {spec:?};"));
        ident
    }

    /// Points a worker constructor's URL argument at a hoisted `?worker&url`
    /// import. Returns false when `n` is not such a constructor.
    fn rewrite_worker(&mut self, n: &mut NewExpression<'a>) -> bool {
        let Some((spec, kind)) = self.worker_url_spec(n) else {
            return false;
        };
        // `worker_type` (oj's own) carries the options' worker type to the URL
        // module, which names the file `?worker_file&type=<type>`.
        let worker_type = self.worker_type(n);
        let ident = self.hoist_import(
            "__oj_worker",
            format!("{spec}?{kind}&url&worker_type={worker_type}"),
        );
        if let Some(url_expr) = parse_expr(self.allocator, &ident) {
            if let Some(first) = n.arguments.first_mut() {
                *first = Argument::from(url_expr);
            }
        }
        // The remaining arguments (worker options) are visited as usual.
        for arg in n.arguments.iter_mut().skip(1) {
            if let Some(e) = arg.as_expression_mut() {
                walk_mut::walk_expression(self, e);
            }
        }
        true
    }

    /// Replacement source for an asset `new URL(...)`, hoisting its imports.
    /// None for a template that matches no file (left untouched).
    fn asset_replacement(&mut self, spec: UrlSpec) -> Option<String> {
        match spec {
            UrlSpec::Literal(spec) => {
                // The url's own query goes after `url` and its hash back on the
                // result, so neither gets lost in the asset lookup. A query
                // that names a kind (`?raw`) must not win over `url`.
                let (url, hash) = spec.split_at(spec.find('#').unwrap_or(spec.len()));
                let (file, query) = split_postfix(url);
                let import = if has_special_query_param(query) {
                    format!("{url}?url")
                } else if !hash.is_empty() && file.ends_with(".svg") && !query.contains("inline") {
                    // Vite's shouldInlineByDefault: an svg with a hash stays a
                    // file, since `<use>` draws nothing from a data url.
                    inject_query(file, query, "url&no-inline")
                } else {
                    inject_query(file, query, "url")
                };
                let ident = self.hoist_import("__oj_url", import);
                Some(if hash.is_empty() {
                    format!("new URL({ident}, import.meta.url)")
                } else {
                    format!("new URL({ident} + {hash:?}, import.meta.url)")
                })
            }
            UrlSpec::Template { pattern, arg } => {
                let matches = template_matches(self.dir, &pattern);
                if matches.is_empty() {
                    return None;
                }
                let entries: Vec<String> = matches
                    .iter()
                    .map(|key| {
                        let ident = self.hoist_import("__oj_url", format!("{key}?url"));
                        format!("{key:?}: {ident}")
                    })
                    .collect();
                // Unmatched at runtime: keep the original url, as Vite does.
                Some(format!(
                    "new URL((function (p) {{ var m = {{{}}}; return m[p] ?? p; }})({arg}), import.meta.url)",
                    entries.join(", ")
                ))
            }
        }
    }
}

impl<'a> VisitMut<'a> for NewUrlAsset<'a, '_, '_> {
    fn visit_expression(&mut self, expr: &mut Expression<'a>) {
        if let Expression::NewExpression(n) = &mut *expr {
            if self.rewrite_worker(n) {
                return;
            }
        }
        let replacement = match &*expr {
            Expression::NewExpression(n) => self
                .asset_spec(n)
                .and_then(|spec| self.asset_replacement(spec)),
            _ => None,
        };
        if let Some(rep) = replacement {
            if let Some(e) = parse_expr(self.allocator, &rep) {
                *expr = e;
            }
            return;
        }
        walk_mut::walk_expression(self, expr);
    }
}

/// The dev server's form (`vite` unset) switches over the files the template
/// matches, resolved here from `dir`, the importer's directory; the build's
/// form (`vite` set) is rolldown's native plugin's.
struct DynImportVars<'a, 'd, 's> {
    allocator: &'a Allocator,
    dir: &'d Path,
    vite: bool,
    alias: GlobAlias<'d>,
    source: &'s str,
    /// The starts of the tokens a `/* @vite-ignore */` comment leads
    /// (oxc's `Comment::attached_to`): a template so marked is left alone,
    /// as the native plugin's `vite_ignored_starts` leaves it.
    ignored: Vec<u32>,
    changed: bool,
    /// The build form's edits, as `(start, end, replacement)` over the
    /// source, in order: the native plugin's MagicString updates.
    edits: Vec<(usize, usize, String)>,
}

impl DynImportVars<'_, '_, '_> {
    fn note_ignored(&mut self, program: &Program<'_>) {
        self.ignored = program
            .comments
            .iter()
            .filter(|comment| comment.is_vite())
            .map(|comment| comment.attached_to)
            .collect();
    }
}

/// The build form as source edits: each `import(..)` the plugin rewrites is
/// noted with its replacement, and nothing inside it is visited (the plugin
/// stops at a rewritten import).
impl<'a> Visit<'a> for DynImportVars<'a, '_, '_> {
    fn visit_expression(&mut self, expr: &Expression<'a>) {
        if let Expression::ImportExpression(imp) = expr {
            if let Some(text) = self.build(imp) {
                self.edits
                    .push((imp.span.start as usize, imp.span.end as usize, text));
                return;
            }
        }
        walk::walk_expression(self, expr);
    }

    fn visit_program(&mut self, program: &Program<'a>) {
        self.note_ignored(program);
        walk::walk_program(self, program);
    }
}

/// rolldown's `dynamic_import_to_glob::should_ignore`: a URL is no file.
fn dynamic_import_should_ignore(glob: &str) -> bool {
    ["data:", "http:", "https:"]
        .iter()
        .any(|protocol| glob.starts_with(protocol))
}

/// rolldown's `has_special_query_param`: a query that asks for a string (or
/// a worker constructor) rather than a module, whose glob entries import the
/// namespace (`import: "*"`).
fn has_special_query_param(query: &str) -> bool {
    if query.len() < 2 {
        return false;
    }
    query[1..]
        .split('&')
        .any(|param| ["raw", "sharedworker", "url", "worker"].contains(&param))
}

/// rolldown's `to_valid_glob`: the glob must start with `./` or `../` and
/// its static part must carry a file extension (the plugin warns and leaves
/// the import otherwise: `None`), and `?`, `[`, `]`, `{` and `}` are escaped
/// as one-character classes (`[?]`).
fn to_valid_dynamic_import_glob(glob: &str) -> Option<String> {
    if !glob.starts_with("./") && !glob.starts_with("../") {
        return None;
    }
    Path::new(glob).extension()?;
    let mut escaped = String::with_capacity(glob.len());
    for c in glob.chars() {
        match c {
            '?' | '[' | ']' | '{' | '}' => {
                escaped.push('[');
                escaped.push(c);
                escaped.push(']');
            }
            c => escaped.push(c),
        }
    }
    Some(escaped)
}

/// rolldown's `template_literal_to_glob` (ported from
/// @rollup/plugin-dynamic-import-vars): the quasis' cooked text, each
/// substitution as [`dynamic_import_expr_glob`] reads it. `None` where the
/// plugin errors and leaves the import: an invalid escape, a `*` in a
/// literal, a binary operator other than `+`.
fn template_literal_to_glob(tpl: &TemplateLiteral, out: &mut String) -> Option<()> {
    for (i, q) in tpl.quasis.iter().enumerate() {
        let cooked = crate::lit_str(q.value.cooked?);
        if cooked.contains('*') {
            return None;
        }
        out.push_str(cooked);
        if let Some(expr) = tpl.expressions.get(i) {
            dynamic_import_expr_glob(expr, out)?;
        }
    }
    Some(())
}

/// rolldown's `expr_to_glob`: a nested template, a `.concat(..)` call and a
/// `+` concatenation are evaluated, a string literal is itself, and anything
/// else is one `*`.
fn dynamic_import_expr_glob(expr: &Expression, out: &mut String) -> Option<()> {
    match expr {
        Expression::TemplateLiteral(tpl) => template_literal_to_glob(tpl, out),
        Expression::CallExpression(call) => {
            if let Expression::StaticMemberExpression(member) = &call.callee {
                if member.property.name == "concat" {
                    dynamic_import_expr_glob(&member.object, out)?;
                    for arg in &call.arguments {
                        match arg.as_expression() {
                            Some(arg) => dynamic_import_expr_glob(arg, out)?,
                            None => out.push('*'),
                        }
                    }
                    return Some(());
                }
            }
            out.push('*');
            Some(())
        }
        Expression::BinaryExpression(bin) => {
            if bin.operator != oxc_ast::ast::BinaryOperator::Addition {
                return None;
            }
            dynamic_import_expr_glob(&bin.left, out)?;
            dynamic_import_expr_glob(&bin.right, out)
        }
        Expression::StringLiteral(s) => {
            let s = crate::lit_str(s.value);
            if s.contains('*') {
                return None;
            }
            out.push_str(s);
            Some(())
        }
        _ => {
            out.push('*');
            Some(())
        }
    }
}

/// rolldown's `to_string_literal`: `s` in double quotes, with `\n`, `\r`,
/// `\` and `"` escaped.
fn js_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// rolldown's `escape_string_for_template_literal`: `\`, `` ` `` and `$`
/// escaped, a carriage return as `\r`.
fn escape_for_template_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '`' | '$' => {
                out.push('\\');
                out.push(c);
            }
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

/// rolldown's `relative_path_as_js_specifier`: `target` relative to `base`
/// as a JS specifier, both normalized lexically: `.` for `base` itself,
/// `..`/`../x` above it, `./x` below it.
fn relative_js_specifier(target: &Path, base: &Path) -> String {
    let target = normalize(target);
    let base = normalize(base);
    let t: Vec<_> = target.components().collect();
    let b: Vec<_> = base.components().collect();
    let common = t.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<String> = vec!["..".to_string(); b.len() - common];
    parts.extend(
        t[common..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned()),
    );
    if parts.is_empty() {
        return ".".to_string();
    }
    let slash = parts.join("/");
    if slash == ".." || slash.starts_with("../") {
        slash
    } else {
        format!("./{slash}")
    }
}

impl<'a> DynImportVars<'a, '_, '_> {
    fn build(&self, imp: &ImportExpression<'a>) -> Option<String> {
        let Expression::TemplateLiteral(tpl) = &imp.source else {
            return None;
        };
        // Respects @vite-ignore comment (e.g., import(/* @vite-ignore */ `..`))
        if self.ignored.contains(&tpl.span.start) || tpl.expressions.is_empty() {
            return None;
        }
        if self.vite {
            return self.build_vite(tpl);
        }
        let pattern = template_glob(tpl)?;
        let arg = span_text(self.source, tpl.span)?;
        let matches = template_matches(self.dir, &pattern);
        if matches.is_empty() {
            return None;
        }
        let cases: String = matches
            .iter()
            .map(|key| format!("case {key:?}: return import({key:?});"))
            .collect();
        Some(format!(
            "(function (p) {{ switch (p) {{ {cases}default: return Promise.reject(new Error(\"Unknown variable dynamic import: \" + p)); }} }})({arg})"
        ))
    }

    /// The native plugin's `rewrite_variable_dynamic_import` and `rewrite`:
    /// the template's glob (a `**` collapsed to `*`, a query after the last
    /// `/` split off into the glob call's options), the runtime pattern (the
    /// static prefix normalized against the importer's directory, the rest of
    /// the template as written) and the glob's segment count. A relative glob
    /// is taken as is; an aliased one (`@/pages/*.tsx`) is what the alias
    /// makes of it, relative to the importer, as the plugin's resolver hands
    /// it back. `None` leaves the import as written.
    fn build_vite(&self, tpl: &TemplateLiteral<'a>) -> Option<String> {
        let mut glob = String::new();
        template_literal_to_glob(tpl, &mut glob)?;
        if !glob.contains('*') || dynamic_import_should_ignore(&glob) {
            return None;
        }
        let first_quasi = tpl.quasis.first()?;
        // Oxc turns CRLF into LF in `raw`, so take the length from the span.
        let first_quasi_len = (first_quasi.span.end - first_quasi.span.start) as usize;
        let raw = span_text(
            self.source,
            Span::new(tpl.span.start + 1, tpl.span.end.checked_sub(1)?),
        )?;
        let (prefix, glob) = if glob.starts_with('.') || glob.starts_with('/') {
            (crate::lit_str(first_quasi.value.cooked?).to_string(), glob)
        } else {
            // The app's alias, else the nearest package.json `imports` for a
            // `#`-led template (dynamicImportVars.ts: resolveSubpathImports
            // ahead of the plain resolve).
            let resolved = (self.alias)(&glob).or_else(|| subpath_imports_glob(self.dir, &glob))?;
            if !Path::new(&resolved).is_absolute() {
                return None;
            }
            let id = relative_js_specifier(Path::new(&resolved), self.dir);
            if id == "." {
                return None;
            }
            let star = id.find('*')?;
            (id[..star].to_string(), id)
        };

        let runtime_prefix = if prefix.is_empty() {
            String::new()
        } else {
            // The final segment can be a partial filename, such as `..` in
            // `..${name}.js`. Append a filename character so normalization
            // preserves it, then remove that character.
            let with_suffix = format!("{prefix}_");
            let mut normalized = match with_suffix.strip_prefix('/') {
                // A root-led prefix never passes `to_valid_glob`; the plugin
                // resolves it against its root, which the glob check makes
                // moot here.
                Some(_) => return None,
                None => relative_js_specifier(&self.dir.join(&with_suffix), self.dir),
            };
            normalized.truncate(normalized.len() - 1);
            normalized
        };
        let runtime_pattern = format!(
            "`{}{}`",
            escape_for_template_literal(&runtime_prefix),
            raw.get(first_quasi_len..)?
        );

        let glob = glob.replace("**", "*");
        let (pattern, query) = {
            let slash = glob.rfind('/').unwrap_or(0);
            let index = glob[slash..].find('?').map_or(glob.len(), |i| i + slash);
            glob.split_at(index)
        };
        let pattern = to_valid_dynamic_import_glob(pattern)?;
        let params = if query.is_empty() {
            String::new()
        } else {
            format!(
                ", {{ query: {}{} }}",
                js_string_literal(query),
                if has_special_query_param(query) {
                    ", import: \"*\""
                } else {
                    ""
                }
            )
        };

        // __variableDynamicImportRuntimeHelper((import.meta.glob(pattern, params)), expr, segments)
        let segments = pattern.split('/').count();
        Some(format!(
            "__variableDynamicImportRuntimeHelper(import.meta.glob({}{params}), {runtime_pattern}, {segments})",
            js_string_literal(&pattern)
        ))
    }
}

impl<'a> VisitMut<'a> for DynImportVars<'a, '_, '_> {
    fn visit_expression(&mut self, expr: &mut Expression<'a>) {
        if let Expression::ImportExpression(imp) = &*expr {
            if let Some(new_expr) = self.build(imp).and_then(|r| parse_expr(self.allocator, &r)) {
                *expr = new_expr;
                self.changed = true;
                return;
            }
        }
        walk_mut::walk_expression(self, expr);
    }

    fn visit_program(&mut self, program: &mut Program<'a>) {
        self.note_ignored(program);
        walk_mut::walk_program(self, program);
    }
}

fn is_import_meta_glob(call: &CallExpression) -> bool {
    let Expression::StaticMemberExpression(member) = &call.callee else {
        return false;
    };
    member.property.name == "glob" && matches!(member.object, Expression::ImportMeta(_))
}

fn collect_patterns(arg: &Argument) -> Option<Vec<String>> {
    match arg.as_expression()? {
        Expression::StringLiteral(s) => Some(vec![crate::lit_str(s.value).to_string()]),
        Expression::ArrayExpression(arr) => arr
            .elements
            .iter()
            .map(|el| match el {
                ArrayExpressionElement::StringLiteral(s) => {
                    Some(crate::lit_str(s.value).to_string())
                }
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// The literal `import.meta.glob` options; values of the wrong type are ignored.
fn collect_options(arg: &Argument) -> Option<GlobOptions> {
    let Some(Expression::ObjectExpression(obj)) = arg.as_expression() else {
        return None;
    };
    let mut opts = GlobOptions::default();
    let mut default_as = false;
    for prop in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = prop else {
            continue;
        };
        let key = match &p.key {
            PropertyKey::StaticIdentifier(id) => id.name.as_str(),
            PropertyKey::StringLiteral(s) => crate::lit_str(s.value),
            _ => continue,
        };
        let string = match &p.value {
            Expression::StringLiteral(s) => Some(crate::lit_str(s.value)),
            _ => None,
        };
        let boolean = match &p.value {
            Expression::BooleanLiteral(b) => Some(b.value),
            _ => None,
        };
        match (key, string, boolean) {
            ("eager", _, Some(b)) => opts.eager = b,
            ("exhaustive", _, Some(b)) => opts.exhaustive = b,
            ("caseSensitive", _, Some(b)) => opts.case_sensitive = b,
            ("import", Some(s), _) => opts.import = Some(s.to_string()),
            ("base", Some(s), _) => opts.base = Some(s.to_string()),
            ("query", Some(q), _) if q.starts_with('?') => opts.query = q.to_string(),
            ("query", Some(q), _) => opts.query = format!("?{q}"),
            // Vite's JS plugin, which an unbundled environment (the dev
            // server) runs, reads the deprecated `as` as the query; a build
            // runs rolldown's native plugin, which knows none (meta_glob).
            ("as", Some(s), _) => {
                opts.query = format!("?{s}");
                default_as = matches!(s, "raw" | "url");
            }
            _ => {}
        }
    }
    // parseGlobOptions (`forceDefaultAs`): `as: "raw"` and `as: "url"` pick
    // the default export unless `import` says otherwise.
    if default_as && opts.import.is_none() {
        opts.import = Some("default".to_string());
    }
    Some(opts)
}

/// Whether a matched path is hidden from a non-exhaustive glob, as Vite's
/// `dot: false` + `ignore: ['**/node_modules/**']` hide it: a `node_modules`
/// segment, or a dot-led segment the pattern did not spell out literally.
fn hidden_by_default(rel: &str, pattern: &str) -> bool {
    let pattern_dots: Vec<&str> = pattern
        .split('/')
        .filter(|seg| seg.starts_with('.') && *seg != "." && *seg != "..")
        .collect();
    rel.split('/').any(|seg| {
        // `.`/`..` are path steps, not dotfiles: a `../sibling/*` glob from a
        // nested importer must match (Vite's tinyglobby does).
        seg == "node_modules"
            || (seg.starts_with('.')
                && seg != "."
                && seg != ".."
                && !pattern_dots.iter().any(|p| {
                    globset::Glob::new(p).is_ok_and(|g| g.compile_matcher().is_match(seg))
                }))
    })
}

/// The files a relative template's glob matches (dynamic-import-vars and a
/// template `new URL`), as `dir`-relative keys spelled like the template
/// (`./x`, `../x`), which the runtime value is compared against verbatim.
fn template_matches(dir: &Path, pattern: &str) -> Vec<String> {
    let Ok(paths) = glob::glob(&dir.join(pattern).to_string_lossy()) else {
        return Vec::new();
    };
    let mut keys = std::collections::BTreeSet::new();
    for entry in paths.flatten() {
        if !entry.is_file() {
            continue;
        }
        let Ok(rel) = entry.strip_prefix(dir) else {
            continue;
        };
        let rel = slash(rel);
        keys.insert(if rel.starts_with('.') {
            rel
        } else {
            format!("./{rel}")
        });
    }
    keys.into_iter().collect()
}

#[cfg(test)]
mod tests {
    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("oj-glob-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("img")).unwrap();
        std::fs::write(d.join("img/a.png"), b"a").unwrap();
        std::fs::write(d.join("img/b.png"), b"b").unwrap();
        std::fs::write(d.join("w.ts"), "self.onmessage = () => {};").unwrap();
        d
    }

    /// An app root with `files` written (empty contents).
    fn app(name: &str, files: &[&str]) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("oj-glob-root-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for f in files {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "export {};").unwrap();
        }
        root
    }

    // Vite's toAbsoluteGlob joins a `/` pattern to the root (not the
    // filesystem root), and resolvePaths keys a non-relative glob
    // root-absolute: generated server code that looks its one file up by
    // that key (`m['/src/x.ts']`) finds the loader. The import itself stays
    // importer-relative.
    #[test]
    fn a_root_absolute_glob_resolves_from_the_root_and_keys_root_absolute() {
        let root = app(
            "root-abs",
            &[
                "src/integrations/auth/factory.server.ts",
                "src/integrations/auth/middleware.ts",
            ],
        );
        let src = "export async function auth() {\n  \
                   const m = import.meta.glob('/src/integrations/auth/factory.server.ts');\n  \
                   return m['/src/integrations/auth/factory.server.ts'];\n}\n";
        let out = super::expand_source(
            src,
            &root.join("src/integrations/auth/middleware.ts"),
            Some(&root),
        );
        assert!(
            out.contains(
                r#""/src/integrations/auth/factory.server.ts": () => import("./factory.server.ts")"#
            ),
            "{out}"
        );
        assert!(!out.contains("import.meta.glob"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    // Vite's resolvePaths: keys are importer-relative only when EVERY pattern
    // is relative (`isRelative`); one `/` pattern keys them all root-absolute.
    #[test]
    fn mixed_relative_and_root_patterns_key_every_file_root_absolute() {
        let root = app(
            "root-mixed",
            &["src/a/one.ts", "src/b/two.ts", "src/index.ts"],
        );
        let out = super::expand_source(
            "const m = import.meta.glob(['./a/*.ts', '/src/b/*.ts']);",
            &root.join("src/index.ts"),
            Some(&root),
        );
        assert!(
            out.contains(r#""/src/a/one.ts": () => import("./a/one.ts")"#),
            "{out}"
        );
        assert!(
            out.contains(r#""/src/b/two.ts": () => import("./b/two.ts")"#),
            "{out}"
        );
        // All relative: importer-relative keys, as before.
        let out = super::expand_source(
            "const m = import.meta.glob('./a/*.ts');",
            &root.join("src/index.ts"),
            Some(&root),
        );
        assert!(
            out.contains(r#""./a/one.ts": () => import("./a/one.ts")"#),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // Vite's toAbsoluteGlob: `base: '/x'` is the root's `x`; keys are relative
    // to the base, imports to the importer.
    #[test]
    fn a_root_led_base_resolves_from_the_root() {
        let root = app("root-base", &["src/pages/home.tsx", "src/app/main.ts"]);
        let out = super::expand_source(
            "const m = import.meta.glob('./*.tsx', { base: '/src/pages' });",
            &root.join("src/app/main.ts"),
            Some(&root),
        );
        assert!(
            out.contains(r#""./home.tsx": () => import("../pages/home.tsx")"#),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // Vite's importMetaGlob filters `file !== id`: a module is never in its
    // own glob, relative or root-absolute.
    #[test]
    fn the_importer_is_left_out_of_its_own_glob() {
        let root = app("root-self", &["src/a.ts", "src/b.ts"]);
        for pattern in ["./*.ts", "/src/*.ts"] {
            let out = super::expand_source(
                &format!("const m = import.meta.glob('{pattern}');"),
                &root.join("src/a.ts"),
                Some(&root),
            );
            assert!(out.contains(r#"import("./b.ts")"#), "{pattern}: {out}");
            assert!(!out.contains(r#"import("./a.ts")"#), "{pattern}: {out}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // Negative `/` patterns resolve like positive ones (toAbsoluteGlob keeps
    // the `!`), and a root glob still hides node_modules and dot-led paths
    // unless `exhaustive` (tinyglobby's `dot: false` + node_modules ignore).
    #[test]
    fn root_globs_honor_negatives_and_hidden_paths() {
        let root = app(
            "root-neg",
            &[
                "src/x/keep.ts",
                "src/x/skip.ts",
                "src/x/.hidden/h.ts",
                "src/x/node_modules/n.ts",
                "src/main.ts",
            ],
        );
        let out = super::expand_source(
            "const m = import.meta.glob(['/src/x/**/*.ts', '!/src/x/skip.ts']);",
            &root.join("src/main.ts"),
            Some(&root),
        );
        assert!(out.contains(r#""/src/x/keep.ts""#), "{out}");
        for hidden in ["skip.ts", "h.ts", "n.ts"] {
            assert!(!out.contains(hidden), "{hidden}: {out}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // No root known (a compile outside the dev server): a `/` pattern matches
    // nothing instead of globbing the filesystem root.
    #[test]
    fn without_a_root_a_root_pattern_matches_nothing() {
        let out = super::expand_source(
            "const m = import.meta.glob('/etc/*');",
            Path::new("/app/src/main.ts"),
            None,
        );
        assert!(out.contains("const m = {}"), "{out}");
    }

    // The watcher's patterns (Vite's importMetaGlob hotUpdate) resolve `/`
    // patterns from the root too, so a file created under one updates the
    // importer.
    #[test]
    fn glob_patterns_resolve_root_patterns_from_the_root() {
        let pats = glob_patterns(
            "const m = import.meta.glob(['/src/pages/*.tsx', './local/*.ts', '!/src/pages/x.tsx']);",
            Path::new("/app/src/main.ts"),
            Some(Path::new("/app")),
        );
        assert_eq!(
            pats,
            vec![GlobCall {
                patterns: vec![
                    "/app/src/pages/*.tsx".into(),
                    "/app/src/local/*.ts".into(),
                    "!/app/src/pages/x.tsx".into()
                ],
                exhaustive: false,
                case_sensitive: true,
            }]
        );
    }

    // What picomatch 4.0.5 answers for each case, with the matcher built the
    // way Vite 8.2.1's importMetaGlob builds one per call (noextglob,
    // `dot: !!exhaustive`, `nocase: !caseSensitive`, `**/node_modules/**`
    // ignored unless exhaustive, negatives subtracted).
    #[test]
    fn the_matcher_answers_what_vites_picomatch_matcher_answers() {
        let cases: &[(&[&str], &str, bool, bool, bool)] = &[
            (&["/a/src/*.json"], "/a/src/x.json", false, true, true),
            (&["/a/src/*.json"], "/a/src/d/x.json", false, true, false),
            (&["/a/c/**/x.json"], "/a/c/foox.json", false, true, false),
            (&["/a/c/**/x.json"], "/a/c/x.json", false, true, true),
            (&["/a/c/**/x.json"], "/a/c/d/e/x.json", false, true, true),
            (&["/a/x/[ab]/*.json"], "/a/x/a/m.json", false, true, true),
            (&["/a/x/[ab]/*.json"], "/a/x/c/m.json", false, true, false),
            (&["/a/x/[^a]/*.json"], "/a/x/b/m.json", false, true, true),
            (&["/a/x/[^a]/*.json"], "/a/x/a/m.json", false, true, false),
            (&["/a/x/{a,b}/*.json"], "/a/x/b/m.json", false, true, true),
            (&["/a/src/*.json"], "/a/src/.h.json", false, true, false),
            (&["/a/src/*.json"], "/a/src/.h.json", true, true, true),
            (
                &["/a/src/**/*.json"],
                "/a/src/.d/x.json",
                false,
                true,
                false,
            ),
            (&["/a/src/.d/*.json"], "/a/src/.d/x.json", false, true, true),
            (
                &["/a/src/**/*.js"],
                "/a/src/node_modules/p/i.js",
                false,
                true,
                false,
            ),
            (
                &["/a/src/**/*.js"],
                "/a/src/node_modules/p/i.js",
                true,
                true,
                true,
            ),
            (&["/a/src/Icon.svg"], "/a/src/icon.svg", false, false, true),
            (&["/a/src/Icon.svg"], "/a/src/icon.svg", false, true, false),
            (
                &["/a/src/*.ts", "!/a/src/skip.ts"],
                "/a/src/skip.ts",
                false,
                true,
                false,
            ),
            (
                &["/a/src/*.ts", "!/a/src/skip.ts"],
                "/a/src/keep.ts",
                false,
                true,
                true,
            ),
            (
                &["/a/src/*.ts", "!**/skip.ts"],
                "/a/src/skip.ts",
                false,
                true,
                false,
            ),
            (&[r"/a/\[id\]/*.ts"], "/a/[id]/x.ts", false, true, true),
            (&[r"/a/\(g\)/*.ts"], "/a/(g)/x.ts", false, true, true),
            (
                &["/a/.cfg/app/src/*.ts"],
                "/a/.cfg/app/src/x.ts",
                false,
                true,
                true,
            ),
        ];
        for (patterns, file, exhaustive, case_sensitive, want) in cases {
            let call = GlobCall {
                patterns: patterns.iter().map(|p| p.to_string()).collect(),
                exhaustive: *exhaustive,
                case_sensitive: *case_sensitive,
            };
            assert_eq!(
                call.matcher().is_match(file),
                *want,
                "{patterns:?} on {file}"
            );
        }
    }

    // A `../sibling/*` glob from a nested importer must match: the `..` path
    // step is not a dotfile (the hidden-by-default rule once swallowed it and
    // every parent-relative glob expanded to an empty map).
    #[test]
    fn parent_relative_globs_match() {
        let d = tmp("parent-rel");
        std::fs::create_dir_all(d.join("routes")).unwrap();
        let out = super::expand_source(
            "const m = import.meta.glob(\"../img/*.png\", { eager: true });",
            &d.join("routes/index.tsx"),
            None,
        );
        assert!(out.contains("../img/a.png"), "{out}");
        assert!(out.contains("../img/b.png"), "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn glob_patterns_are_resolved_against_the_importer_dir() {
        let src = "const a = import.meta.glob('./pages/*.tsx');\n\
                   const b = import.meta.glob(['./img/**/*.png', '!./img/skip.png'], { eager: true });\n\
                   const c = import.meta.glob(dynamic);\n";
        let pats = glob_patterns(src, std::path::Path::new("/app/src/main.ts"), None);
        let patterns: Vec<&[String]> = pats.iter().map(|c| c.patterns.as_slice()).collect();
        assert_eq!(
            patterns,
            vec![
                &["/app/src/pages/*.tsx".to_string()][..],
                &[
                    "/app/src/img/**/*.png".to_string(),
                    "!/app/src/img/skip.png".to_string()
                ][..],
            ]
        );
        assert!(glob_patterns(
            "export const x = 1;",
            std::path::Path::new("/app/x.ts"),
            None
        )
        .is_empty());
        // The call's matcher matches the files `expand` would list (`*`
        // stops at `/`), and its negatives subtract.
        assert!(pats[0].matcher().is_match("/app/src/pages/About.tsx"));
        assert!(!pats[0].matcher().is_match("/app/src/pages/nested/Deep.tsx"));
        assert!(pats[1].matcher().is_match("/app/src/img/a/b.png"));
        assert!(!pats[1].matcher().is_match("/app/src/img/skip.png"));
    }

    #[test]
    fn template_literal_new_url_expands_to_a_glob_lookup() {
        let d = tmp("tpl");
        let src = "const n = 'a';\nexport const u = new URL(`./img/${n}.png`, import.meta.url);\n";
        let out = expand_new_url_asset_source(src, &d.join("main.js"));
        assert!(
            out.contains("import __oj_url_0 from \"./img/a.png?url\""),
            "{out}"
        );
        assert!(
            out.contains("import __oj_url_1 from \"./img/b.png?url\""),
            "{out}"
        );
        assert!(out.contains("\"./img/a.png\": __oj_url_0"), "{out}");
        assert!(
            out.contains("m[p] ?? p"),
            "unmatched keys fall back to the literal url: {out}"
        );
        assert!(
            out.contains("`./img/${n}.png`"),
            "the original template is the lookup key: {out}"
        );
        // A template that matches nothing is left alone.
        let none = expand_new_url_asset_source(
            "new URL(`./nope/${x}.png`, import.meta.url);",
            &d.join("main.js"),
        );
        assert!(
            none.contains("new URL(`./nope/${x}.png`, import.meta.url)"),
            "{none}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn literal_new_url_keeps_its_query_and_hash() {
        for (spec, import, href) in [
            ("./s.svg", "./s.svg?url", "__oj_url_0"),
            (
                "./s.svg#star",
                "./s.svg?url&no-inline",
                "__oj_url_0 + \"#star\"",
            ),
            ("./s.svg?v=2", "./s.svg?url&v=2", "__oj_url_0"),
            (
                "./s.svg?v=2#star",
                "./s.svg?url&no-inline&v=2",
                "__oj_url_0 + \"#star\"",
            ),
            // `?url&raw` would serve the file's text, not its address.
            ("./s.svg?raw", "./s.svg?raw?url", "__oj_url_0"),
            // A `?` after the hash belongs to the hash.
            ("./s.png#a?b", "./s.png?url", "__oj_url_0 + \"#a?b\""),
        ] {
            let src = format!("export const u = new URL({spec:?}, import.meta.url);\n");
            let out = expand_new_url_asset_source(&src, Path::new("/app/main.js"));
            assert!(
                out.contains(&format!("import __oj_url_0 from {import:?}")),
                "{spec}: {out}"
            );
            assert!(
                out.contains(&format!("new URL({href}, import.meta.url)")),
                "{spec}: {out}"
            );
        }
    }

    #[test]
    fn new_worker_with_import_meta_url_becomes_a_worker_url_import() {
        let d = tmp("worker");
        let src = "const w = new Worker(new URL(\"./w.ts\", import.meta.url), { type: \"module\" });\nconst s = new SharedWorker(new URL(\"./w.ts\", import.meta.url));\n";
        let out = expand_new_url_asset_source(src, &d.join("main.js"));
        assert!(
            out.contains("import __oj_worker_0 from \"./w.ts?worker&url&worker_type=module\""),
            "{out}"
        );
        assert!(
            out.contains(
                "import __oj_worker_1 from \"./w.ts?sharedworker&url&worker_type=classic\""
            ),
            "{out}"
        );
        assert!(
            out.contains("new Worker(__oj_worker_0, { type: \"module\" })"),
            "{out}"
        );
        assert!(out.contains("new SharedWorker(__oj_worker_1)"), "{out}");
        assert!(
            !out.contains("w.ts?url"),
            "the worker entry is not a plain asset: {out}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
    use super::*;
    use oxc_codegen::Codegen;

    fn expand_source(dir: &Path, src: &str) -> String {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, src, SourceType::mjs()).parse();
        let mut program = parsed.program;
        expand(
            &allocator,
            &dir.join("index.js"),
            None,
            &no_alias,
            &mut program,
        );
        Codegen::new().build(&program).code
    }

    fn fixture_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("oj-glob-{}-{label}", std::process::id()));
        let sub = dir.join("locales");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("en.json"), "{}").unwrap();
        std::fs::write(sub.join("fr.json"), "{}").unwrap();
        std::fs::write(sub.join("_ignore.json"), "{}").unwrap();
        dir
    }

    // Vite's getWorkerType on the options as its TS transform leaves them:
    // no or empty options are classic, `/* @vite-ignore */` anywhere after the
    // URL's comma is ignore, the last static `type` decides (TS wrappers
    // aside). Options that are not static are an error in Vite; oj takes
    // them as classic.
    #[test]
    fn a_worker_url_import_carries_the_options_worker_type() {
        let d = tmp("wtype");
        let cases = [
            ("new Worker(new URL(\"./w.ts\", import.meta.url))", "classic"),
            ("new Worker(new URL(\"./w.ts\", import.meta.url), {})", "classic"),
            ("new Worker(new URL(\"./w.ts\", import.meta.url), { type: `module` })", "module"),
            ("new Worker(new URL(\"./w.ts\", import.meta.url), { 'type': 'classic' })", "classic"),
            ("new Worker(new URL(\"./w.ts\", import.meta.url), { type: \"module\" as const })", "module"),
            ("new Worker(new URL(\"./w.ts\", import.meta.url), ({ type: \"module\" }) satisfies WorkerOptions)", "module"),
            ("new Worker(new URL(\"./w.ts\", import.meta.url), { type: \"module\", type: \"classic\" })", "classic"),
            ("new Worker(new URL(\"./w.ts\", import.meta.url), { name: \"type: 'module'\" })", "classic"),
            ("new Worker(new URL(\"./w.ts\", import.meta.url), /* @vite-ignore */ opts)", "ignore"),
            ("new Worker(new URL(\"./w.ts\", import.meta.url), opts /* @vite-ignore */)", "ignore"),
            ("new Worker(new URL(\"./w.ts\", import.meta.url), /* @vite-ignore */)", "ignore"),
            ("new Worker(new URL(\"./w.ts\", import.meta.url), opts)", "classic"),
            // A comma inside a comment before the options is not theirs.
            ("new Worker(new URL(\"./w.ts\", import.meta.url) /* , @vite-ignore */, opts)", "classic"),
        ];
        for (src, want) in cases {
            let out = expand_new_url_asset_source(src, &d.join("main.js"));
            assert!(
                out.contains(&format!("\"./w.ts?worker&url&worker_type={want}\"")),
                "{src}: {out}"
            );
        }
    }

    #[test]
    fn lazy_glob_expands_to_import_map() {
        let dir = fixture_dir("lazy");
        let out = expand_source(&dir, "const m = import.meta.glob('./locales/*.json');\n");
        assert!(
            out.contains(r#""./locales/en.json": () => import("./locales/en.json")"#),
            "{out}"
        );
        assert!(out.contains("fr.json"), "{out}");
        assert!(
            !out.contains("import.meta.glob"),
            "call must be replaced: {out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn eager_glob_hoists_star_imports() {
        let dir = fixture_dir("eager");
        let out = expand_source(
            &dir,
            "const m = import.meta.glob('./locales/*.json', { eager: true });\n",
        );
        assert!(out.contains("import * as __oj_glob_0"), "{out}");
        assert!(out.contains(r#""./locales/en.json": __oj_glob_"#), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_base_option_keys_relative_to_base_and_imports_relative_to_importer() {
        let dir = fixture_dir("base");
        std::fs::create_dir_all(dir.join("src/pages")).unwrap();
        // Importer in src/pages, base "../../locales" (a sibling of src).
        let out = expand_source(
            &dir.join("src/pages"),
            "const m = import.meta.glob('./*.json', { base: '../../locales' });\n",
        );
        assert!(
            out.contains(r#""./en.json": () => import("../../locales/en.json")"#),
            "key relative to base, import relative to importer: {out}"
        );
        // A base under the importer directory.
        let out = expand_source(
            &dir,
            "const m = import.meta.glob('./*.json', { base: './locales', eager: true });\n",
        );
        assert!(
            out.contains(r#"import * as __oj_glob_0 from "./locales/_ignore.json""#),
            "{out}"
        );
        assert!(out.contains(r#""./_ignore.json": __oj_glob_0"#), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_hides_dotfiles_and_node_modules_unless_exhaustive() {
        let dir = fixture_dir("exhaustive");
        std::fs::write(dir.join("locales/.hidden.json"), "{}").unwrap();
        std::fs::create_dir_all(dir.join("locales/node_modules/dep")).unwrap();
        std::fs::write(dir.join("locales/node_modules/dep/x.json"), "{}").unwrap();
        let out = expand_source(&dir, "const m = import.meta.glob('./locales/**/*.json');\n");
        assert!(out.contains("en.json"), "{out}");
        assert!(
            !out.contains(".hidden.json"),
            "dotfiles hidden by default: {out}"
        );
        assert!(
            !out.contains("node_modules"),
            "node_modules hidden by default: {out}"
        );
        let out = expand_source(
            &dir,
            "const m = import.meta.glob('./locales/**/*.json', { exhaustive: true });\n",
        );
        assert!(out.contains(".hidden.json"), "{out}");
        assert!(out.contains("node_modules/dep/x.json"), "{out}");
        // rolldown's native import-glob plugin (utils.rs `walk_files`,
        // `filter_entry`) skips every dot-led entry below the walk's root
        // unless exhaustive, a file the pattern spells out included; Vite's
        // JS plugin (picomatch) matched it.
        let out = expand_source(
            &dir,
            "const m = import.meta.glob('./locales/.hidden.json');\n",
        );
        assert!(!out.contains(".hidden.json"), "{out}");
        // The walk's root itself may be dot-led: its entries are at depth 1
        // and pass.
        std::fs::create_dir_all(dir.join(".config")).unwrap();
        std::fs::write(dir.join(".config/a.json"), "{}").unwrap();
        let out = expand_source(&dir, "const m = import.meta.glob('./.config/*.json');\n");
        assert!(out.contains("./.config/a.json"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The dialect is picomatch's, as Vite expands it: braces and classes
    // expand, `**` spans whole parts only, `caseSensitive: false` folds
    // case, and the importer's own `[id]` directory is matched literally.
    #[test]
    fn globs_expand_in_picomatchs_dialect() {
        let root = app(
            "dialect",
            &[
                "x/a/m.json",
                "x/b/m.json",
                "x/c/m.json",
                "c/foox.json",
                "c/d/x.json",
                "img/Icon.svg",
                "routes/[id]/one.ts",
                "routes/[id]/two.ts",
            ],
        );
        let expand = |importer: &str, src: &str| {
            super::expand_source(src, &root.join(importer), Some(&root))
        };
        for pattern in ["./x/{a,b}/*.json", "./x/[ab]/*.json", "./x/[!c]/*.json"] {
            let out = expand(
                "main.ts",
                &format!("const m = import.meta.glob('{pattern}');"),
            );
            assert!(
                out.contains("./x/a/m.json") && out.contains("./x/b/m.json"),
                "{pattern}: {out}"
            );
            assert!(!out.contains("./x/c/m.json"), "{pattern}: {out}");
        }
        let out = expand("main.ts", "const m = import.meta.glob('./c/**/x.json');");
        assert!(
            out.contains("./c/d/x.json") && !out.contains("foox"),
            "{out}"
        );
        let out = expand(
            "main.ts",
            "const m = import.meta.glob('./img/icon.svg', { caseSensitive: false });",
        );
        assert!(out.contains("./img/Icon.svg"), "{out}");
        let out = expand(
            "routes/[id]/one.ts",
            "const m = import.meta.glob('./*.ts');",
        );
        assert!(out.contains("./two.ts"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dynamic_import_var_expands_to_switch() {
        let dir = fixture_dir("dynvar");
        let out = expand_dynamic_import_vars_source(
            "const load = (l) => import(`./locales/${l}.json`);\n",
            &dir.join("main.js"),
        );
        assert!(
            out.contains(r#"case "./locales/en.json": return import("./locales/en.json")"#),
            "{out}"
        );
        assert!(out.contains("fr.json"), "{out}");
        assert!(
            out.contains("${l}"),
            "original template kept as runtime arg: {out}"
        );
        assert!(out.contains("Unknown variable dynamic import"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_string_dynamic_import_untouched() {
        let dir = fixture_dir("dynplain");
        let out = expand_dynamic_import_vars_source(
            "const m = import(\"./locales/en.json\");\n",
            &dir.join("main.js"),
        );
        assert!(
            !out.contains("switch"),
            "string-literal import left alone: {out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Vite's JS import-glob plugin, the one an unbundled environment (the
    // dev server) runs, still reads the deprecated `as` (parseGlobOptions:
    // `as` is the query, and `as: "raw"` / `as: "url"` pick the default
    // export unless `import` asks for `"*"`; any other `as` is only the
    // query). A build runs rolldown's native plugin, which knows no `as`
    // (see meta_glob).
    #[test]
    fn as_raw_and_as_url_pick_the_default_export_in_dev() {
        let dir = fixture_dir("as-default");
        for kind in ["raw", "url"] {
            let eager = expand_source(
                &dir,
                &format!(
                    "const m = import.meta.glob('./locales/en.json', {{ as: '{kind}', eager: true }});\n"
                ),
            );
            assert!(
                eager.contains(&format!(
                    r#"import {{ default as __oj_glob_0 }} from "./locales/en.json?{kind}";"#
                )),
                "eager as {kind}: {eager}"
            );
            let lazy = expand_source(
                &dir,
                &format!("const m = import.meta.glob('./locales/en.json', {{ as: '{kind}' }});\n"),
            );
            assert!(
                lazy.contains(&format!(
                    r#"() => import("./locales/en.json?{kind}").then((m) => m["default"])"#
                )),
                "lazy as {kind}: {lazy}"
            );
        }
        let star = expand_source(
            &dir,
            "const m = import.meta.glob('./locales/en.json', { import: '*', as: 'raw', eager: true });\n",
        );
        assert!(
            star.contains(r#"import * as __oj_glob_0 from "./locales/en.json?raw";"#),
            "an explicit namespace import stays: {star}"
        );
        let other = expand_source(
            &dir,
            "const m = import.meta.glob('./locales/en.json', { as: 'inline' });\n",
        );
        assert!(
            other.contains(r#"() => import("./locales/en.json?inline")"#)
                && !other.contains(".then("),
            "other as values keep the namespace: {other}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn negative_pattern_and_query_and_import() {
        let dir = fixture_dir("neg");
        let out = expand_source(
            &dir,
            "const m = import.meta.glob(['./locales/*.json', '!./locales/_*.json'], { query: 'raw', import: 'default' });\n",
        );
        assert!(
            !out.contains("_ignore"),
            "negative pattern must exclude: {out}"
        );
        assert!(out.contains("?raw"), "query appended: {out}");
        assert!(
            out.contains(r#".then((m) => m["default"])"#),
            "import pick: {out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_literal_pattern_is_left_untouched() {
        let dir = fixture_dir("nonlit");
        let out = expand_source(&dir, "const p = 'x'; const m = import.meta.glob(p);\n");
        assert!(
            out.contains("import.meta.glob(p)"),
            "dynamic arg must be left as-is: {out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_glob_yields_empty_object() {
        let dir = fixture_dir("empty");
        let out = expand_source(&dir, "const m = import.meta.glob('./nope/*.json');\n");
        assert!(
            out.contains("= {}"),
            "no matches must expand to an empty object: {out}"
        );
        assert!(
            !out.contains("import.meta.glob"),
            "call must be replaced: {out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recursive_double_star_matches_nested_files() {
        let dir = std::env::temp_dir().join(format!("oj-glob-{}-recursive", std::process::id()));
        std::fs::create_dir_all(dir.join("content").join("posts")).unwrap();
        std::fs::write(dir.join("content").join("top.md"), "").unwrap();
        std::fs::write(dir.join("content").join("posts").join("nested.md"), "").unwrap();
        let out = expand_source(&dir, "const m = import.meta.glob('./content/**/*.md');\n");
        assert!(
            out.contains("./content/posts/nested.md"),
            "recursive match missing: {out}"
        );
        assert!(
            out.contains("./content/top.md"),
            "top-level match missing: {out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Vite's toAbsoluteGlob leaves a `**` glob as it stands, matched from
    // the root, and keys it root-absolute (it is not a relative glob).
    #[test]
    fn a_double_star_glob_matches_from_the_root() {
        let root = app(
            "double-star",
            &[
                "src/main.ts",
                "src/docs/a.md",
                "docs/b.md",
                "node_modules/dep/c.md",
            ],
        );
        let importer = root.join("src/main.ts");
        let out = super::expand_source(
            "const m = import.meta.glob('**/*.md');\n",
            &importer,
            Some(&root),
        );
        assert!(
            out.contains(r#""/docs/b.md": () => import("../docs/b.md")"#),
            "{out}"
        );
        assert!(
            out.contains(r#""/src/docs/a.md": () => import("./docs/a.md")"#),
            "{out}"
        );
        assert!(
            !out.contains("node_modules"),
            "hidden unless exhaustive: {out}"
        );
        let none =
            super::expand_source("const m = import.meta.glob('**/*.md');\n", &importer, None);
        assert!(none.contains("const m = {}"), "no root, no matches: {none}");
    }

    // rolldown's native import-glob plugin (utils.rs `walk_files`:
    // `WalkDir::sort_by(file_name)`) walks each directory's entries by name
    // and a directory's files where it stands, so `a/b.ts` precedes
    // `a-b/x.ts` and `about/index.tsx` precedes `about.tsx`, where a sort of
    // the whole paths (Vite's JS plugin) put them the other way round.
    #[test]
    fn matches_come_in_the_native_plugins_walk_order() {
        let root = app(
            "sort",
            &[
                "src/main.ts",
                "src/a/b.ts",
                "src/a-b/x.ts",
                "src/routes/about.tsx",
                "src/routes/about/index.tsx",
                "src/routes/index.tsx",
                "src/routes/Zeta.tsx",
            ],
        );
        let out = super::expand_source(
            "const m = import.meta.glob('/src/**/*.ts');\n",
            &root.join("src/main.ts"),
            Some(&root),
        );
        let dash = out.find("/src/a-b/x.ts").expect("a-b matched");
        let slash = out.find("/src/a/b.ts").expect("a/b matched");
        assert!(slash < dash, "a/b before a-b/x: {out}");
        let out = super::expand_source(
            "const m = import.meta.glob('./routes/**/*.tsx');\n",
            &root.join("src/main.ts"),
            Some(&root),
        );
        let keys: Vec<&str> = [
            "./routes/Zeta.tsx",
            "./routes/about/index.tsx",
            "./routes/about.tsx",
            "./routes/index.tsx",
        ]
        .into_iter()
        .collect();
        let positions: Vec<usize> = keys
            .iter()
            .map(|k| {
                out.find(&format!("{k:?}:"))
                    .unwrap_or_else(|| panic!("{k} in {out}"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|w| w[0] < w[1]),
            "bytewise names, directories where they stand: {out}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // Vite's toAbsoluteGlob hands `@/assets/*.png` to resolveId, where the
    // alias plugin rewrites it; only the rewritten static prefix is escaped,
    // so a `(group)` directory matches literally. Keys are root-absolute, as
    // for any non-relative pattern; imports stay importer-relative.
    #[test]
    fn aliased_globs_resolve_through_resolve_alias() {
        let root = app(
            "alias",
            &[
                "src/(marketing)/assets/hero.png",
                "src/(marketing)/assets/logo.png",
                "src/(marketing)/assets/notes.txt",
                "src/(marketing)/Gallery.tsx",
            ],
        );
        let entries = vec![(
            "@".to_string(),
            root.join("src/(marketing)").display().to_string(),
        )];
        let alias = |id: &str| string_alias(&entries, id);
        let importer = root.join("src/(marketing)/Gallery.tsx");
        let expand = |src: &str| expand_source_aliased(src, &importer, Some(&root), &alias);

        let lazy = expand("const m = import.meta.glob('@/assets/*.png');\n");
        assert!(
            lazy.contains(
                r#""/src/(marketing)/assets/hero.png": () => import("./assets/hero.png")"#
            ),
            "{lazy}"
        );
        assert!(lazy.contains("/src/(marketing)/assets/logo.png"), "{lazy}");
        assert!(!lazy.contains("notes.txt"), "{lazy}");

        let eager = expand(
            "const m = import.meta.glob('@/assets/*.png', { eager: true, import: 'default', query: '?url' });\n",
        );
        assert!(
            eager.contains(r#"import { default as __oj_glob_0 } from "./assets/hero.png?url";"#),
            "{eager}"
        );

        // The dev watcher's scope sees the same files.
        let calls = glob_patterns_aliased(
            "import.meta.glob('@/assets/*.png')",
            &importer,
            Some(&root),
            &alias,
        );
        let matcher = calls[0].matcher();
        assert!(matcher.is_match(
            &root
                .join("src/(marketing)/assets/new.png")
                .display()
                .to_string()
        ));

        // No alias, no files: `@/` is not a path.
        let plain = super::expand_source(
            "const m = import.meta.glob('@/assets/*.png');\n",
            &importer,
            Some(&root),
        );
        assert!(plain.contains("const m = {};"), "{plain}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn string_alias_matches_the_id_or_a_slash_prefix() {
        let entries = vec![
            ("@".to_string(), "/app/src".to_string()),
            ("~lib".to_string(), "/app/lib".to_string()),
        ];
        assert_eq!(
            string_alias(&entries, "@/a/*.ts").as_deref(),
            Some("/app/src/a/*.ts")
        );
        assert_eq!(string_alias(&entries, "~lib").as_deref(), Some("/app/lib"));
        assert_eq!(string_alias(&entries, "@scope/pkg/*.ts"), None);
        assert_eq!(string_alias(&entries, "~library/*.ts"), None);
        // A RegExp find replaces as JavaScript (`$1` the capture).
        let regex = vec![(
            oj_resolver::alias::regex_find("^#(.*)$", ""),
            "/app/src/$1".to_string(),
        )];
        assert_eq!(
            string_alias(&regex, "#views/*.ts").as_deref(),
            Some("/app/src/views/*.ts")
        );
    }

    /// The build form's rewrite of `src` in `/app/src/main.js`.
    fn vite_dyn(src: &str) -> String {
        expand_dynamic_import_vars_vite_source(src, Path::new("/app/src/main.js"))
    }

    // rolldown's native dynamic-import-vars (ast_visit.rs `rewrite`): the
    // glob call, the template with its static prefix normalized against the
    // importer, the glob's `/`-separated segment count, and the helper's
    // import first.
    #[test]
    fn a_variable_import_becomes_the_native_plugins_helper_call() {
        let out = vite_dyn("const load = (l) => import(`./locales/${l}.js`);\n");
        assert!(
            out.starts_with(
                "import __variableDynamicImportRuntimeHelper from \"\\0rolldown_dynamic_import_helper.js\";"
            ),
            "{out}"
        );
        assert!(
            out.contains(
                "__variableDynamicImportRuntimeHelper(import.meta.glob(\"./locales/*.js\"), `./locales/${l}.js`, 3)"
            ),
            "{out}"
        );
        // The prefix is normalized (`./a/../locales/` is `./locales/`), the
        // rest of the template stays as written, and `segments` counts the
        // glob's parts.
        let out = vite_dyn("import(`./a/../locales/${l}.js`);\n");
        assert!(
            out.contains("import.meta.glob(\"./a/../locales/*.js\"), `./locales/${l}.js`, 5)"),
            "{out}"
        );
        let out = vite_dyn("import(`../${dir}/${name}.js`);\n");
        assert!(
            out.contains("import.meta.glob(\"../*/*.js\"), `../${dir}/${name}.js`, 3)"),
            "{out}"
        );
    }

    // dynamic_import_to_glob.rs `to_valid_glob`: the static part must start
    // with `./` or `../` and carry a file extension; `template_literal_to_glob`
    // refuses a `*` in a literal. The plugin warns and leaves each as written.
    #[test]
    fn an_import_the_native_plugin_leaves_is_left() {
        for src in [
            "import(`./locales/${l}`);\n",
            "import(`./pages/${p}/index`);\n",
            "import(`locales/${l}.js`);\n",
            "import(`/src/locales/${l}.js`);\n",
            "import(`./*${l}.js`);\n",
            "import(`https://cdn.example.com/${v}/index.js`);\n",
            "import(`data:${x}`);\n",
            "import(`./locales/en.js`);\n",
            "import(/* @vite-ignore */ `./locales/${l}.js`);\n",
            "import(\n  /* @vite-ignore */\n  `./locales/${l}.js`\n);\n",
        ] {
            let out = vite_dyn(src);
            assert_eq!(out, src, "left as written");
        }
        // Another comment on the template is no ignore mark.
        let out = vite_dyn("import(/* chunk */ `./locales/${l}.js`);\n");
        assert!(
            out.contains("__variableDynamicImportRuntimeHelper"),
            "{out}"
        );
    }

    // ast_visit.rs 146-163: a query after the last `/` is split off into the
    // glob call's options, with `import: "*"` for `raw`, `url`, `worker` and
    // `sharedworker` (dynamic_import_to_glob.rs `has_special_query_param`).
    #[test]
    fn a_query_on_a_variable_import_becomes_the_globs_query_option() {
        // The codegen prints the options object over several lines.
        let flat = |out: String| out.split_whitespace().collect::<Vec<_>>().join(" ");
        let out = flat(vite_dyn("import(`./locales/${l}.js?raw`);\n"));
        assert!(
            out.contains(
                "import.meta.glob(\"./locales/*.js\", { query: \"?raw\", import: \"*\" }), `./locales/${l}.js?raw`, 3)"
            ),
            "{out}"
        );
        let out = flat(vite_dyn("import(`./w/${n}.js?worker&inline`);\n"));
        assert!(
            out.contains("{ query: \"?worker&inline\", import: \"*\" }"),
            "{out}"
        );
        let out = flat(vite_dyn("import(`./locales/${l}.js?lang=${l}`);\n"));
        assert!(
            out.contains(
                "import.meta.glob(\"./locales/*.js\", { query: \"?lang=*\" }), `./locales/${l}.js?lang=${l}`, 3)"
            ),
            "{out}"
        );
        // A `?` before the last `/` is part of a name: escaped as a class.
        let out = vite_dyn("import(`./a?b/${l}.js`);\n");
        assert!(out.contains("import.meta.glob(\"./a[?]b/*.js\")"), "{out}");
    }

    // dynamic_import_to_glob.rs `expr_to_glob`: literals, `+` and `.concat`
    // are evaluated into the glob, `**` collapses to `*` (ast_visit.rs 143),
    // glob syntax in the static part is escaped (`to_valid_glob`), and the
    // segment count is the glob's.
    #[test]
    fn the_glob_is_derived_as_the_native_plugin_derives_it() {
        let out = vite_dyn("import(`./foo/${bar}${baz}/${x}${y}.js`);\n");
        assert!(
            out.contains(
                "import.meta.glob(\"./foo/*/*.js\"), `./foo/${bar}${baz}/${x}${y}.js`, 4)"
            ),
            "{out}"
        );
        // The template's text after its first quasi is kept as written
        // (the plugin's `raw`), the literal's quotes included.
        let out = vite_dyn("import(`${'./foo/'}${bar}.js`);\n");
        assert!(
            out.contains("import.meta.glob(\"./foo/*.js\"), `${'./foo/'}${bar}.js`, 3)"),
            "{out}"
        );
        let out = vite_dyn("import(`./${'a/' + b + '.js'}`);\n");
        assert!(out.contains("import.meta.glob(\"./a/*.js\")"), "{out}");
        let out = vite_dyn("import(`./${'a/'.concat(b, '.js')}`);\n");
        assert!(out.contains("import.meta.glob(\"./a/*.js\")"), "{out}");
        let out = vite_dyn("import(`./${'a' - b}.js`);\n");
        assert_eq!(out, "import(`./${'a' - b}.js`);\n", "`-` is not supported");
        let out = vite_dyn("import(`./${foo}/[foo].js`);\n");
        assert!(
            out.contains("import.meta.glob(\"./*/[[]foo[]].js\")"),
            "{out}"
        );
        let out = vite_dyn("import(`./${foo}/(foo).js`);\n");
        assert!(out.contains("import.meta.glob(\"./*/(foo).js\")"), "{out}");
        // A template whose substitution spells `**` is one `*`; the runtime
        // pattern keeps its `/` count apart from the glob's.
        let out = vite_dyn("import(`./${a}${b}.js`);\n");
        assert!(
            out.contains("import.meta.glob(\"./*.js\"), `./${a}${b}.js`, 2)"),
            "{out}"
        );
    }

    // lib.rs 88-110: a glob that starts with neither `.` nor `/` goes to the
    // resolver; the id it returns, relative to the importer, is the glob and
    // its text up to the first `*` the runtime prefix.
    #[test]
    fn an_aliased_variable_import_resolves_through_the_alias() {
        let entries = vec![("@".to_string(), "/app/src".to_string())];
        let alias = |id: &str| string_alias(&entries, id);
        let out = expand_dynamic_import_vars_vite_source_aliased(
            "import(`@/pages/${n}.tsx`);\n",
            Path::new("/app/src/main.ts"),
            &alias,
        );
        assert!(
            out.contains(
                "__variableDynamicImportRuntimeHelper(import.meta.glob(\"./pages/*.tsx\"), `./pages/${n}.tsx`, 3)"
            ),
            "{out}"
        );
        let out = expand_dynamic_import_vars_vite_source_aliased(
            "import(`@/pages/${n}.tsx`);\n",
            Path::new("/app/src/routes/index.ts"),
            &alias,
        );
        assert!(
            out.contains("import.meta.glob(\"../pages/*.tsx\"), `../pages/${n}.tsx`, 3)"),
            "{out}"
        );
        // No alias takes it: left as written, as the plugin leaves a glob its
        // resolver returns nothing for.
        let src = "import(`@/pages/${n}.tsx`);\n";
        assert_eq!(vite_dyn(src), src);
    }

    #[test]
    fn the_helper_is_rolldowns_text() {
        assert!(DYNAMIC_IMPORT_HELPER_JS.contains("        new Error(\n"));
        assert!(!DYNAMIC_IMPORT_HELPER_JS.contains("@__PURE__"));
        assert!(DYNAMIC_IMPORT_HELPER_JS.starts_with(
            "export default (glob, path, segments) => {\n  const query = path.lastIndexOf('?');\n"
        ));
    }

    #[test]
    fn relative_js_specifiers_spell_like_rolldowns() {
        let base = Path::new("/app/src");
        assert_eq!(relative_js_specifier(Path::new("/app/src"), base), ".");
        assert_eq!(relative_js_specifier(Path::new("/app"), base), "..");
        assert_eq!(
            relative_js_specifier(Path::new("/app/lib/x.js"), base),
            "../lib/x.js"
        );
        assert_eq!(
            relative_js_specifier(Path::new("/app/src/./a/../b/_"), base),
            "./b/_"
        );
        assert_eq!(
            relative_js_specifier(Path::new("/app/src/.._"), base),
            "./.._"
        );
    }

    // The native plugin's `get_common_base` answers the project root when
    // the patterns' bases share nothing, so a pattern an alias takes
    // outside the root matches nothing beside one inside it; an earlier oj
    // walked the filesystem from `/`. Without a root, the bases are each
    // walked on their own, never `/`.
    #[test]
    fn bases_that_share_nothing_fall_back_to_the_root() {
        assert_eq!(
            common_base(&["/a/b/x".to_string(), "/a/b/y/z".to_string()]).as_deref(),
            Some("/a/b")
        );
        assert_eq!(common_base(&["/a/x".to_string(), "/b/y".to_string()]), None);
        assert_eq!(common_base(&[]), None);

        // An alias to a directory under another top-level directory than
        // the root's (one that does not exist: the walk must never reach
        // `/`, where it would find it is not there the slow way).
        let root = app("common-root", &["src/a.js", "src/b.js"]);
        let outside = format!("/oj-glob-nowhere-{}/ext", std::process::id());
        let entries = vec![("~ext".to_string(), outside.clone())];
        let alias = |id: &str| string_alias(&entries, id);
        let importer = root.join("src/main.js");
        let out = expand_source_aliased(
            "const m = import.meta.glob(['./*.js', '~ext/lib/*.js']);\n",
            &importer,
            Some(&root),
            &alias,
        );
        assert!(out.contains("./a.js") && out.contains("./b.js"), "{out}");
        // The call's own walk, with a root and without: the root, or each
        // base on its own.
        let calls = glob_patterns_aliased(
            "import.meta.glob(['./*.js', '~ext/lib/*.js'])",
            &importer,
            Some(&root),
            &alias,
        );
        let bases: Vec<String> = calls[0].matcher().bases().map(str::to_string).collect();
        assert_eq!(common_base(&bases), None, "{bases:?}");
        let in_root = calls[0].files_in(&root);
        assert_eq!(in_root.len(), 2, "{in_root:?}");
        let anywhere = calls[0].files();
        assert_eq!(anywhere, in_root);
        let _ = std::fs::remove_dir_all(&root);
    }

    // The native plugin's `has_dynamic_import` (`/\bimport\s*[(/]/`): the
    // word `import`, whitespace, then `(` or a comment's `/`. A
    // `source.contains("import(")` gate missed `import (` and
    // `import /* x */ (`, which the plugin rewrites.
    #[test]
    fn dynamic_imports_are_detected_as_the_native_plugin_detects_them() {
        assert!(has_dynamic_import("import(`./a/${b}.js`)"));
        assert!(has_dynamic_import("import (`./a/${b}.js`)"));
        assert!(has_dynamic_import("import\n  (`./a/${b}.js`)"));
        assert!(has_dynamic_import("import /* x */ (`./a/${b}.js`)"));
        assert!(!has_dynamic_import("reimport(x)"));
        assert!(!has_dynamic_import("import x from './x';"));
        assert!(!has_dynamic_import("const important = 1;"));
        assert!(!has_dynamic_import(""));
        for src in [
            "import (`./locales/${l}.js`);\n",
            "import /* x */ (`./locales/${l}.js`);\n",
        ] {
            let out = vite_dyn(src);
            assert!(
                out.contains("__variableDynamicImportRuntimeHelper(import.meta.glob(\"./locales/*.js\"), `./locales/${l}.js`, 3)"),
                "{src}: {out}"
            );
        }
    }

    // The plugin splices its replacement into the source (MagicString) and
    // prepends the helper's import without a line break: every other byte
    // stays as written, where a reprint through the codegen changed the
    // module's whitespace and comments.
    #[test]
    fn the_vite_rewrite_splices_and_keeps_the_rest_byte_for_byte() {
        let src = "const a = 1;  /* keep */\nimport(`./l/${l}.js`)\n";
        let out = vite_dyn(src);
        assert_eq!(
            out,
            "import __variableDynamicImportRuntimeHelper from \"\\0rolldown_dynamic_import_helper.js\";const a = 1;  /* keep */\n__variableDynamicImportRuntimeHelper(import.meta.glob(\"./l/*.js\"), `./l/${l}.js`, 3)\n"
        );
        // Two imports, and one inside another's argument list.
        let src =
            "f(import(`./a/${x}.js`), import(`./b/${y}.js`));\nconst z = import(`./c/${w}.js`);";
        let out = vite_dyn(src);
        assert!(out.ends_with(
            "f(__variableDynamicImportRuntimeHelper(import.meta.glob(\"./a/*.js\"), `./a/${x}.js`, 3), __variableDynamicImportRuntimeHelper(import.meta.glob(\"./b/*.js\"), `./b/${y}.js`, 3));\nconst z = __variableDynamicImportRuntimeHelper(import.meta.glob(\"./c/*.js\"), `./c/${w}.js`, 3);"
        ), "{out}");
    }

    // Vite resolves a conditional `imports` target with the environment's
    // conditions (resolve.exports): the target's keys in their own order,
    // the first that is a condition of the environment or `default`. The
    // client's are `module`, `browser`, `development|production`, `import`,
    // `default`; a fixed `import`, `browser`, `default` order took `./i/*`
    // here.
    #[test]
    fn a_conditional_subpath_import_walks_the_targets_keys_in_order() {
        let imports: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
            r##"{
                "#x/*": { "browser": "./b/*", "import": "./i/*" },
                "#y/*": { "node": "./n/*", "import": "./i/*", "browser": "./b/*" },
                "#z/*": { "require": "./r/*", "default": { "production": "./p/*", "development": "./d/*" } },
                "#w/*": { "node": "./n/*" },
                "#arr/*": [{ "node": "./n/*" }, "./a/*"]
            }"##,
        )
        .unwrap();
        let client = client_conditions(true);
        let target = |id: &str| subpath_imports_target(&imports, id, &client);
        assert_eq!(target("#x/tail.js").as_deref(), Some("./b/tail.js"));
        assert_eq!(target("#y/t.js").as_deref(), Some("./i/t.js"));
        assert_eq!(target("#z/t.js").as_deref(), Some("./p/t.js"));
        assert_eq!(target("#w/t.js"), None);
        assert_eq!(target("#arr/t.js").as_deref(), Some("./a/t.js"));
        let dev = client_conditions(false);
        assert_eq!(
            subpath_imports_target(&imports, "#z/t.js", &dev).as_deref(),
            Some("./d/t.js")
        );
        assert_eq!(
            subpath_imports_target(&imports, "#w/t.js", &["node", "default"]).as_deref(),
            Some("./n/t.js")
        );

        let root = app("sub-conditions", &["b/one.js", "i/one.js"]);
        std::fs::write(
            root.join("package.json"),
            r##"{ "name": "app", "imports": { "#x/*": { "browser": "./b/*", "import": "./i/*" } } }"##,
        )
        .unwrap();
        let glob = subpath_imports_glob(&root.join("src"), "#x/*.js").unwrap();
        assert!(glob.ends_with("/b/*.js"), "{glob}");
        let _ = std::fs::remove_dir_all(&root);
    }

    // The plugin normalizes what the resolver answers (`path_posix::normalize`):
    // `.` and `..` parts fold as runs of `/` do, a `..` at the start of a
    // relative path stays, and a trailing `/` stays.
    #[test]
    fn an_alias_replacement_is_posix_normalized() {
        assert_eq!(
            normalize_posix("/app/src//a/./b/../c.ts"),
            "/app/src/a/c.ts"
        );
        assert_eq!(normalize_posix("/app/../../x"), "/x");
        assert_eq!(normalize_posix("../a/../../b"), "../../b");
        assert_eq!(normalize_posix("a/b/"), "a/b/");
        assert_eq!(normalize_posix("./a"), "a");
        assert_eq!(normalize_posix(""), ".");
        assert_eq!(normalize_posix("a/.."), ".");
        let entries = vec![("@".to_string(), "/app/src/./lib/..".to_string())];
        assert_eq!(
            string_alias(&entries, "@/a/*.ts").as_deref(),
            Some("/app/src/a/*.ts")
        );
    }

    // A symlinked directory is walked once where it stands, and a link that
    // walks in circles stops at the directory already walked (the plugin's
    // `follow_link`).
    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_is_walked_once_and_not_in_circles() {
        let root = app("symlinks", &["src/real/a.js", "src/main.js"]);
        std::os::unix::fs::symlink(root.join("src/real"), root.join("src/linked")).unwrap();
        // A link back up to `src` itself: a cycle.
        std::os::unix::fs::symlink(root.join("src"), root.join("src/real/loop")).unwrap();
        let call = GlobCall {
            patterns: vec![format!("{}/src/**/*.js", escape_glob_path(&root))],
            exhaustive: false,
            case_sensitive: true,
        };
        let files: Vec<String> = call
            .files_in(&root)
            .iter()
            .map(|f| slash(f.strip_prefix(&root).unwrap()))
            .collect();
        assert!(files.contains(&"src/real/a.js".to_string()), "{files:?}");
        assert!(files.contains(&"src/linked/a.js".to_string()), "{files:?}");
        assert!(files.contains(&"src/main.js".to_string()), "{files:?}");
        assert!(
            !files.iter().any(|f| f.contains("loop/")),
            "the cycle is not followed: {files:?}"
        );
        assert_eq!(files.len(), 3, "{files:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
