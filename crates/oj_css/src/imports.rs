//! `@import` inlining and resolution, as Vite's postcss-import step does it.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use base64::Engine as _;

use crate::path::{
    is_external, node_modules_load_paths, normalize, read_package_json, strip_query, with_ext,
};
use crate::rebase::DirRebase;
use crate::resolve::{CssResolve, Missing};
use crate::sass::{compile_sass_tracing, is_sass, SassOptions};

const IMPORT: &str = "@import";

/// Inline plain `@import`s so the stylesheet carries the imported rules.
/// Relative imports resolve against the importer, bare ones through
/// `node_modules` (`style` / `main` entry). `layer(...)`, `supports(...)` and
/// external imports stay as written; inlined files' urls are rebased to
/// `file`'s directory.
///
/// Laid out as postcss-import (the copy Vite bundles) prints the result,
/// see [`Inliner::bundle`] and [`print_bundle`]: the first `@charset`, then
/// the imports it keeps and the empty `@layer`s, then the rules, an inlined
/// file's in place of its `@import`; an `@import` after a rule (anything but
/// a comment, `@charset`, an empty `@layer` or an import) is dropped with a
/// warning. A stylesheet without `@import` is left as it is (borrowed), as
/// Vite runs postcss-import only on one that has it.
pub fn inline_imports<'s>(source: &'s str, file: &Path) -> Result<Cow<'s, str>, String> {
    inline_imports_with(source, file, &CssResolve::default())
}

/// `inline_imports` with aliases and root-absolute specifiers.
pub fn inline_imports_with<'s>(
    source: &'s str,
    file: &Path,
    resolve: &CssResolve<'_>,
) -> Result<Cow<'s, str>, String> {
    inline_imports_collecting(source, file, resolve, &mut Vec::new())
}

/// `inline_imports_with`, appending every inlined file to `deps` (Vite's HMR
/// dependencies for the sheet).
pub fn inline_imports_collecting<'s>(
    source: &'s str,
    file: &Path,
    resolve: &CssResolve<'_>,
    deps: &mut Vec<PathBuf>,
) -> Result<Cow<'s, str>, String> {
    inline_imports_preprocessing(source, file, resolve, None, &[], deps)
}

/// `inline_imports_collecting`, also appending to `missing` every path an
/// `@import` was looked for at and not found before it resolved (the
/// candidates ahead of the hit: `./x` and `./x.css` beside the importer
/// before a package `x`, a load path's package directory that is not
/// there), from the imported Sass files' own lookups too. A file created
/// at one of them later changes what the sheet inlines.
pub fn inline_imports_tracing<'s>(
    source: &'s str,
    file: &Path,
    resolve: &CssResolve<'_>,
    deps: &mut Vec<PathBuf>,
    missing: &mut Missing,
) -> Result<Cow<'s, str>, String> {
    inline_imports_full(source, file, resolve, None, &[], deps, missing)
}

/// [`inline_imports_collecting`] with the environment's Sass options for an
/// imported preprocessor file. Vite's postcss-import `load` compiles an
/// imported `.scss` / `.sass` (`compileCSSPreprocessors`, with the
/// environment's `css.preprocessorOptions`: `sass_additional_data` and
/// `sass_load_paths` here) and inlines its CSS; a plain `.css` is read as
/// is. An imported Less or Stylus file is not compiled here (no compiler
/// in this crate) and is inlined as written.
pub fn inline_imports_preprocessing<'s>(
    source: &'s str,
    file: &Path,
    resolve: &CssResolve<'_>,
    sass_additional_data: Option<&str>,
    sass_load_paths: &[PathBuf],
    deps: &mut Vec<PathBuf>,
) -> Result<Cow<'s, str>, String> {
    inline_imports_full(
        source,
        file,
        resolve,
        sass_additional_data,
        sass_load_paths,
        deps,
        &mut Missing::default(),
    )
}

fn inline_imports_full<'s>(
    source: &'s str,
    file: &Path,
    resolve: &CssResolve<'_>,
    sass_additional_data: Option<&str>,
    sass_load_paths: &[PathBuf],
    deps: &mut Vec<PathBuf>,
    missing: &mut Missing,
) -> Result<Cow<'s, str>, String> {
    if !source.contains(IMPORT) {
        return Ok(Cow::Borrowed(source));
    }
    // postcss-import's `from` starts empty and `importedFiles[root]` is set
    // with no condition keys: the root is not on the import path, so a
    // cycle back to it inlines it once more, under any condition chain.
    let mut inliner = Inliner {
        stack: Vec::new(),
        resolve,
        deps,
        missing,
        inline: true,
        imported: HashMap::from([(normalize(file), HashSet::new())]),
        hashed: HashMap::new(),
        sass_additional_data,
        sass_load_paths,
    };
    let (statements, after) = parse_statements(source, &[]);
    let bundle = inliner.bundle(statements, file)?;
    Ok(Cow::Owned(print_bundle(bundle, after)))
}

const MAX_DEPTH: usize = 32;

struct Inliner<'a, 'r> {
    /// Files being inlined, for cycle detection (postcss-import's `from`).
    stack: Vec<PathBuf>,
    resolve: &'a CssResolve<'r>,
    deps: &'a mut Vec<PathBuf>,
    /// Where an import was looked for and not found before it resolved.
    missing: &'a mut Missing,
    /// Whether imports are inlined at all (`hoist_imports` only orders).
    inline: bool,
    /// postcss-import's `skipDuplicates` (its default): the files inlined
    /// so far, each under the condition chains (`formatImportPrelude` of
    /// every enclosing import, joined by `:`) it was inlined under; a
    /// second import of the file under the same chain is skipped, under
    /// another (a layer, a media query) inlined again. Keyed by the
    /// normalized path: `./t.css` from `src/` and `../t.css` from
    /// `src/c/` are one file.
    imported: HashMap<PathBuf, HashSet<String>>,
    /// The same for a file's text (by its hash), for a file with no
    /// `@import` of its own: two files of the same content are one.
    hashed: HashMap<u64, HashSet<String>>,
    /// `css.preprocessorOptions.scss` for an imported Sass file.
    sass_additional_data: Option<&'a str>,
    sass_load_paths: &'a [PathBuf],
}

/// An `@import`'s conditions, as postcss-import parses them: `layer` /
/// `layer(x)`, then `supports(...)`, then a media query.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cond {
    /// `Some("")` for an anonymous `layer`.
    layer: Option<String>,
    supports: Option<String>,
    media: Option<String>,
}

impl Cond {
    /// postcss-import's formatImportPrelude: `layer` or `layer(x)`, then
    /// `supports(...)`, then the media query, space-separated.
    fn prelude(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(layer) = &self.layer {
            parts.push(if layer.is_empty() {
                "layer".to_string()
            } else {
                format!("layer({layer})")
            });
        }
        if let Some(supports) = &self.supports {
            parts.push(format!("supports({supports})"));
        }
        if let Some(media) = &self.media {
            parts.push(media.clone());
        }
        parts.join(" ")
    }

    /// The at-rules applyConditions nests for the condition, outermost
    /// first: media, then supports, then layer.
    fn heads(&self, out: &mut Vec<String>) {
        if let Some(media) = &self.media {
            out.push(format!("@media {media}"));
        }
        if let Some(supports) = &self.supports {
            out.push(format!("@supports ({supports})"));
        }
        if let Some(layer) = &self.layer {
            out.push(format!("@layer {layer}").trim_end().to_string());
        }
    }

    /// How many at-rules [`Cond::heads`] nests.
    fn heads_len(&self) -> usize {
        [&self.media, &self.supports, &self.layer]
            .iter()
            .filter(|head| head.is_some())
            .count()
    }
}

/// postcss-import's base64EncodedConditionalImport: an import kept under a
/// condition chain carries the outermost condition on `prelude`, and each
/// further condition wraps the import so far in a `data:` url.
fn base64_conditional_import(prelude: &str, conditions: &[Cond]) -> String {
    let Some(first) = conditions.first() else {
        return prelude.to_string();
    };
    let mut params = format!("{prelude} {}", first.prelude());
    for cond in conditions[1..].iter().rev() {
        params = format!(
            "'data:text/css;base64,{}' {}",
            base64::engine::general_purpose::STANDARD.encode(format!("@import {params}")),
            cond.prelude()
        );
    }
    params
}

/// A top-level node of a stylesheet: the whitespace before it (postcss's
/// `raws.before`, None once postcss-import dropped it) and its text, from
/// its first character through its `;`, `}` or `*/`; or, after
/// [`apply_conditions`], a wrapper standing for a conditionally imported
/// file's run of nodes, printed inside the conditions' at-rules. The
/// root sheet's nodes borrow its text; an inlined file's own theirs
/// ([`Node::detach`]), as do the texts a rewrite made.
#[derive(Debug, Clone)]
struct Node<'a> {
    before: Option<Cow<'a, str>>,
    text: Cow<'a, str>,
    wrap: Option<Wrapper<'a>>,
    /// Set on the first node of an inlined file: the whitespace before the
    /// file's second node (None: the file has one node). When a wrapper is
    /// inserted before the node, postcss's `Root.normalize` gives the node
    /// that whitespace (its `prepend` case), or drops its own.
    first_of_file: Option<Option<Cow<'a, str>>>,
}

/// applyConditions' at-rules around one run of nodes (or one `@layer`
/// statement): the conditions of every enclosing import, outermost first.
#[derive(Debug, Clone)]
struct Wrapper<'a> {
    conds: Vec<Cond>,
    body: Vec<Node<'a>>,
}

impl Wrapper<'_> {
    fn heads(&self) -> Vec<String> {
        let mut heads = Vec::new();
        for cond in &self.conds {
            cond.heads(&mut heads);
        }
        heads
    }

    fn heads_len(&self) -> usize {
        self.conds.iter().map(Cond::heads_len).sum()
    }
}

impl<'a> Node<'a> {
    fn plain(before: &'a str, text: &'a str) -> Node<'a> {
        Node {
            before: Some(Cow::Borrowed(before)),
            text: Cow::Borrowed(text),
            wrap: None,
            first_of_file: None,
        }
    }

    /// `run` inside `cond`'s at-rules; a run that is one wrapper already (a
    /// grandchild's, wrapped by its own import) takes `cond` outermost.
    fn wrapped(cond: Cond, mut run: Vec<Node<'a>>) -> Node<'a> {
        if run.len() == 1 && run[0].wrap.is_some() {
            let mut node = run.pop().expect("one node");
            if let Some(wrap) = &mut node.wrap {
                wrap.conds.insert(0, cond);
            }
            return node;
        }
        Node {
            before: None,
            text: Cow::Borrowed(""),
            wrap: Some(Wrapper {
                conds: vec![cond],
                body: run,
            }),
            first_of_file: None,
        }
    }

    /// The node with its texts its own, outliving the sheet they were
    /// parsed from (an inlined file's, read for the inlining alone).
    fn detach(self) -> Node<'static> {
        let own = |text: Cow<'_, str>| Cow::Owned(text.into_owned());
        Node {
            before: self.before.map(own),
            text: own(self.text),
            wrap: self.wrap.map(|wrap| Wrapper {
                conds: wrap.conds,
                body: wrap.body.into_iter().map(Node::detach).collect(),
            }),
            first_of_file: self.first_of_file.map(|second| second.map(own)),
        }
    }

    fn is_comment(&self) -> bool {
        self.wrap.is_none() && self.text.starts_with("/*")
    }

    /// A rule or an at-rule with a block (postcss's `nodes`).
    fn has_block(&self) -> bool {
        self.wrap.is_some() || self.text.ends_with('}')
    }

    /// A blockless at-rule (an `@import`, a `@layer` statement).
    fn is_statement(&self) -> bool {
        self.wrap.is_none() && self.text.starts_with('@') && !self.text.contains('{')
    }

    fn rebase(&mut self, rebase: &DirRebase<'_, '_>) {
        match &mut self.wrap {
            Some(wrap) => {
                for node in &mut wrap.body {
                    node.rebase(rebase);
                }
            }
            None => {
                if let Some(text) = rebase.apply(&self.text) {
                    self.text = Cow::Owned(text);
                }
            }
        }
    }
}

/// postcss-import's statements (its parse-statements.js).
#[derive(Debug)]
enum Stmt<'a> {
    Charset(Node<'a>),
    /// `parsed` None: one postcss-import keeps for the browser (external,
    /// unresolvable, or carrying a query).
    Import {
        node: Node<'a>,
        parsed: Option<ParsedImport>,
        /// The first statement of an inlined file (`child.parent`): the
        /// whitespace before it goes (applyRaws).
        first_of_child: bool,
        /// The conditions of the enclosing imports and its own.
        conditions: Vec<Cond>,
    },
    /// An empty `@layer a, b;`.
    Layer {
        node: Node<'a>,
        first_of_child: bool,
        /// The conditions of the enclosing imports.
        conditions: Vec<Cond>,
    },
    /// A run of anything else: rules, comments, at-rules with blocks.
    Nodes(Vec<Node<'a>>),
}

impl<'a> Stmt<'a> {
    fn into_nodes(self) -> Vec<Node<'a>> {
        match self {
            Stmt::Charset(node) | Stmt::Import { node, .. } | Stmt::Layer { node, .. } => {
                vec![node]
            }
            Stmt::Nodes(nodes) => nodes,
        }
    }

    fn nodes(&self) -> &[Node<'a>] {
        match self {
            Stmt::Charset(node) | Stmt::Import { node, .. } | Stmt::Layer { node, .. } => {
                std::slice::from_ref(node)
            }
            Stmt::Nodes(nodes) => nodes,
        }
    }

    fn nodes_mut(&mut self) -> &mut [Node<'a>] {
        match self {
            Stmt::Charset(node) | Stmt::Import { node, .. } | Stmt::Layer { node, .. } => {
                std::slice::from_mut(node)
            }
            Stmt::Nodes(nodes) => nodes,
        }
    }

    /// The statement with its nodes' texts their own ([`Node::detach`]).
    fn detach(self) -> Stmt<'static> {
        match self {
            Stmt::Charset(node) => Stmt::Charset(node.detach()),
            Stmt::Import {
                node,
                parsed,
                first_of_child,
                conditions,
            } => Stmt::Import {
                node: node.detach(),
                parsed,
                first_of_child,
                conditions,
            },
            Stmt::Layer {
                node,
                first_of_child,
                conditions,
            } => Stmt::Layer {
                node: node.detach(),
                first_of_child,
                conditions,
            },
            Stmt::Nodes(nodes) => Stmt::Nodes(nodes.into_iter().map(Node::detach).collect()),
        }
    }

    /// Every node's text with its urls rebased to the inlining sheet's
    /// directory.
    fn rebase(&mut self, rebase: &DirRebase<'_, '_>) {
        for node in self.nodes_mut() {
            node.rebase(rebase);
        }
    }

    fn mark_first_of_child(&mut self) {
        match self {
            Stmt::Import { first_of_child, .. } | Stmt::Layer { first_of_child, .. } => {
                *first_of_child = true;
            }
            Stmt::Charset(_) | Stmt::Nodes(_) => {}
        }
    }
}

/// The top-level statements of `css` as postcss-import reads them, and the
/// sheet's trailing whitespace (the root's `after`). `chain` is the
/// conditions of the imports the sheet is inlined under.
fn parse_statements<'a>(css: &'a str, chain: &[Cond]) -> (Vec<Stmt<'a>>, &'a str) {
    let mut statements = Vec::new();
    let mut run: Vec<Node<'a>> = Vec::new();
    // postcss-import's `encounteredNonImportNodes`: a node that is neither
    // a comment nor an at-rule (a rule). An empty `@layer` after one is a
    // plain node, not a layer statement to hoist.
    let mut saw_rule = false;
    // parseImport walks back from an import over comments and imports,
    // then over comments, `@charset`s and empty `@layer`s; anything else
    // on the way (a rule, a block, or a layer or charset met after an
    // import) makes the import a warning, and the statement goes.
    let mut blocked = false;
    let mut saw_import = false;
    let mut first = true;
    let mut rest = css;
    loop {
        let trimmed = rest.trim_start();
        let before = &rest[..rest.len() - trimmed.len()];
        if trimmed.is_empty() {
            if !run.is_empty() {
                statements.push(Stmt::Nodes(run));
            }
            return (statements, before);
        }
        let len = node_len(trimmed);
        let text = &trimmed[..len];
        let node = Node::plain(before, text);
        rest = &trimmed[len..];
        let is_first = std::mem::take(&mut first);
        let kind = blockless_at_rule(text);
        if kind.is_none() && !node.is_comment() && !text.starts_with('@') {
            saw_rule = true;
        }
        // A statement of its own, or (Err) a node of the current run.
        let statement = match kind {
            Some("charset") => {
                if !is_first {
                    eprintln!(
                        "oj: css warning: @charset must precede all other statements; `{}` dropped",
                        node.text
                    );
                    continue;
                }
                Ok(Stmt::Charset(node))
            }
            Some("import") => {
                if blocked {
                    eprintln!(
                        "oj: css warning: @import statements must precede all other statements (besides @charset or empty @layer) and be consecutive; `{}` dropped",
                        node.text
                    );
                    continue;
                }
                saw_import = true;
                let parsed = ParsedImport::parse(&node.text[IMPORT.len()..]);
                let mut conditions = chain.to_vec();
                conditions.extend(parsed.as_ref().and_then(|p| p.cond.clone()));
                Ok(Stmt::Import {
                    node,
                    parsed,
                    first_of_child: false,
                    conditions,
                })
            }
            Some("layer") if !saw_rule => {
                blocked |= saw_import;
                Ok(Stmt::Layer {
                    node,
                    first_of_child: false,
                    conditions: chain.to_vec(),
                })
            }
            _ => Err(node),
        };
        match statement {
            Ok(statement) => {
                if !run.is_empty() {
                    statements.push(Stmt::Nodes(std::mem::take(&mut run)));
                }
                statements.push(statement);
            }
            Err(node) => {
                blocked |= !node.is_comment();
                run.push(node);
            }
        }
    }
}

/// The bytes of the node `s` starts with: a comment through its `*/`, a
/// statement through its `;` (outside strings and parentheses) or its block's
/// closing `}`; the rest of `s` when neither comes.
pub(crate) fn node_len(s: &str) -> usize {
    if let Some(body) = s.strip_prefix("/*") {
        return body.find("*/").map_or(s.len(), |end| 2 + end + 2);
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut parens = 0usize;
    let mut braces = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(_) if b == b'\\' => i += 1,
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    i = s[i + 2..]
                        .find("*/")
                        .map_or(bytes.len(), |end| i + 2 + end + 2);
                    continue;
                }
                b'(' => parens += 1,
                b')' => parens = parens.saturating_sub(1),
                b'{' => braces += 1,
                b'}' => {
                    braces = braces.saturating_sub(1);
                    if braces == 0 {
                        return i + 1;
                    }
                }
                b';' if braces == 0 && parens == 0 => return i + 1,
                _ => {}
            },
        }
        i += 1;
    }
    s.len()
}

/// The name of a blockless at-rule statement (`@import …;`), else None. The
/// last statement of a sheet may lack its `;`: postcss reads an at-rule
/// that reaches the end of the input without a block all the same.
fn blockless_at_rule(text: &str) -> Option<&str> {
    let name = text.strip_prefix('@')?;
    if !text.ends_with(';') && text.contains('{') {
        return None;
    }
    let end = name
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(name.len());
    Some(&name[..end])
}

impl Inliner<'_, '_> {
    /// postcss-import's parseStyles for one file: its statements, each
    /// inlinable `@import` replaced by its file's (recursively), ordered as
    /// the plugin orders them: the first `@charset`, then the imports it
    /// keeps and the empty `@layer`s (an inlined file's included), then the
    /// rest. Each statement carries the conditions of the imports it is
    /// inlined under (see [`parse_statements`]).
    fn bundle<'s>(
        &mut self,
        statements: Vec<Stmt<'s>>,
        file: &Path,
    ) -> Result<Vec<Stmt<'s>>, String> {
        let dir = file.parent().unwrap_or(Path::new("."));
        let mut charset: Option<Stmt<'s>> = None;
        let mut before_bundle: Vec<Stmt<'s>> = Vec::new();
        let mut bundle: Vec<Stmt<'s>> = Vec::new();
        for statement in statements {
            match statement {
                Stmt::Charset(_) => {
                    if charset.is_none() {
                        charset = Some(statement);
                    }
                }
                Stmt::Layer { .. } => before_bundle.push(statement),
                Stmt::Nodes(nodes) => bundle.push(Stmt::Nodes(nodes)),
                Stmt::Import {
                    mut node,
                    parsed,
                    first_of_child,
                    conditions: chain,
                } => {
                    let target = match &parsed {
                        Some(import)
                            if import.processable
                                && self.inline
                                && self.stack.len() <= MAX_DEPTH =>
                        {
                            // Normalized, like the absolute path Vite's
                            // resolver hands postcss-import.
                            resolve_css_import_tracing(
                                &import.spec,
                                dir,
                                self.resolve,
                                self.missing,
                            )?
                            .map(|target| normalize(&target))
                        }
                        _ => None,
                    };
                    let Some(target) = target else {
                        // Kept for the browser. Under conditions its params
                        // carry them (applyConditions on an import). Vite
                        // fails the build on a relative import its resolver
                        // cannot find; here it is kept as written.
                        if let Some(import) = &parsed {
                            if self.inline
                                && import.processable
                                && (import.spec.starts_with("./") || import.spec.starts_with("../"))
                            {
                                eprintln!(
                                    "oj: css warning in {}: cannot resolve @import \"{}\"",
                                    file.display(),
                                    import.spec
                                );
                            }
                            if !chain.is_empty() {
                                node.text = Cow::Owned(format!(
                                    "@import {}{}",
                                    base64_conditional_import(&import.full_uri, &chain),
                                    if import.terminated { ";" } else { "" }
                                ));
                            }
                        }
                        before_bundle.push(Stmt::Import {
                            node,
                            parsed: None,
                            first_of_child,
                            conditions: chain,
                        });
                        continue;
                    };
                    let import = parsed.expect("a resolved import was parsed");
                    // The import's condition chain: the enclosing imports'
                    // and its own (postcss-import's `stmt.conditions`).
                    let key = chain
                        .iter()
                        .map(Cond::prelude)
                        .collect::<Vec<_>>()
                        .join(":");
                    // loadImportContent: a file inlined under this chain
                    // already is skipped (marked before the cycle check and
                    // the read, as the plugin marks it); then a cycle; then
                    // an empty file (warned, nothing inlined); then a file
                    // whose text was inlined under this chain.
                    if !self
                        .imported
                        .entry(target.clone())
                        .or_default()
                        .insert(key.clone())
                        || self.stack.contains(&target)
                    {
                        continue;
                    }
                    let mut child = std::fs::read_to_string(&target).map_err(|e| {
                        format!(
                            "cannot read @import {} ({}): {e}",
                            import.spec,
                            target.display()
                        )
                    })?;
                    self.deps.push(target.clone());
                    // postcss-import's `load` (Vite's) compiles a
                    // preprocessor file and inlines its CSS.
                    if is_sass(&target.to_string_lossy()) {
                        child = compile_sass_tracing(
                            &child,
                            &SassOptions {
                                load_dir: target.parent(),
                                additional_data: self.sass_additional_data,
                                load_paths: self.sass_load_paths,
                                resolve: *self.resolve,
                            },
                            self.deps,
                            self.missing,
                        )
                        .map_err(|e| format!("@import {}: {e}", import.spec))?;
                    }
                    if child.trim().is_empty() {
                        eprintln!(
                            "oj: css warning in {}: {} is empty",
                            file.display(),
                            target.display()
                        );
                        continue;
                    }
                    let text_hash = {
                        let mut hasher = DefaultHasher::new();
                        child.hash(&mut hasher);
                        hasher.finish()
                    };
                    if self
                        .hashed
                        .get(&text_hash)
                        .is_some_and(|keys| keys.contains(&key))
                    {
                        continue;
                    }
                    self.stack.push(target.clone());
                    let child_dir = target.parent().unwrap_or(Path::new("."));
                    // The file's text lives for this inlining alone: its
                    // nodes take their own copies.
                    let (child_statements, _) = parse_statements(&child, &chain);
                    let mut child_statements: Vec<Stmt<'s>> =
                        child_statements.into_iter().map(Stmt::detach).collect();
                    tag_first_of_file(&mut child_statements);
                    if !child_statements
                        .iter()
                        .any(|s| matches!(s, Stmt::Import { .. }))
                    {
                        self.hashed
                            .entry(text_hash)
                            .or_default()
                            .insert(key.clone());
                    }
                    let mut children = self.bundle(child_statements, &target)?;
                    self.stack.pop();
                    // The file's urls and kept imports, relative to this one.
                    if let Some(rebase) = DirRebase::new(child_dir, dir, self.resolve) {
                        for child in &mut children {
                            child.rebase(&rebase);
                        }
                    }
                    if let Some(cond) = &import.cond {
                        // postcss-import's applyConditions: each run of the
                        // file's nodes inside the import's conditions, a
                        // block of its own; its kept imports and layers
                        // stay ahead of it.
                        for child in &mut children {
                            if let Stmt::Nodes(run) = child {
                                let run = std::mem::take(run);
                                *child = Stmt::Nodes(vec![Node::wrapped(cond.clone(), run)]);
                            }
                        }
                    }
                    for (i, mut child) in children.into_iter().enumerate() {
                        if i == 0 {
                            child.mark_first_of_child();
                        }
                        match child {
                            Stmt::Charset(_) => {
                                if charset.is_none() {
                                    charset = Some(child);
                                }
                            }
                            Stmt::Import { .. } | Stmt::Layer { .. } => before_bundle.push(child),
                            Stmt::Nodes(_) => bundle.push(child),
                        }
                    }
                }
            }
        }
        let mut out = Vec::with_capacity(1 + before_bundle.len() + bundle.len());
        out.extend(charset);
        out.extend(before_bundle);
        out.extend(bundle);
        Ok(out)
    }
}

/// The first node of an inlined file remembers the whitespace before the
/// file's second node (see [`Node::first_of_file`]).
fn tag_first_of_file(statements: &mut [Stmt<'_>]) {
    let second_before = statements
        .iter()
        .flat_map(Stmt::nodes)
        .nth(1)
        .and_then(|node| node.before.clone());
    if let Some(first) = statements.iter_mut().flat_map(Stmt::nodes_mut).next() {
        first.first_of_file = Some(second_before);
    }
}

/// postcss-import's applyRaws: after the first statement, a run of nodes
/// loses the whitespace before its first node, and so does the first
/// statement of an inlined file.
fn apply_raws(bundle: &mut [Stmt<'_>]) {
    for statement in bundle.iter_mut().skip(1) {
        match statement {
            Stmt::Nodes(nodes) => {
                if let Some(first) = nodes.first_mut() {
                    first.before = None;
                }
            }
            Stmt::Import {
                node,
                first_of_child: true,
                ..
            }
            | Stmt::Layer {
                node,
                first_of_child: true,
                ..
            } => node.before = None,
            Stmt::Import { .. } | Stmt::Layer { .. } | Stmt::Charset(_) => {}
        }
    }
}

/// postcss-import's applyConditions, after applyRaws: a `@layer` statement
/// under conditions before the last kept import, or any one strictly
/// between two kept imports, becomes an `@import` of itself as a `data:`
/// url (the statement's text without its `;`, as `node.toString()` prints
/// it) under its conditions; another `@layer` statement under conditions
/// is wrapped like a run of nodes. A wrapper takes the whitespace of the
/// node it is inserted before, which in turn takes the whitespace before
/// its file's second node when it was the file's first, and a linebreak
/// when it has none.
fn apply_conditions(bundle: &mut [Stmt<'_>]) {
    let first_import = bundle.iter().position(|s| matches!(s, Stmt::Import { .. }));
    let last_import = bundle
        .iter()
        .rposition(|s| matches!(s, Stmt::Import { .. }));
    for (index, stmt) in bundle.iter_mut().enumerate() {
        if let Stmt::Layer {
            node,
            first_of_child,
            conditions,
        } = stmt
        {
            if conditions.is_empty() {
                continue;
            }
            let before_last = last_import.is_some_and(|last| index < last);
            let between = first_import.is_some_and(|first| index > first) && before_last;
            if before_last || between {
                let data = format!(
                    "'data:text/css;base64,{}'",
                    base64::engine::general_purpose::STANDARD
                        .encode(node.text.trim_end_matches(';'))
                );
                node.text = Cow::Owned(format!(
                    "@import {};",
                    base64_conditional_import(&data, conditions)
                ));
                *stmt = Stmt::Import {
                    node: std::mem::take(node),
                    parsed: None,
                    first_of_child: *first_of_child,
                    conditions: std::mem::take(conditions),
                };
                continue;
            }
            let layer = std::mem::take(node);
            let mut wrapper = Node::wrapped(conditions[0].clone(), vec![layer]);
            if let Some(wrap) = &mut wrapper.wrap {
                wrap.conds.extend(conditions[1..].iter().cloned());
            }
            *stmt = Stmt::Nodes(vec![wrapper]);
        }
        if let Stmt::Nodes(run) = stmt {
            if let [node] = run.as_mut_slice() {
                if let Some(wrap) = &mut node.wrap {
                    let Some(first) = wrap.body.first_mut() else {
                        continue;
                    };
                    if index == 0 {
                        node.before = first.before.clone();
                    } else {
                        first.before = None;
                    }
                    let before = match first.first_of_file.take() {
                        Some(second) => second,
                        None => first.before.take(),
                    };
                    first.before = Some(
                        before
                            .filter(|b| !b.is_empty())
                            .unwrap_or(Cow::Borrowed("\n")),
                    );
                }
            }
        }
    }
}

impl Default for Node<'_> {
    fn default() -> Self {
        Node::plain("", "")
    }
}

/// The bundle as postcss prints it once postcss-import appended its nodes
/// to the emptied root (applyStyles): a node without whitespace before it
/// takes the previous node's (`Root.normalize`), unless that is the root's
/// first node; one still without gets what the stringifier detects from the
/// sheet (`rawBeforeRule`, `rawBeforeComment`, `rawBeforeDecl`): the first
/// rule's own whitespace, a linebreak when none has any. A wrapper's
/// at-rules, having no raws of their own, take the detected ones too: the
/// space before `{` (`rawBeforeOpen`), the whitespace before `}`
/// (`rawBeforeClose`, indented per nesting level by `rawIndent`). `after`
/// is the sheet's trailing whitespace.
fn print_bundle(mut bundle: Vec<Stmt<'_>>, after: &str) -> String {
    apply_raws(&mut bundle);
    apply_conditions(&mut bundle);
    let mut nodes: Vec<Node<'_>> = Vec::new();
    for statement in bundle {
        for mut node in statement.into_nodes() {
            if node.before.is_none() && nodes.len() >= 2 {
                node.before = nodes.last().and_then(|n| n.before.clone());
            }
            nodes.push(node);
        }
    }
    let detected = Detected::from(&nodes);
    let mut out = String::with_capacity(nodes.iter().map(|n| n.text.len() + 2).sum());
    print_nodes(&mut out, &nodes, 0, &detected);
    out.push_str(after);
    out
}

/// What postcss's stringifier detects from the sheet for a raw a node
/// lacks (its `raw*` methods), each the first found walking the sheet.
struct Detected {
    /// `rawBeforeRule`: a rule's or block at-rule's whitespace, not the
    /// root's first node's.
    before_rule: String,
    /// `rawBeforeComment`: a comment's, else `rawBeforeDecl`, else
    /// `before_rule`.
    before_comment: String,
    /// `rawBeforeOpen`: the whitespace between a prelude and its `{` or `;`
    /// (a comment has none).
    between: String,
    /// `rawBeforeClose`: the whitespace before a non-empty block's `}`.
    after: String,
    /// `rawIndent`: the last line of the whitespace before a node two
    /// levels down.
    indent: String,
    /// `rawSemicolon`: whether a block's last declaration ends in `;`.
    semicolon: bool,
}

/// A node met walking the sheet depth first: a node at `depth` (and
/// whether it is the root's first), or a wrapper's nested at-rule, which
/// has no raws.
enum Seen<'n, 'a> {
    Node(&'n Node<'a>, usize, bool),
    Head,
}

fn walk<'n, 'a>(
    nodes: &'n [Node<'a>],
    depth: usize,
    f: &mut dyn FnMut(Seen<'n, 'a>) -> bool,
) -> bool {
    for (i, node) in nodes.iter().enumerate() {
        if f(Seen::Node(node, depth, depth == 0 && i == 0)) {
            return true;
        }
        if let Some(wrap) = &node.wrap {
            let heads = wrap.heads_len();
            for _ in 1..heads {
                if f(Seen::Head) {
                    return true;
                }
            }
            if walk(&wrap.body, depth + heads, f) {
                return true;
            }
        }
    }
    false
}

/// `ws` without what follows its last linebreak (postcss's
/// `value.replace(/[^\n]+$/, '')`, applied when the value has one).
fn strip_indent(ws: &str) -> String {
    match ws.rfind('\n') {
        Some(at) => ws[..=at].to_string(),
        None => ws.to_string(),
    }
}

impl Detected {
    fn from(nodes: &[Node<'_>]) -> Detected {
        let mut before_rule = None;
        walk(nodes, 0, &mut |seen| match seen {
            Seen::Node(node, _, root_first)
                if node.has_block() && !root_first && node.before.is_some() =>
            {
                before_rule = node.before.as_deref().map(strip_indent);
                true
            }
            _ => false,
        });
        let before_rule = before_rule.unwrap_or_else(|| "\n".to_string());
        let mut before_comment = None;
        walk(nodes, 0, &mut |seen| match seen {
            Seen::Node(node, _, _) if node.is_comment() && node.before.is_some() => {
                before_comment = node.before.as_deref().map(strip_indent);
                true
            }
            _ => false,
        });
        let before_comment = before_comment
            .or_else(|| first_declaration_before(nodes).as_deref().map(strip_indent))
            .unwrap_or_else(|| before_rule.clone());
        let mut between = None;
        walk(nodes, 0, &mut |seen| match seen {
            Seen::Node(node, _, _) if node.wrap.is_none() && !node.is_comment() => {
                between = Some(between_of(&node.text));
                true
            }
            _ => false,
        });
        let mut after = None;
        walk(nodes, 0, &mut |seen| match seen {
            Seen::Node(node, _, _)
                if node.wrap.is_none()
                    && block_body(&node.text).is_some_and(|b| !b.trim().is_empty()) =>
            {
                let inner = &node.text[..node.text.len() - 1];
                let ws = &inner[inner.trim_end().len()..];
                after = Some(if ws.contains('\n') {
                    strip_indent(ws)
                } else {
                    ws.to_string()
                });
                true
            }
            _ => false,
        });
        let mut indent = None;
        walk(nodes, 0, &mut |seen| match seen {
            Seen::Node(node, 0, _) if node.wrap.is_none() => match block_body(&node.text) {
                Some(body) if !body.trim().is_empty() => {
                    let lead = &body[..body.len() - body.trim_start().len()];
                    indent = Some(lead.rsplit('\n').next().unwrap_or("").to_string());
                    true
                }
                _ => false,
            },
            Seen::Node(node, 1, _) if node.before.is_some() => {
                let before = node.before.as_deref().unwrap_or("");
                indent = Some(before.rsplit('\n').next().unwrap_or("").to_string());
                true
            }
            _ => false,
        });
        let mut semicolon = None;
        walk(nodes, 0, &mut |seen| match seen {
            Seen::Node(node, _, _) if node.wrap.is_none() => match block_semicolon(&node.text) {
                Some(value) => {
                    semicolon = Some(value);
                    true
                }
                None => false,
            },
            _ => false,
        });
        Detected {
            before_rule,
            before_comment,
            between: between.unwrap_or_else(|| " ".to_string()),
            after: after.unwrap_or_else(|| "\n".to_string()),
            indent: indent.unwrap_or_else(|| "    ".to_string()),
            semicolon: semicolon.unwrap_or(false),
        }
    }

    /// A detected `before` or `after` for a node `depth` levels down: with
    /// a linebreak in it, the indent once per level (postcss's
    /// `beforeAfter`).
    fn indented(&self, value: &str, depth: usize) -> String {
        if value.contains('\n') {
            format!("{value}{}", self.indent.repeat(depth))
        } else {
            value.to_string()
        }
    }
}

fn print_nodes(out: &mut String, nodes: &[Node<'_>], depth: usize, d: &Detected) {
    for (i, node) in nodes.iter().enumerate() {
        match &node.before {
            Some(before) => out.push_str(before),
            None if depth == 0 && i == 0 => {}
            None if node.is_comment() => out.push_str(&d.indented(&d.before_comment, depth)),
            None => out.push_str(&d.indented(&d.before_rule, depth)),
        }
        match &node.wrap {
            Some(wrap) => {
                let heads = wrap.heads();
                for (h, head) in heads.iter().enumerate() {
                    if h > 0 {
                        out.push_str(&d.indented(&d.before_rule, depth + h));
                    }
                    out.push_str(head);
                    out.push_str(&d.between);
                    out.push('{');
                }
                print_nodes(out, &wrap.body, depth + heads.len(), d);
                for h in (0..heads.len()).rev() {
                    out.push_str(&d.indented(&d.after, depth + h));
                    out.push('}');
                }
            }
            None => {
                // postcss's stringifier terminates a blockless at-rule
                // itself: always when another node follows, and for the
                // last node of a body when its `semicolon` raw says so.
                // The sheet's own statements print as written at the root
                // (its raw is the parsed one); a wrapper's at-rule, made by
                // postcss-import with no raws, takes the detected
                // `semicolon`: `@media screen{\n@layer n1 }` when the
                // sheet's declarations end without `;`.
                let terminated = i + 1 < nodes.len() || d.semicolon;
                let statement = node.is_statement();
                let text = node.text.trim_end();
                if statement && depth > 0 && !terminated && text.ends_with(';') {
                    out.push_str(text.strip_suffix(';').unwrap_or(text));
                } else {
                    out.push_str(&node.text);
                }
                if statement && !text.ends_with(';') && terminated {
                    out.push(';');
                }
            }
        }
    }
}

/// The whitespace between a node's prelude and its `{`, or before the `;`
/// of a blockless at-rule (postcss's `raws.between`).
fn between_of(text: &str) -> String {
    let prelude = match block_open(text) {
        Some(open) => &text[..open],
        None => text.strip_suffix(';').unwrap_or(text),
    };
    prelude[prelude.trim_end().len()..].to_string()
}

/// The byte of the `{` opening `text`'s block, outside strings,
/// parentheses and comments.
fn block_open(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut parens = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(_) if b == b'\\' => i += 1,
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None => match b {
                b'\\' => i += 1,
                b'"' | b'\'' => quote = Some(b),
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    i = text[i + 2..]
                        .find("*/")
                        .map_or(bytes.len(), |end| i + 2 + end + 2);
                    continue;
                }
                b'(' => parens += 1,
                b')' => parens = parens.saturating_sub(1),
                b'{' if parens == 0 => return Some(i),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

/// The text inside a block node's braces.
fn block_body(text: &str) -> Option<&str> {
    let inner = text.strip_suffix('}')?;
    let open = block_open(inner)?;
    Some(&inner[open + 1..])
}

/// Whether the last declaration of the block `text` ends in `;`, looking
/// into the last nested block while the last child is one; None for a
/// block without declarations.
fn block_semicolon(text: &str) -> Option<bool> {
    let mut body = block_body(text)?;
    loop {
        let trimmed = body.trim_end();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.ends_with(';') {
            return Some(true);
        }
        if !trimmed.ends_with('}') {
            return Some(false);
        }
        // The last child is a block: its opening brace is the last one at
        // depth zero scanning back.
        let mut depth = 0usize;
        let open = trimmed.char_indices().rev().find(|&(_, c)| {
            match c {
                '}' => depth += 1,
                '{' => depth -= 1,
                _ => {}
            }
            c == '{' && depth == 0
        })?;
        body = &trimmed[open.0 + 1..trimmed.len() - 1];
    }
}

/// The whitespace before the first declaration of the sheet (postcss's
/// `rawBeforeDecl` walk): the first block's first node, when it is one.
fn first_declaration_before(nodes: &[Node<'_>]) -> Option<String> {
    let mut found: Option<Option<String>> = None;
    walk(nodes, 0, &mut |seen| match seen {
        Seen::Node(node, _, _) if node.wrap.is_none() && node.has_block() => {
            found = Some(block_body(&node.text).and_then(|inner| {
                let trimmed = inner.trim_start();
                let end = trimmed.find([';', '{', '}']).unwrap_or(trimmed.len());
                let first = &trimmed[..end];
                (!first.starts_with("/*")
                    && first.contains(':')
                    && !trimmed[end..].starts_with('{'))
                .then(|| inner[..inner.len() - trimmed.len()].to_string())
            }));
            true
        }
        _ => false,
    });
    found.flatten()
}

/// The statements of `css` in postcss-import's order, nothing inlined: the
/// imports it keeps lead (after the first `@charset` and the empty
/// `@layer`s), and one after a rule is dropped.
#[cfg(test)]
fn hoist_imports(css: &str) -> String {
    let (statements, after) = parse_statements(css, &[]);
    let mut inliner = Inliner {
        stack: Vec::new(),
        resolve: &CssResolve::default(),
        deps: &mut Vec::new(),
        missing: &mut Missing::default(),
        inline: false,
        imported: HashMap::new(),
        hashed: HashMap::new(),
        sass_additional_data: None,
        sass_load_paths: &[],
    };
    match inliner.bundle(statements, Path::new("style.css")) {
        Ok(bundle) => print_bundle(bundle, after),
        Err(_) => css.to_string(),
    }
}

/// The contents of the string `s` opens with and the bytes through its
/// closing quote.
fn quoted(s: &str) -> Option<(&str, usize)> {
    let quote = s.chars().next().filter(|&q| q == '"' || q == '\'')?;
    let close = s[1..].find(quote)?;
    Some((&s[1..1 + close], close + 2))
}

/// The `;` ending the statement `s` starts, skipping strings and parens (a
/// Google Fonts url carries `;`s), as PostCSS's tokenizer does. None when a
/// block opens or closes first, or the input ends.
fn statement_end(s: &str) -> Option<usize> {
    let mut quote = None;
    let mut depth = 0usize;
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match (quote, c) {
            (Some(_), '\\') => {
                chars.next();
            }
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, ';') if depth == 0 => return Some(i),
            (None, '{' | '}') => return None,
            _ => {}
        }
    }
    None
}

/// The specifier an `@import` names (`"x"`, `'x'`, `url(x)`, `url("x")`)
/// and the bytes of `after` (what follows `@import`) through it.
fn import_target(after: &str) -> Option<(&str, usize)> {
    let trimmed = after.trim_start();
    let ws = after.len() - trimmed.len();
    let (spec, used) = if let Some(inner) = trimmed.strip_prefix("url(") {
        let body = inner.trim_start();
        let lead = inner.len() - body.len();
        let (raw, close) = match quoted(body) {
            Some((raw, end)) => (raw, lead + end + body[end..].find(')')?),
            None => {
                let close = inner.find(')')?;
                (inner[..close].trim(), close)
            }
        };
        (raw, "url(".len() + close + 1)
    } else {
        quoted(trimmed)?
    };
    Some((spec, ws + used))
}

/// The `)` closing a group whose `(` precedes `s`.
fn close_paren(s: &str) -> Option<usize> {
    let mut depth = 1usize;
    let mut quote = None;
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// An `@import` as postcss-import parses it: its url, its conditions, and
/// whether the plugin inlines it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedImport {
    spec: String,
    /// The url as written (`"x"`, `url(x)`): postcss-import's `fullUri`.
    full_uri: String,
    cond: Option<Cond>,
    /// Not external and without a query (`./x.css?inline`): postcss-import's
    /// isProcessableURL leaves a URL with a search string alone.
    processable: bool,
    /// Ends in `;` (the last statement of a sheet may not).
    terminated: bool,
}

impl ParsedImport {
    /// None for an import without a url, which stays as written.
    fn parse(after: &str) -> Option<ParsedImport> {
        let (spec, used) = import_target(after)?;
        if spec.is_empty() {
            return None;
        }
        let full_uri = after[..used].trim_start().to_string();
        let tail = &after[used..];
        let (semi, terminated) = match statement_end(tail) {
            Some(semi) => (semi, true),
            None if !tail.contains(['{', '}']) => (tail.len(), false),
            None => return None,
        };
        let processable =
            !is_external(spec) && !spec.split_once('?').is_some_and(|(_, q)| !q.is_empty());
        let mut cond = tail[..semi].trim();
        let mut layer = None;
        if let Some(inner) = cond.strip_prefix("layer(") {
            let close = close_paren(inner)?;
            layer = Some(inner[..close].trim().to_string());
            cond = inner[close + 1..].trim_start();
        } else if let Some(rest) = cond
            .strip_prefix("layer")
            .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
        {
            layer = Some(String::new());
            cond = rest.trim_start();
        }
        let mut supports = None;
        if let Some(inner) = cond.strip_prefix("supports(") {
            let close = close_paren(inner)?;
            supports = Some(inner[..close].trim().to_string());
            cond = inner[close + 1..].trim_start();
        }
        let media = (!cond.is_empty()).then(|| cond.to_string());
        let cond = (layer.is_some() || supports.is_some() || media.is_some()).then_some(Cond {
            layer,
            supports,
            media,
        });
        Some(ParsedImport {
            spec: spec.to_string(),
            full_uri,
            cond,
            processable,
            terminated,
        })
    }
}

/// postcss-import's order: relative to the importer, then a node_modules
/// package (its `style` / `main` entry, or a file inside it); `~` accepted.
pub fn resolve_css_import(spec: &str, dir: &Path) -> Option<PathBuf> {
    // No dedupe list, so nothing here can fail.
    resolve_css_import_with(spec, dir, &CssResolve::default()).unwrap_or(None)
}
/// `resolve_css_import` after Vite's alias and root-absolute steps. A path
/// alias resolves there, a package alias continues as a bare specifier; `/x`
/// is the public file, else a file under the root, else a real absolute path.
/// An error where the root's copy of a `resolve.dedupe` package rejects the
/// import (its `exports` hide it): the importer's own copy is not an answer
/// then, so a caller reports it instead of reading the import as unresolved.
pub fn resolve_css_import_with(
    spec: &str,
    dir: &Path,
    resolve: &CssResolve<'_>,
) -> Result<Option<PathBuf>, String> {
    resolve_css_import_tracing(spec, dir, resolve, &mut Missing::default())
}

/// `resolve_css_import_with`, appending to `missing` each path tried and
/// not found before the answer, in the order Vite's resolver tries them:
/// the public file, the file beside the importer (`x`, then `x.css`),
/// then the packages. A package resolved through its `exports` map probes
/// nothing of its own here (the resolver's lookups stay inside it).
pub fn resolve_css_import_tracing(
    spec: &str,
    dir: &Path,
    resolve: &CssResolve<'_>,
    missing: &mut Missing,
) -> Result<Option<PathBuf>, String> {
    let spec = strip_query(spec);
    let aliased = resolve.alias_spec(spec);
    let spec = match &aliased {
        Some(a) if Path::new(a).is_absolute() => {
            return Ok(first_css_file_probing(Path::new(a), missing));
        }
        Some(a) => a.as_str(),
        None if spec.starts_with('/') => {
            if let Some(public) = resolve.public_file(spec) {
                return Ok(Some(public));
            }
            if let Some(public) = resolve.public_path(spec) {
                missing.files.push(public);
            }
            return Ok(resolve
                .root_path(spec)
                .and_then(|p| first_css_file_probing(&p, missing))
                .or_else(|| first_css_file_probing(Path::new(spec), missing)));
        }
        None => spec,
    };
    let spec = spec.strip_prefix('~').unwrap_or(spec);
    if spec.is_empty() {
        return Ok(None);
    }
    // A package's own subpath import (`#ui/style.css`, Node's `imports`
    // field): Vite's resolver maps it through the nearest package.json, so
    // a sheet reaches a workspace package's sheet by the same name its
    // scripts use. The resolver applies the field from the importer's
    // directory up, with the CSS conditions.
    if spec.starts_with('#') {
        return exports_css_entry(spec, dir, resolve.production);
    }
    if let Some(local) = first_css_file_probing(&dir.join(spec), missing) {
        return Ok(Some(local));
    }
    if spec.starts_with("./") || spec.starts_with("../") {
        return Ok(None);
    }
    // Vite's CSS resolvers apply the environment's dedupe. Where the root's
    // copy has no such file the importer's own lookup answers, as in Vite:
    // its resolve plugin tries a bare import from the root, and one not found
    // there goes on to the lookup from the importer (rolldown's
    // vite_resolve_plugin.rs: resolve_bare_import, then resolve_raw).
    if let Some(root) = resolve.dedupe_root(spec) {
        let from_root = package_css_file(spec, root, resolve.production, missing).map_err(|e| {
            format!(
                "cannot resolve @import \"{spec}\" from the root's copy of \"{}\" (resolve.dedupe): {e}",
                oj_resolver::package_name(spec)
            )
        })?;
        if from_root.is_some() {
            return Ok(from_root);
        }
    }
    Ok(package_css_file(spec, dir, resolve.production, missing).unwrap_or(None))
}

/// A bare `spec` from the `node_modules` above `dir`; an error where the
/// package's `exports` reject it. A `node_modules` level without the
/// package is a missing directory: one installed there later wins.
fn package_css_file(
    spec: &str,
    dir: &Path,
    production: bool,
    missing: &mut Missing,
) -> Result<Option<PathBuf>, String> {
    let Some((pkg, rest)) = split_package_specifier(spec) else {
        return Ok(None);
    };
    for nm in node_modules_load_paths(dir) {
        let pkg_dir = nm.join(pkg);
        if !pkg_dir.is_dir() {
            missing.dirs.push(pkg_dir);
            continue;
        }
        if read_package_json(&pkg_dir).is_some_and(|json| json.get("exports").is_some()) {
            return exports_css_entry(spec, dir, production);
        }
        if rest.is_empty() {
            return Ok(package_css_entry(&pkg_dir, missing));
        }
        if let Some(file) = first_css_file_probing(&pkg_dir.join(rest), missing) {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

/// A package with `exports` resolves through them alone, with Vite's CSS
/// resolver conditions (`style`, the mode, `import`, `default`).
fn exports_css_entry(spec: &str, dir: &Path, production: bool) -> Result<Option<PathBuf>, String> {
    exports_entry(spec, dir, production, &["style"], &[".css"], false)
}

/// A bare `spec` from `dir` through its package's `exports`, with Vite's sass
/// resolver options: the `sass` and `style` conditions and fields, a
/// directory's index, and a `_partial` where the name as written finds nothing.
pub(crate) fn exports_sass_entry(
    spec: &str,
    dir: &Path,
    production: bool,
) -> Result<Option<PathBuf>, String> {
    let exts = [".scss", ".sass", ".css"];
    let lookup = |spec: &str| exports_entry(spec, dir, production, &["sass", "style"], &exts, true);
    let written = lookup(spec);
    if let Ok(Some(_)) = written {
        return written;
    }
    // Vite retries any miss with the prefix, an import `exports` reject included.
    let partial = spec.rsplit_once('/').and_then(|(path, name)| {
        (!name.is_empty() && split_package_specifier(path).is_some())
            .then(|| lookup(&format!("{path}/_{name}")).ok().flatten())
            .flatten()
    });
    match partial {
        Some(file) => Ok(Some(file)),
        None => written,
    }
}

/// `spec` from `dir` with `kinds` as the leading conditions and main fields;
/// None where nothing is found, an error where the package rejects the import.
fn exports_entry(
    spec: &str,
    dir: &Path,
    production: bool,
    kinds: &[&str],
    extensions: &[&str],
    index: bool,
) -> Result<Option<PathBuf>, String> {
    let mode = if production {
        "production"
    } else {
        "development"
    };
    let resolver = oxc_resolver::Resolver::new(oxc_resolver::ResolveOptions {
        condition_names: kinds
            .iter()
            .copied()
            .chain([mode, "import", "default"])
            .map(String::from)
            .collect(),
        extensions: extensions.iter().map(|e| e.to_string()).collect(),
        main_fields: kinds.iter().map(|k| k.to_string()).collect(),
        main_files: if index {
            vec!["index".to_string()]
        } else {
            Vec::new()
        },
        ..oxc_resolver::ResolveOptions::default()
    });
    match resolver.resolve(dir, spec) {
        Ok(r) => Ok(Some(r.into_path_buf())),
        Err(oxc_resolver::ResolveError::NotFound(_)) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// A bare package import: the `style` / `main` entry when it is CSS, else
/// `index.css`.
fn package_css_entry(pkg_dir: &Path, missing: &mut Missing) -> Option<PathBuf> {
    let fields = read_package_json(pkg_dir)
        .map(|json| {
            ["style", "main"]
                .iter()
                .filter_map(|field| json.get(field)?.as_str())
                .flat_map(|entry| css_file_candidates(&pkg_dir.join(entry)))
                .filter(|c| c.extension().is_some_and(|e| e == "css"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for candidate in fields.into_iter().chain([pkg_dir.join("index.css")]) {
        if candidate.is_file() {
            return Some(candidate);
        }
        missing.files.push(candidate);
    }
    None
}

/// The first of `base`'s candidates that is a file, recording the ones
/// ahead of it.
fn first_css_file_probing(base: &Path, missing: &mut Missing) -> Option<PathBuf> {
    for candidate in css_file_candidates(base) {
        if candidate.is_file() {
            return Some(candidate);
        }
        missing.files.push(candidate);
    }
    None
}

/// `base`, then `base.css` when extensionless. Not `base/index.css`:
/// Vite's CSS resolver has `tryIndex: false`, so `@import "./dir"` with
/// only `dir/index.css` resolves nowhere.
fn css_file_candidates(base: &Path) -> Vec<PathBuf> {
    let mut v = vec![base.to_path_buf()];
    if base.extension().is_none() {
        v.push(with_ext(base, "css"));
    }
    v
}

/// `@scope/name/rest` -> (`@scope/name`, `rest`); `name/rest` -> (`name`, `rest`).
pub(crate) fn split_package_specifier(spec: &str) -> Option<(&str, &str)> {
    let name_end = if spec.starts_with('@') {
        let scope = spec.find('/')?;
        spec[scope + 1..]
            .find('/')
            .map_or(spec.len(), |i| scope + 1 + i)
    } else {
        spec.find('/').unwrap_or(spec.len())
    };
    let (pkg, rest) = spec.split_at(name_end);
    Some((pkg, rest.strip_prefix('/').unwrap_or(rest)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::relative_path;
    use crate::*;

    #[test]
    fn inlines_relative_and_package_imports_and_rebases_urls() {
        let base = std::env::temp_dir().join(format!("oj-css-imp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("src/base")).unwrap();
        std::fs::create_dir_all(base.join("node_modules/normalize-fake")).unwrap();
        std::fs::write(base.join("src/vars.css"), ":root { --x: 1; }\n").unwrap();
        std::fs::write(base.join("src/base/dot.png"), b"png").unwrap();
        std::fs::write(
            base.join("src/base/reset.css"),
            "@import \"../vars.css\";\n.reset { background: url(./dot.png); }\n",
        )
        .unwrap();
        std::fs::write(
            base.join("node_modules/normalize-fake/package.json"),
            r#"{"name":"normalize-fake","style":"n.css"}"#,
        )
        .unwrap();
        std::fs::write(
            base.join("node_modules/normalize-fake/n.css"),
            ".norm { margin: 0; }\n",
        )
        .unwrap();
        std::fs::write(base.join("src/print.css"), ".print { display: none; }\n").unwrap();
        let app = base.join("src/app.css");
        let src = "@import \"./base/reset.css\";\n@import 'normalize-fake';\n@import url(https://cdn.test/x.css);\n@import \"./print.css\" print;\n@import \"./missing.css\" screen;\n.app { color: red; }\n";
        let out = inline_imports(src, &app).unwrap();
        assert!(out.contains("--x: 1"), "nested import inlined: {out}");
        assert!(out.contains(".reset"), "relative import inlined: {out}");
        assert!(
            out.contains("url(\"./base/dot.png\")") || out.contains("url(./base/dot.png)"),
            "url rebased to the entry dir: {out}"
        );
        assert!(out.contains(".norm"), "package style entry inlined: {out}");
        assert!(
            out.contains("@import url(https://cdn.test/x.css);"),
            "external import kept: {out}"
        );
        // The `{` follows the first prelude's spacing in the sheet (postcss's
        // rawBeforeOpen): the kept import's, which has none.
        assert!(
            out.contains("@media print{\n.print { display: none; } }"),
            "media import inlined as @media: {out}"
        );
        assert!(
            out.contains("@import \"./missing.css\" screen;"),
            "unresolvable media import kept: {out}"
        );
        // Kept imports are hoisted above the inlined rules (CSS requires it).
        let first_rule = out.find('{').unwrap();
        assert!(
            out.rfind("@import").unwrap() < first_rule,
            "imports hoisted first: {out}"
        );
        assert!(
            !out.contains("@import \"./base/reset.css\""),
            "inlined import removed: {out}"
        );
        assert!(
            out.contains(".app { color: red; }"),
            "own rules kept verbatim: {out}"
        );
        // Compiles and, in dev, rebases against the served url of the entry.
        let compiled = compile_css_rebased("/src/app.css", &out, true).unwrap();
        assert!(
            compiled.css.contains("/src/base/dot.png"),
            "{}",
            compiled.css
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    // The collecting variants report every file the compile pulled in — the
    // HMR watch edges Vite gets from postcss-import deps / sass includedFiles.
    #[test]
    fn collecting_variants_report_dependency_files() {
        let base = std::env::temp_dir().join(format!("oj-css-deps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("part.css"), ".p { color: red; }").unwrap();
        std::fs::write(base.join("nested.css"), ".n {}").unwrap();
        std::fs::write(base.join("mid.css"), "@import \"./nested.css\";\n.m {}").unwrap();
        let mut deps = Vec::new();
        inline_imports_collecting(
            "@import \"./part.css\";\n@import \"./mid.css\";\n.a {}",
            &base.join("a.css"),
            &CssResolve::default(),
            &mut deps,
        )
        .unwrap();
        for f in ["part.css", "mid.css", "nested.css"] {
            assert!(deps.contains(&base.join(f)), "{f} missing from {deps:?}");
        }

        std::fs::write(base.join("_dep.scss"), "$c: blue;").unwrap();
        let mut sass_deps = Vec::new();
        let out = compile_sass_collecting(
            "@use \"./dep\" as d;\n.s { color: d.$c; }",
            &SassOptions {
                load_dir: Some(&base),
                ..SassOptions::default()
            },
            &mut sass_deps,
        )
        .unwrap();
        assert!(out.contains("blue"), "{out}");
        assert!(
            sass_deps.contains(&base.join("_dep.scss")),
            "the partial is the dep: {sass_deps:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    // `@import "x"` answered by a package was looked for beside the importer
    // first (`x`, `x.css`): those are the misses, in order, and so is a
    // `node_modules` level without the package. A sheet created at one of
    // them shadows the package; the misses of the found file's own imports
    // are collected along, a Sass import's included.
    #[test]
    fn tracing_variants_report_the_candidates_ahead_of_each_hit() {
        let base = std::env::temp_dir().join(format!("oj-css-misses-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("app/src");
        let pkg = base.join("app/node_modules/x");
        // A nearer node_modules level without the package: probed first.
        std::fs::create_dir_all(src.join("node_modules")).unwrap();
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("package.json"), r#"{"name":"x","style":"x.css"}"#).unwrap();
        std::fs::write(pkg.join("x.css"), ".pkg {}").unwrap();
        std::fs::write(src.join("part.scss"), "@use \"vars\";\n.p { c: vars.$c; }").unwrap();
        std::fs::write(src.join("_vars.scss"), "$c: 1;").unwrap();
        let run = |spec: &str| {
            let mut deps = Vec::new();
            let mut missing = Missing::default();
            let out = inline_imports_tracing(
                &format!("@import \"{spec}\";\n@import \"./part.scss\";\n.a {{}}"),
                &src.join("a.css"),
                &CssResolve::default(),
                &mut deps,
                &mut missing,
            )
            .unwrap()
            .into_owned();
            (out, deps, missing)
        };
        let (out, deps, missing) = run("x");
        assert!(out.contains(".pkg"), "{out}");
        assert!(deps.contains(&pkg.join("x.css")), "{deps:?}");
        let files = &missing.files;
        let at = |p: PathBuf| {
            files
                .iter()
                .position(|m| *m == p)
                .unwrap_or_else(|| panic!("{} not in {files:?}", p.display()))
        };
        assert!(at(src.join("x")) < at(src.join("x.css")));
        assert!(
            missing.dirs.contains(&src.join("node_modules/x")),
            "{:?}",
            missing.dirs
        );
        assert!(
            !files.contains(&pkg.join("x.css")) && !files.contains(&pkg.join("index.css")),
            "the hit and what follows it are no misses: {files:?}"
        );
        // The Sass import's own lookup: `vars.scss` before the partial.
        assert!(
            files.contains(&src.join("vars.scss")) && !files.contains(&src.join("_vars.scss")),
            "{files:?}"
        );
        // `./x` has no package fallback: the same two misses and no dirs.
        let (_, _, relative) = run("./x");
        assert_eq!(&relative.files[..2], &[src.join("x"), src.join("x.css")]);
        assert!(relative.dirs.is_empty(), "{:?}", relative.dirs);
        // Shadowed: the sheet beside the importer answers and the package is
        // never looked at.
        std::fs::write(src.join("x.css"), ".local {}").unwrap();
        let (out, deps, missing) = run("x");
        assert!(out.contains(".local") && !out.contains(".pkg"), "{out}");
        assert!(deps.contains(&src.join("x.css")), "{deps:?}");
        assert_eq!(missing.files.first(), Some(&src.join("x")));
        assert!(!missing.files.iter().any(|p| p.starts_with(&pkg)));
        assert!(missing.dirs.is_empty(), "{:?}", missing.dirs);
        let _ = std::fs::remove_dir_all(&base);
    }

    // postcss-import's layout (the copy Vite bundles, under `cssMinify:
    // false`): the inlined rules replace the statement in place, what follows
    // starts on one new line, the first `@charset` leads and the others go,
    // and an `@import` after a rule is dropped with a warning.
    #[test]
    fn inlined_imports_lay_out_as_postcss_import_prints_them() {
        let base = std::env::temp_dir().join(format!("oj-css-layout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(
            base.join("sub/part.css"),
            "@charset \"utf-8\";\n.part { color: red; }\n\n",
        )
        .unwrap();
        std::fs::write(
            base.join("sub/part2.css"),
            "/* c */\n.part2 { color: red; }\n",
        )
        .unwrap();
        let src = "@charset \"utf-8\";\n@import \"./sub/part.css\";\n\n.after { color: blue; }\n\n@import url(./sub/part2.css);\n.after2 { color: green; }\n";
        let out = inline_imports(src, &base.join("imp.css")).unwrap();
        assert_eq!(
            out,
            "@charset \"utf-8\";\n.part { color: red; }\n.after { color: blue; }\n.after2 { color: green; }\n"
        );
        // An import first in the file keeps the inlined file's leading
        // whitespace; the next statement follows on one line.
        let out = inline_imports(
            "@import \"./sub/part2.css\";\n\n\n.x {}\n",
            &base.join("imp.css"),
        )
        .unwrap();
        assert_eq!(out, "/* c */\n.part2 { color: red; }\n.x {}\n");
        // An external import after an inlined one: kept, first (postcss-
        // import's beforeBundle) with its own whitespace; the inlined file's
        // comment, first after the root's first node, gets what postcss
        // detects for a comment (the first declaration's space), the rules
        // their own or the previous node's whitespace.
        let out = inline_imports(
            "@import \"./sub/part2.css\";\n\n@import url(https://x/y.css);\n.x {}\n",
            &base.join("imp.css"),
        )
        .unwrap();
        assert_eq!(
            out,
            "\n\n@import url(https://x/y.css); /* c */\n.part2 { color: red; }\n.x {}\n"
        );
        // Rules spaced by blank lines: a dropped whitespace takes the
        // previous node's.
        std::fs::write(base.join("b.css"), "\n\n.b {}\n\n.b2 {}\n\n").unwrap();
        let out = inline_imports(
            "/* c */\n@layer a, b;\n@import url(https://x/y.css);\n@import \"./b.css\";\n\n.x {}\n\n.y {}\n",
            &base.join("imp.css"),
        )
        .unwrap();
        assert_eq!(
            out,
            "\n@layer a, b;\n@import url(https://x/y.css);\n/* c */\n.b {}\n\n.b2 {}\n\n.x {}\n\n.y {}\n"
        );
        // No `@import`: the sheet is not touched (Vite runs postcss-import
        // only on one that has it), `@charset` included.
        let plain = ".a {}\n\n@charset \"utf-8\";\n\n.b {}\n";
        assert_eq!(inline_imports(plain, &base.join("imp.css")).unwrap(), plain);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn import_inlining_survives_cycles_and_missing_files() {
        let base = std::env::temp_dir().join(format!("oj-css-cyc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("a.css"), "@import \"./b.css\";\n.a{}").unwrap();
        std::fs::write(base.join("b.css"), "@import \"./a.css\";\n.b{}").unwrap();
        let out = inline_imports("@import \"./b.css\";\n.a{}", &base.join("a.css")).unwrap();
        // postcss-import's `from` starts empty (only `importedFiles[root]`
        // is set, with no condition key), so b's import of the root inlines
        // a once more; a's own import of b is then on the path, and goes.
        // Recorded from postcss-import 16.2.0: a's `.a{}` keeps its
        // linebreak as the first statement.
        assert_eq!(out, "\n.a{}\n.b{}\n.a{}");
        assert!(
            !out.contains("@import"),
            "the cycle edge is dropped, as postcss-import drops it: {out}"
        );
        let missing = inline_imports("@import \"./nope.css\";\n.a{}", &base.join("a.css")).unwrap();
        assert!(
            missing.contains("@import \"./nope.css\";"),
            "unresolvable import left alone: {missing}"
        );
        assert_eq!(
            relative_path(Path::new("/p/src"), Path::new("/p/src/base/dot.png")),
            "./base/dot.png"
        );
        assert_eq!(
            relative_path(Path::new("/p/src/base"), Path::new("/p/vars.css")),
            "../../vars.css"
        );
        assert_eq!(
            split_package_specifier("@acme/tokens/src/x.css"),
            Some(("@acme/tokens", "src/x.css"))
        );
        assert_eq!(
            split_package_specifier("normalize.css"),
            Some(("normalize.css", ""))
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn imports_resolve_through_alias_root_and_public_dir() {
        let base = std::env::temp_dir().join(format!("oj-css-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("src/ui")).unwrap();
        std::fs::create_dir_all(base.join("public")).unwrap();
        std::fs::write(base.join("src/vars.css"), ":root { --v: 1; }\n").unwrap();
        std::fs::write(
            base.join("src/ui/theme.css"),
            ".theme { color: red; background: url(@/img.png); }\n",
        )
        .unwrap();
        std::fs::write(base.join("public/vendor.css"), ".vendor { margin: 0; }\n").unwrap();
        // A same-named file under the root must lose to the public one.
        std::fs::write(base.join("vendor.css"), ".wrong { margin: 1px; }\n").unwrap();
        let alias = vec![("@".to_string(), "./src".to_string())];
        let public = base.join("public");
        let r = CssResolve {
            root: Some(&base),
            public_dir: Some(&public),
            alias: &alias,
            ..CssResolve::default()
        };
        let dir = base.join("src/ui");
        assert_eq!(
            resolve_css_import_with("@/vars.css", &dir, &r).unwrap(),
            Some(base.join("src/vars.css"))
        );
        assert_eq!(
            resolve_css_import_with("@/vars", &dir, &r).unwrap(),
            Some(base.join("src/vars.css")),
            "extension probed"
        );
        assert_eq!(
            resolve_css_import_with("/src/vars.css", &dir, &r).unwrap(),
            Some(base.join("src/vars.css"))
        );
        assert_eq!(
            resolve_css_import_with("/vendor.css", &dir, &r).unwrap(),
            Some(base.join("public/vendor.css")),
            "public dir wins"
        );
        assert_eq!(resolve_css_import_with("/nope.css", &dir, &r), Ok(None));
        // Without a root the same specs stay unresolved (kept as written).
        assert_eq!(resolve_css_import("@/vars.css", &dir), None);
        assert_eq!(resolve_css_import("/src/vars.css", &dir), None);

        let entry = base.join("src/ui/app.css");
        let src = "@import \"@/vars.css\";\n@import \"/src/ui/theme.css\";\n@import '/vendor.css';\n.app { color: blue; }\n";
        let out = inline_imports_with(src, &entry, &r).unwrap();
        assert!(out.contains("--v: 1"), "aliased import inlined: {out}");
        assert!(
            out.contains(".theme"),
            "root-absolute import inlined: {out}"
        );
        assert!(
            out.contains(".vendor") && !out.contains(".wrong"),
            "public import inlined: {out}"
        );
        assert!(
            out.contains("url(@/img.png)") || out.contains("url(\"@/img.png\")"),
            "aliased url inside an inlined file is not rebased as relative: {out}"
        );
        assert!(!out.contains("@import"), "{out}");
        // The dev compile then turns the aliased url into the served path.
        let compiled = compile_css_dev("/src/ui/app.css", &out, false, &r)
            .unwrap()
            .css;
        assert!(compiled.contains("/src/img.png"), "{compiled}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn imports_after_a_comment_are_hoisted() {
        // A comment before an import is no statement (postcss-import lets
        // it precede); the import leads and the comment follows it.
        let out = hoist_imports("/* c */\n@import url(https://x.test/a.css);\n.a{}\n");
        assert_eq!(out, "\n@import url(https://x.test/a.css);\n/* c */\n.a{}\n");
    }

    const FONTS: &str =
        "@import url('https://fonts.test/css2?family=X:wght@400;500;700&display=swap');";

    #[test]
    fn remote_import_with_semicolons_is_one_statement() {
        let out = hoist_imports(&format!("{FONTS}\n.a{{}}\n"));
        assert_eq!(out, format!("{FONTS}\n.a{{}}\n"));
        // After a rule it is misplaced: dropped whole, as postcss-import
        // drops the statement it warns about.
        let out = hoist_imports(&format!(".a{{}}\n{FONTS}\n.b{{}}\n"));
        assert_eq!(out, ".a{}\n.b{}\n");
    }

    #[test]
    fn statement_end_skips_strings_and_parens() {
        assert_eq!(statement_end(" url('a;b') print;x"), Some(17));
        assert_eq!(statement_end(" \"a;b\";"), Some(6));
        assert_eq!(statement_end(" url(a;b);"), Some(9));
        assert_eq!(statement_end(" \"a\\\";\";"), Some(7));
        assert_eq!(statement_end(" x { y; }"), None);
    }

    #[test]
    fn relative_imports_after_a_remote_font_import_are_inlined() {
        let base = std::env::temp_dir().join(format!("oj-css-fonts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("styles")).unwrap();
        std::fs::write(base.join("styles/a.css"), ".from-a { color: red; }\n").unwrap();
        std::fs::write(base.join("styles/b.css"), ".from-b { color: blue; }\n").unwrap();
        let src = format!(
            "{FONTS}\n@import \"./styles/a.css\";\n@import './styles/b.css';\n\n.app {{ margin: 0; }}\n"
        );
        let out = inline_imports(&src, &base.join("index.css")).unwrap();
        assert!(out.starts_with(&format!("{FONTS}\n")), "{out}");
        assert!(!out.contains("./styles/"), "{out}");
        let css = compile_css_dev("/index.css", &out, false, &CssResolve::default())
            .unwrap()
            .css;
        for rule in [".from-a", ".from-b", ".app", "wght@400;500;700"] {
            assert!(css.contains(rule), "{rule} kept:\n{css}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("oj-css-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn layer_supports_and_media_imports_are_inlined_in_place() {
        let base = scratch("conditions");
        std::fs::write(base.join("a.css"), ".a { color: red; }\n").unwrap();
        let src = "@layer base, components;\n@import \"./a.css\" layer(components) supports(display: grid) print;\n@import './a.css' layer;\n.own { color: blue; }\n";
        let out = inline_imports(src, &base.join("index.css")).unwrap();
        // postcss-import 16.2.0's output, byte for byte: the layer order
        // statement first; media outermost, then supports, then layer; the
        // wrapper at-rules take the sheet's detected raws (the `{` follows
        // `@layer base, components;`'s spacing, none; the `}` the first
        // non-empty rule's, a space); an anonymous layer is `@layer{`.
        assert_eq!(
            out,
            "@layer base, components;\n@media print{\n@supports (display: grid){\n@layer components{\n.a { color: red; } } } }\n@layer{\n.a { color: red; } }\n.own { color: blue; }\n"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// postcss-import's applyConditions wraps each run of a conditionally
    /// imported file's nodes on its own (a child's import splits the runs),
    /// closing each with the sheet's detected `after` (` }` after `.b {
    /// color: blue; }`, `\n}` after a multi-line rule). Recorded from
    /// postcss-import 16.2.0.
    #[test]
    fn each_run_of_a_conditional_import_is_wrapped_on_its_own() {
        let base = scratch("per-run");
        std::fs::write(
            base.join("a.css"),
            "@import \"./b.css\";\n.a { color: red; }\n",
        )
        .unwrap();
        std::fs::write(base.join("b.css"), ".b { color: blue; }\n").unwrap();
        let out = inline_imports("@import \"./a.css\" print;\n", &base.join("index.css")).unwrap();
        assert_eq!(
            out,
            "@media print {\n.b { color: blue; } }\n@media print {\n.a { color: red; } }\n"
        );
        // Multi-line rules: `\n}` closers, the inner condition's at-rule
        // nested in the outer's.
        std::fs::write(
            base.join("a.css"),
            "@import \"./b.css\" screen;\n.a {\n  color: red;\n}\n",
        )
        .unwrap();
        std::fs::write(base.join("b.css"), ".b {\n  color: blue;\n}\n").unwrap();
        let out = inline_imports("@import \"./a.css\" print;\n", &base.join("index.css")).unwrap();
        assert_eq!(
            out,
            "@media print {\n@media screen {\n.b {\n  color: blue;\n}\n}\n}\n@media print {\n.a {\n  color: red;\n}\n}\n"
        );
        // A file whose first node opens the run: inserting the wrapper
        // before it hands it the whitespace before the file's second node
        // (postcss's Root.normalize on a prepend), here `\n\n`.
        std::fs::write(
            base.join("a.css"),
            "/* lead */\n\n.a { color: red; }\n\n.a2 { color: red; }\n",
        )
        .unwrap();
        let out = inline_imports(
            "@import \"./a.css\" print;\n.own{}\n",
            &base.join("index.css"),
        )
        .unwrap();
        assert_eq!(
            out,
            "@media print {\n\n/* lead */\n\n.a { color: red; }\n\n.a2 { color: red; } }\n\n.own{}\n"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A kept `@import` inside a conditionally imported file carries the
    /// conditions: the outermost on its params, each further one wrapping
    /// the import so far in a `data:` url (base64EncodedConditionalImport);
    /// a `@layer` statement under conditions before the last kept import
    /// becomes such an import of itself (`@layer x`, no `;`). Recorded
    /// from postcss-import 16.2.0.
    #[test]
    fn kept_imports_and_layers_under_conditions_carry_them() {
        let base = scratch("kept-conditions");
        std::fs::write(base.join("a.css"), "@import url(https://x/f.css);\n.a{}\n").unwrap();
        let out = inline_imports("@import \"./a.css\" print;\n", &base.join("index.css")).unwrap();
        assert_eq!(
            out,
            "@import url(https://x/f.css) print;\n@media print{\n.a{}\n}\n"
        );

        std::fs::write(
            base.join("a.css"),
            "@layer x;\n@import url(https://f) screen;\n.a{}\n",
        )
        .unwrap();
        let out = inline_imports(
            "@import \"./a.css\" print;\n@import url(https://z);\n.x{}\n",
            &base.join("index.css"),
        )
        .unwrap();
        assert_eq!(
            out,
            "@import 'data:text/css;base64,QGxheWVyIHg=' print;\n@import 'data:text/css;base64,QGltcG9ydCB1cmwoaHR0cHM6Ly9mKSBwcmludA==' screen;\n@import url(https://z);\n@media print{\n.a{}\n}\n.x{}\n"
        );

        std::fs::write(base.join("a.css"), "@import \"./b.css\" layer(x);\n.a{}\n").unwrap();
        std::fs::write(base.join("b.css"), "@import url(https://f);\n.b{}\n").unwrap();
        let out = inline_imports("@import \"./a.css\" print;\n", &base.join("index.css")).unwrap();
        assert_eq!(
            out,
            "@import 'data:text/css;base64,QGltcG9ydCB1cmwoaHR0cHM6Ly9mKSBwcmludA==' layer(x);\n@media print{\n@layer x{\n.b{}\n}\n}\n@media print{\n.a{}\n}\n"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// parseImport walks back over comments and imports, then over
    /// comments, `@charset`s and empty `@layer`s: an import after a layer
    /// that follows an import meets that import and is dropped with a
    /// warning (so a root-level layer never becomes a `data:` import).
    #[test]
    fn an_import_after_a_layer_that_follows_an_import_is_dropped() {
        let out =
            hoist_imports("@import url(https://a);\n@layer x;\n@import url(https://b);\n.x{}\n");
        assert_eq!(out, "@import url(https://a);\n@layer x;\n.x{}\n");
    }

    /// postcss reads an at-rule that reaches the end of the input without
    /// a `;` all the same: a final `@import` is inlined, or kept as written
    /// (no `;` added while it stays last); one after a rule is dropped as
    /// any misplaced import is; one hoisted above other nodes gets its `;`.
    #[test]
    fn a_final_import_without_a_semicolon_is_a_statement() {
        let base = scratch("no-semicolon");
        std::fs::write(base.join("a.css"), ".a{}").unwrap();
        assert_eq!(
            inline_imports("@import \"./a.css\"", &base.join("index.css")).unwrap(),
            ".a{}"
        );
        assert_eq!(
            inline_imports("@import url(https://x/y.css)", &base.join("index.css")).unwrap(),
            "@import url(https://x/y.css)"
        );
        assert_eq!(hoist_imports(".a{}\n@import 'z.css'"), ".a{}");
        assert_eq!(
            hoist_imports("/* c */\n@import 'z.css'"),
            "\n@import 'z.css';\n/* c */"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// skipDuplicates keys on the resolved file: `./t.css` from `src/` and
    /// `../t.css` from `src/c/` are one file, inlined once.
    #[test]
    fn skip_duplicates_keys_on_the_normalized_path() {
        let base = scratch("normalized");
        std::fs::create_dir_all(base.join("c")).unwrap();
        std::fs::write(base.join("c/b.css"), "@import \"../t.css\";\n.b{}\n").unwrap();
        std::fs::write(base.join("t.css"), "@import \"./f.css\";\n.t{}\n").unwrap();
        std::fs::write(base.join("f.css"), ".f{}\n").unwrap();
        let out = inline_imports(
            "@import \"./t.css\";\n@import \"./c/b.css\";\n",
            &base.join("index.css"),
        )
        .unwrap();
        assert_eq!(out, ".f{}\n.t{}\n.b{}\n");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// parseCharset: a `@charset` that is not its file's first node (a
    /// comment before it counts) is a warning, and goes.
    #[test]
    fn a_charset_after_another_node_is_dropped() {
        let base = scratch("charset-late");
        std::fs::write(base.join("a.css"), ".a{}\n").unwrap();
        let out = inline_imports(
            "/* c */\n@charset \"utf-8\";\n@import \"./a.css\";\n",
            &base.join("index.css"),
        )
        .unwrap();
        assert_eq!(out, "/* c */\n.a{}\n");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Pins of where this inliner parts from Vite: Vite's CSS resolver has
    /// `tryIndex: false` (`./components` with only `components/index.css`
    /// resolves nowhere, and its build fails); postcss-import loads a
    /// `data:text/css` import, which Vite's `load` (a file read) then
    /// fails on, where it is kept here; a url inside a comment of an
    /// inlined file is not rebased, as Vite rewrites declarations only.
    #[test]
    fn pins_against_vites_css_resolver_and_loader() {
        let base = scratch("pins");
        std::fs::create_dir_all(base.join("components")).unwrap();
        std::fs::write(base.join("components/index.css"), ".c{}\n").unwrap();
        assert_eq!(resolve_css_import("./components", &base), None);
        std::fs::write(base.join("components.css"), ".c{}\n").unwrap();
        assert_eq!(
            resolve_css_import("./components", &base),
            Some(base.join("components.css")),
            "the extension is probed"
        );
        let data = "@import \"data:text/css;base64,LmQge30=\";\n.x{}\n";
        assert_eq!(inline_imports(data, &base.join("index.css")).unwrap(), data);
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("sub/x.png"), b"png").unwrap();
        std::fs::write(
            base.join("sub/c.css"),
            "/* url(./x.png) */\n.c { background: url(./x.png) }\n",
        )
        .unwrap();
        let out = inline_imports("@import \"./sub/c.css\";\n", &base.join("index.css")).unwrap();
        // The rebase is text-based (like Vite's own rebaseUrls for a
        // preprocessor's imports), so the comment's url is rewritten as
        // well; Vite's postcss url rewrite, walking declarations, would
        // leave the comment alone. A known divergence, visible only with
        // `cssMinify: false`.
        assert_eq!(
            out,
            "/* url(./sub/x.png) */\n.c { background: url(./sub/x.png) }\n"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// postcss-import's skipDuplicates: a file imported twice under one
    /// condition chain (directly, or through two children) is inlined once;
    /// under another chain (a layer) it is inlined again; two files of one
    /// text, neither importing anything, are one.
    #[test]
    fn a_file_imported_twice_under_one_condition_chain_is_inlined_once() {
        let base = scratch("skip-duplicates");
        std::fs::write(base.join("base.css"), ".base {}\n").unwrap();
        std::fs::write(base.join("a.css"), "@import \"./base.css\";\n.a {}\n").unwrap();
        std::fs::write(base.join("bb.css"), "@import \"./base.css\";\n.bb {}\n").unwrap();
        std::fs::write(base.join("same.css"), ".base {}\n").unwrap();
        let src = "@import \"./a.css\";\n@import \"./bb.css\";\n@import \"./a.css\";\n@import \"./same.css\";\n@import \"./base.css\" layer(l);\n.x{}\n";
        let out = inline_imports(src, &base.join("index.css")).unwrap();
        assert_eq!(
            out, ".base {}\n.a {}\n.bb {}\n@layer l {\n.base {}\n}\n.x{}\n",
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An empty `@layer` statement after a rule is a plain node (parse-statements'
    /// encounteredNonImportNodes), left where it is; one after a blocked
    /// at-rule is still hoisted.
    #[test]
    fn a_layer_statement_after_a_rule_stays_in_place() {
        let base = scratch("layer-after-rule");
        std::fs::write(base.join("p.css"), ".p {}\n").unwrap();
        let src = "@import \"./p.css\";\n.x {}\n@layer b;\n.y {}\n";
        let out = inline_imports(src, &base.join("index.css")).unwrap();
        assert_eq!(out, ".p {}\n.x {}\n@layer b;\n.y {}\n", "{out}");
        let hoisted = hoist_imports("@media print {}\n@layer b;\n.y {}\n");
        assert!(hoisted.trim_start().starts_with("@layer b;"), "{hoisted}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An `@import` with a query (`?inline`) is not postcss-import's to
    /// process (isProcessableURL: a search string): it stays as written.
    #[test]
    fn an_import_with_a_query_is_kept() {
        let base = scratch("query-import");
        std::fs::write(base.join("q.css"), ".q {}\n").unwrap();
        let src = "@import \"./q.css?inline\";\n.x {}\n";
        let out = inline_imports(src, &base.join("index.css")).unwrap();
        assert_eq!(out, "@import \"./q.css?inline\";\n.x {}\n", "{out}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn kept_imports_follow_the_leading_layer_statements() {
        // postcss-import's order: the empty layers and the imports (each
        // with its own whitespace), then the rest, a comment included.
        let out = hoist_imports(&format!("/* c */\n@layer a, b;\n{FONTS}\n.x{{}}\n"));
        assert_eq!(out, format!("\n@layer a, b;\n{FONTS}\n/* c */\n.x{{}}\n"));
    }

    #[test]
    fn a_deduped_import_inside_a_dependency_takes_the_root_copy() {
        let base = scratch("dedupe");
        let consumer = base.join("node_modules/consumer");
        for (dir, marker) in [
            (base.join("node_modules/shared"), "root"),
            (consumer.join("node_modules/shared"), "nested"),
        ] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("package.json"), r#"{"name":"shared"}"#).unwrap();
            std::fs::write(dir.join("s.css"), format!(".{marker} {{}}\n")).unwrap();
        }
        std::fs::write(consumer.join("node_modules/shared/only.css"), ".only {}\n").unwrap();
        let dedupe = vec!["shared".to_string()];
        let deduped = CssResolve {
            root: Some(&base),
            dedupe: &dedupe,
            ..CssResolve::default()
        };
        let plain = CssResolve {
            root: Some(&base),
            ..CssResolve::default()
        };
        let r = |spec: &str, resolve: &CssResolve<'_>| {
            resolve_css_import_with(spec, &consumer, resolve)
                .unwrap()
                .map(|p| p.strip_prefix(&base).unwrap().to_path_buf())
        };
        let nested = Path::new("node_modules/consumer/node_modules/shared");
        assert_eq!(
            r("shared/s.css", &deduped),
            Some(PathBuf::from("node_modules/shared/s.css"))
        );
        assert_eq!(r("shared/s.css", &plain), Some(nested.join("s.css")));
        assert_eq!(
            r("shared/only.css", &deduped),
            Some(nested.join("only.css")),
            "a file the root's copy lacks falls back to the importer's"
        );
        std::fs::write(
            base.join("node_modules/shared/package.json"),
            r#"{"name":"shared","exports":{".":"./index.css"}}"#,
        )
        .unwrap();
        let err = resolve_css_import_with("shared/s.css", &consumer, &deduped).unwrap_err();
        assert!(err.contains("root's copy of \"shared\""), "{err}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn package_exports_resolve_with_vite_css_conditions() {
        let base = scratch("exports");
        let pkg = base.join("node_modules/ui-kit");
        std::fs::create_dir_all(pkg.join("dist")).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"ui-kit","style":"./wrong.css","exports":{".":{"style":"./dist/kit.css"},"./tailwind.css":{"style":{"production":"./dist/tw.min.css","development":"./dist/tw.css"}}}}"#,
        )
        .unwrap();
        for f in ["kit.css", "tw.css", "tw.min.css"] {
            std::fs::write(
                pkg.join("dist").join(f),
                format!(".{} {{}}\n", f.replace('.', "-")),
            )
            .unwrap();
        }
        std::fs::write(pkg.join("wrong.css"), ".wrong {}\n").unwrap();
        let dev = CssResolve::default();
        let prod = CssResolve {
            production: true,
            ..CssResolve::default()
        };
        let r = |spec: &str, resolve: &CssResolve<'_>| {
            resolve_css_import_with(spec, &base, resolve)
                .unwrap()
                .map(|p| p.canonicalize().unwrap())
        };
        let dist = pkg.join("dist").canonicalize().unwrap();
        assert_eq!(
            r("ui-kit", &dev),
            Some(dist.join("kit.css")),
            "exports beat the style field"
        );
        assert_eq!(r("ui-kit/tailwind.css", &dev), Some(dist.join("tw.css")));
        assert_eq!(
            r("ui-kit/tailwind.css", &prod),
            Some(dist.join("tw.min.css"))
        );
        assert_eq!(
            r("ui-kit/wrong.css", &dev),
            None,
            "exports encapsulate the package"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A package's own subpath import (Node's `imports` field, `#ui/*`):
    /// Vite's CSS resolver maps it through the nearest package.json above
    /// the importing sheet, so a sheet two directories down reaches the
    /// workspace sheet its scripts import by the same name; a name the
    /// field does not map is an error, as under Vite.
    #[test]
    fn a_subpath_import_resolves_through_the_importers_package_json() {
        let base = scratch("subpath-imports");
        std::fs::create_dir_all(base.join("src/styles")).unwrap();
        std::fs::create_dir_all(base.join("ui/fonts")).unwrap();
        std::fs::write(
            base.join("package.json"),
            r##"{"name":"app","private":true,"imports":{"#ui/*":"./ui/*"}}"##,
        )
        .unwrap();
        std::fs::write(base.join("ui/fonts.css"), "@font-face {}\n").unwrap();
        std::fs::write(base.join("ui/style.css"), ".kit {}\n").unwrap();
        let r = |spec: &str| {
            resolve_css_import_with(spec, &base.join("src/styles"), &CssResolve::default())
                .unwrap()
                .map(|p| p.canonicalize().unwrap())
        };
        let ui = base.join("ui").canonicalize().unwrap();
        assert_eq!(r("#ui/fonts.css"), Some(ui.join("fonts.css")));
        assert_eq!(r("#ui/style.css"), Some(ui.join("style.css")));
        // A name the field does not map is the package's error, as Vite
        // fails the build on it (postcss-import's unresolved import).
        let err = resolve_css_import_with(
            "#nope/x.css",
            &base.join("src/styles"),
            &CssResolve::default(),
        )
        .unwrap_err();
        assert!(
            err.contains("#nope/x.css") && err.contains("not defined"),
            "{err}"
        );
        assert_eq!(
            r("#ui/fonts.css?inline"),
            Some(ui.join("fonts.css")),
            "a query after the subpath is stripped, the leading # kept"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Vite's url rewrite resolves each url from the file that wrote it
    /// and leaves one that resolves nowhere as written (with a warning):
    /// an inlined file's `url(./nope.png)` is not rebased, and its
    /// `image-set()` string keeps its text for the build's rewrite to wrap.
    #[test]
    fn an_inlined_files_unresolved_urls_stay_as_written() {
        let base = scratch("unresolved-urls");
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("sub/ok.png"), b"png").unwrap();
        std::fs::write(
            base.join("sub/part.css"),
            ".p { background: url(./nope.png); }\n.q { background: url(\"./nope2.png?x=1\"); }\n.r { background: url(./ok.png); }\n.s { background-image: image-set(\"./ok.png\" 1x, \"./nope.png\" 2x); }\n",
        )
        .unwrap();
        let out = inline_imports("@import \"./sub/part.css\";\n", &base.join("index.css")).unwrap();
        assert_eq!(
            out,
            ".p { background: url(./nope.png); }\n.q { background: url(\"./nope2.png?x=1\"); }\n.r { background: url(./sub/ok.png); }\n.s { background-image: image-set(\"./sub/ok.png\" 1x, \"./nope.png\" 2x); }\n"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// postcss-import's `load` (Vite's) compiles an imported preprocessor
    /// file: a `.css` importing `./part.scss` inlines the Sass output,
    /// compiled from the file's own directory.
    #[test]
    fn an_imported_sass_file_is_compiled_before_it_is_inlined() {
        let base = scratch("import-scss");
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("sub/_vars.scss"), "$c: red;\n").unwrap();
        std::fs::write(
            base.join("sub/part.scss"),
            "@use \"vars\";\n.deep { color: vars.$c; &:hover { color: blue; } }\n",
        )
        .unwrap();
        let mut deps = Vec::new();
        let out = inline_imports_collecting(
            "@import \"./sub/part.scss\";\n.own { color: blue; }\n",
            &base.join("index.css"),
            &CssResolve::default(),
            &mut deps,
        )
        .unwrap();
        assert_eq!(
            out,
            ".deep {\n  color: red;\n}\n.deep:hover {\n  color: blue;\n}\n.own { color: blue; }\n"
        );
        assert!(
            deps.contains(&base.join("sub/part.scss")),
            "the import is a dependency: {deps:?}"
        );
        // `additionalData` reaches the import's compile.
        let out = inline_imports_preprocessing(
            "@import \"./sub/part.scss\";\n",
            &base.join("index.css"),
            &CssResolve::default(),
            Some("$extra: 1px;\n"),
            &[],
            &mut Vec::new(),
        )
        .unwrap();
        assert!(out.starts_with(".deep {\n  color: red;\n}"), "{out}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// postcss's stringifier prints a blockless at-rule's `;` only when
    /// another node follows or the body's `semicolon` raw says so: an
    /// `@layer n1;` first in a conditionally imported file whose rules end
    /// without `;` becomes `@media screen{\n@layer n1 }` (the wrapper has
    /// no raws of its own, so the detected `semicolon` decides).
    #[test]
    fn a_layer_statement_last_in_a_wrapper_follows_the_detected_semicolon() {
        let base = scratch("layer-semicolon");
        std::fs::write(
            base.join("nested.css"),
            "@import url(https://x/ext.css) layer(ext);\n@layer n1;\n.nested { color: red }\n",
        )
        .unwrap();
        let out = inline_imports(
            "@import \"./nested.css\" screen;\n.after { color: red }\n",
            &base.join("index.css"),
        )
        .unwrap();
        assert_eq!(
            out,
            "@import 'data:text/css;base64,QGltcG9ydCB1cmwoaHR0cHM6Ly94L2V4dC5jc3MpIHNjcmVlbg==' layer(ext);\n@media screen{\n@layer n1 }\n@media screen{\n.nested { color: red } }\n.after { color: red }\n"
        );
        // With a `;` after the sheet's last declaration, the raw is true
        // and the statement keeps its `;`.
        std::fs::write(
            base.join("nested.css"),
            "@import url(https://x/ext.css) layer(ext);\n@layer n1;\n.nested { color: red; }\n",
        )
        .unwrap();
        let out = inline_imports(
            "@import \"./nested.css\" screen;\n.after { color: red; }\n",
            &base.join("index.css"),
        )
        .unwrap();
        assert!(out.contains("@media screen{\n@layer n1; }\n"), "{out}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn inlined_tailwind_paths_rebase_to_the_inlining_sheet() {
        let base = scratch("tw-paths");
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(
            base.join("sub/child.css"),
            "@plugin \"./plug.js\";\n@source '../content';\n@source \"!./skip\";\n@config \"tailwind.config.js\";\n@source inline(\"underline\");\n",
        )
        .unwrap();
        let out =
            inline_imports("@import \"./sub/child.css\";\n", &base.join("index.css")).unwrap();
        for want in [
            "@plugin \"./sub/plug.js\";",
            "@source './content';",
            "@source \"!./sub/skip\";",
            "@config \"tailwind.config.js\";",
            "@source inline(\"underline\");",
        ] {
            assert!(out.contains(want), "{want}: {out}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
