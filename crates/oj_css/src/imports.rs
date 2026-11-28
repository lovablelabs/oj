//! `@import` inlining and resolution, as Vite's postcss-import step does it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::path::{is_external, node_modules_load_paths, read_package_json, strip_query, with_ext};
use crate::rebase::rebase_to_dir;
use crate::resolve::CssResolve;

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
/// warning. A stylesheet without `@import` is left as it is, as Vite runs
/// postcss-import only on one that has it.
pub fn inline_imports(source: &str, file: &Path) -> Result<String, String> {
    inline_imports_with(source, file, &CssResolve::default())
}

/// `inline_imports` with aliases and root-absolute specifiers.
pub fn inline_imports_with(
    source: &str,
    file: &Path,
    resolve: &CssResolve<'_>,
) -> Result<String, String> {
    inline_imports_collecting(source, file, resolve, &mut Vec::new())
}

/// `inline_imports_with`, appending every inlined file to `deps` (Vite's HMR
/// dependencies for the sheet).
pub fn inline_imports_collecting(
    source: &str,
    file: &Path,
    resolve: &CssResolve<'_>,
    deps: &mut Vec<PathBuf>,
) -> Result<String, String> {
    if !source.contains(IMPORT) {
        return Ok(source.to_string());
    }
    let mut inliner = Inliner {
        stack: vec![file.to_path_buf()],
        resolve,
        deps,
        inline: true,
        imported: HashMap::new(),
        hashed: HashMap::new(),
    };
    let (statements, after) = parse_statements(source);
    let bundle = inliner.bundle(statements, file, &[])?;
    Ok(print_bundle(bundle, &after))
}

const MAX_DEPTH: usize = 32;

struct Inliner<'a, 'r> {
    /// Files being inlined, for cycle detection.
    stack: Vec<PathBuf>,
    resolve: &'a CssResolve<'r>,
    deps: &'a mut Vec<PathBuf>,
    /// Whether imports are inlined at all (`hoist_imports` only orders).
    inline: bool,
    /// postcss-import's `skipDuplicates` (its default): the files inlined
    /// so far, each under the condition chains (`formatImportPrelude` of
    /// every enclosing import, joined by `:`) it was inlined under; a
    /// second import of the file under the same chain is skipped, under
    /// another (a layer, a media query) inlined again.
    imported: HashMap<PathBuf, HashSet<String>>,
    /// The same for a file's text, for a file with no `@import` of its own:
    /// two files of the same content are one.
    hashed: HashMap<String, HashSet<String>>,
}

/// A top-level node of a stylesheet: the whitespace before it (postcss's
/// `raws.before`, None once postcss-import dropped it) and its text, from
/// its first character through its `;`, `}` or `*/`.
#[derive(Debug, Clone)]
struct Node {
    before: Option<String>,
    text: String,
}

impl Node {
    fn is_comment(&self) -> bool {
        self.text.starts_with("/*")
    }

    /// A rule or an at-rule with a block (postcss's `nodes`).
    fn has_block(&self) -> bool {
        self.text.ends_with('}')
    }
}

/// postcss-import's statements (its parse-statements.js).
#[derive(Debug)]
enum Stmt {
    Charset(Node),
    /// `import` None: one postcss-import keeps for the browser (external).
    Import {
        node: Node,
        import: Option<PlainImport>,
        /// The first statement of an inlined file (`child.parent`): the
        /// whitespace before it goes (applyRaws).
        first_of_child: bool,
    },
    /// An empty `@layer a, b;`.
    Layer {
        node: Node,
        first_of_child: bool,
    },
    /// A run of anything else: rules, comments, at-rules with blocks.
    Nodes(Vec<Node>),
}

impl Stmt {
    fn into_nodes(self) -> Vec<Node> {
        match self {
            Stmt::Charset(node) | Stmt::Import { node, .. } | Stmt::Layer { node, .. } => {
                vec![node]
            }
            Stmt::Nodes(nodes) => nodes,
        }
    }

    /// Every node's text with its urls rebased from `from_dir` to `to_dir`.
    fn rebase(&mut self, from_dir: &Path, to_dir: &Path, resolve: &CssResolve<'_>) {
        let nodes: &mut [Node] = match self {
            Stmt::Charset(node) | Stmt::Import { node, .. } | Stmt::Layer { node, .. } => {
                std::slice::from_mut(node)
            }
            Stmt::Nodes(nodes) => nodes,
        };
        for node in nodes {
            node.text = rebase_to_dir(&node.text, from_dir, to_dir, resolve);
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
/// sheet's trailing whitespace (the root's `after`).
fn parse_statements(css: &str) -> (Vec<Stmt>, String) {
    let mut statements = Vec::new();
    let mut run: Vec<Node> = Vec::new();
    // postcss-import's `encounteredNonImportNodes`: a node that is neither
    // a comment nor an at-rule (a rule). An empty `@layer` after one is a
    // plain node, not a layer statement to hoist.
    let mut saw_rule = false;
    let mut rest = css;
    loop {
        let trimmed = rest.trim_start();
        let before = &rest[..rest.len() - trimmed.len()];
        if trimmed.is_empty() {
            if !run.is_empty() {
                statements.push(Stmt::Nodes(run));
            }
            return (statements, before.to_string());
        }
        let len = node_len(trimmed);
        let node = Node {
            before: Some(before.to_string()),
            text: trimmed[..len].to_string(),
        };
        rest = &trimmed[len..];
        let kind = blockless_at_rule(&node.text).map(str::to_string);
        if kind.is_none() && !node.is_comment() && !node.text.starts_with('@') {
            saw_rule = true;
        }
        // A statement of its own, or (Err) a node of the current run.
        let statement = match kind.as_deref() {
            Some("charset") => Ok(Stmt::Charset(node)),
            Some("import") => Ok(Stmt::Import {
                import: PlainImport::parse(&node.text[IMPORT.len()..]),
                node,
                first_of_child: false,
            }),
            Some("layer") if !saw_rule => Ok(Stmt::Layer {
                node,
                first_of_child: false,
            }),
            _ => Err(node),
        };
        match statement {
            Ok(statement) => {
                if !run.is_empty() {
                    statements.push(Stmt::Nodes(std::mem::take(&mut run)));
                }
                statements.push(statement);
            }
            Err(node) => run.push(node),
        }
    }
}

/// The bytes of the node `s` starts with: a comment through its `*/`, a
/// statement through its `;` (outside strings and parentheses) or its block's
/// closing `}`; the rest of `s` when neither comes.
fn node_len(s: &str) -> usize {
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

/// The name of a blockless at-rule statement (`@import …;`), else None.
fn blockless_at_rule(text: &str) -> Option<&str> {
    let name = text.strip_prefix('@')?;
    if !text.ends_with(';') {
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
    /// rest. An `@import` after a rule is dropped with a warning, as the
    /// plugin drops the statement it warns about.
    fn bundle(
        &mut self,
        statements: Vec<Stmt>,
        file: &Path,
        conditions: &[String],
    ) -> Result<Vec<Stmt>, String> {
        let dir = file.parent().unwrap_or(Path::new("."));
        let mut charset: Option<Stmt> = None;
        let mut before_bundle: Vec<Stmt> = Vec::new();
        let mut bundle: Vec<Stmt> = Vec::new();
        let mut saw_other = false;
        for statement in statements {
            match statement {
                Stmt::Charset(_) => {
                    if charset.is_none() {
                        charset = Some(statement);
                    }
                }
                Stmt::Layer { .. } => before_bundle.push(statement),
                Stmt::Nodes(nodes) => {
                    saw_other |= nodes.iter().any(|n| !n.is_comment());
                    bundle.push(Stmt::Nodes(nodes));
                }
                Stmt::Import {
                    node,
                    import,
                    first_of_child,
                } => {
                    if saw_other {
                        eprintln!(
                            "oj: css warning in {}: @import statements must precede all other statements (besides @charset or empty @layer) and be consecutive; `{}` dropped",
                            file.display(),
                            node.text
                        );
                        continue;
                    }
                    let target = match &import {
                        Some(import) if self.inline && self.stack.len() <= MAX_DEPTH => {
                            resolve_css_import_with(&import.spec, dir, self.resolve)?
                        }
                        _ => None,
                    };
                    let (Some(import), Some(target)) = (import, target) else {
                        before_bundle.push(Stmt::Import {
                            node,
                            import: None,
                            first_of_child,
                        });
                        continue;
                    };
                    // The import's condition chain: the enclosing imports'
                    // and its own (postcss-import's `stmt.conditions`).
                    let mut chain: Vec<String> = conditions.to_vec();
                    if import.has_conditions() {
                        chain.push(import.prelude());
                    }
                    let key = chain.join(":");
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
                    let child = std::fs::read_to_string(&target).map_err(|e| {
                        format!(
                            "cannot read @import {} ({}): {e}",
                            import.spec,
                            target.display()
                        )
                    })?;
                    self.deps.push(target.clone());
                    if child.trim().is_empty() {
                        eprintln!(
                            "oj: css warning in {}: {} is empty",
                            file.display(),
                            target.display()
                        );
                        continue;
                    }
                    if self
                        .hashed
                        .get(&child)
                        .is_some_and(|keys| keys.contains(&key))
                    {
                        continue;
                    }
                    self.stack.push(target.clone());
                    let child_dir = target.parent().unwrap_or(Path::new("."));
                    let (child_statements, _) = parse_statements(&child);
                    if !child_statements
                        .iter()
                        .any(|s| matches!(s, Stmt::Import { .. }))
                    {
                        self.hashed
                            .entry(child.clone())
                            .or_default()
                            .insert(key.clone());
                    }
                    let mut children = self.bundle(child_statements, &target, &chain)?;
                    self.stack.pop();
                    // The file's urls and kept imports, relative to this one.
                    for child in &mut children {
                        child.rebase(child_dir, dir, self.resolve);
                    }
                    if import.has_conditions() {
                        // postcss-import's applyConditions: the file's rules
                        // inside the import's conditions, as one block; its
                        // own kept imports and layers stay ahead of it.
                        let mut body: Vec<Node> = Vec::new();
                        let mut kept: Vec<Stmt> = Vec::new();
                        for child in children {
                            match child {
                                Stmt::Nodes(nodes) => body.extend(nodes),
                                other => kept.push(other),
                            }
                        }
                        children = kept;
                        if !body.is_empty() {
                            let text: String = body
                                .iter()
                                .map(|n| {
                                    format!("{}{}", n.before.as_deref().unwrap_or("\n"), n.text)
                                })
                                .collect();
                            children.push(Stmt::Nodes(vec![Node {
                                before: Some(String::new()),
                                text: import.wrap(text.trim().to_string()),
                            }]));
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

/// postcss-import's applyRaws: after the first statement, a run of nodes
/// loses the whitespace before its first node, and so does the first
/// statement of an inlined file.
fn apply_raws(bundle: &mut [Stmt]) {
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
            } => node.before = None,
            Stmt::Import { .. } | Stmt::Layer { .. } | Stmt::Charset(_) => {}
        }
    }
}

/// The bundle as postcss prints it once postcss-import appended its nodes
/// to the emptied root (applyStyles): a node without whitespace before it
/// takes the previous node's (`Root.normalize`), unless that is the root's
/// first node; one still without gets what the stringifier detects from the
/// sheet (`rawBeforeRule`, `rawBeforeComment`, `rawBeforeDecl`): the first
/// rule's own whitespace, a linebreak when none has any. `after` is the
/// sheet's trailing whitespace.
fn print_bundle(mut bundle: Vec<Stmt>, after: &str) -> String {
    apply_raws(&mut bundle);
    let mut nodes: Vec<Node> = Vec::new();
    for statement in bundle {
        for mut node in statement.into_nodes() {
            if node.before.is_none() && nodes.len() >= 2 {
                node.before = nodes.last().and_then(|n| n.before.clone());
            }
            nodes.push(node);
        }
    }
    // A detected whitespace loses the indentation after its last linebreak.
    let strip_indent = |ws: &str| -> String {
        match ws.rfind('\n') {
            Some(at) => ws[..=at].to_string(),
            None => ws.to_string(),
        }
    };
    let before_rule = nodes
        .iter()
        .skip(1)
        .find(|n| n.has_block() && n.before.is_some())
        .and_then(|n| n.before.as_deref())
        .map(strip_indent)
        .unwrap_or_else(|| "\n".to_string());
    let before_comment = nodes
        .iter()
        .find(|n| n.is_comment() && n.before.is_some())
        .and_then(|n| n.before.as_deref())
        .map(strip_indent)
        .or_else(|| first_declaration_before(&nodes).map(strip_indent))
        .unwrap_or_else(|| before_rule.clone());
    let mut out = String::with_capacity(nodes.iter().map(|n| n.text.len() + 2).sum());
    for (i, node) in nodes.iter().enumerate() {
        match &node.before {
            Some(before) => out.push_str(before),
            None if i == 0 => {}
            None if node.is_comment() => out.push_str(&before_comment),
            None => out.push_str(&before_rule),
        }
        out.push_str(&node.text);
    }
    out.push_str(after);
    out
}

/// The whitespace before the first declaration of the sheet (postcss's
/// `rawBeforeDecl` walk): the first block's first node, when it is one.
fn first_declaration_before(nodes: &[Node]) -> Option<&str> {
    let block = nodes.iter().find(|n| n.has_block())?;
    let inner = &block.text[block.text.find('{')? + 1..];
    let trimmed = inner.trim_start();
    let end = trimmed.find([';', '{', '}']).unwrap_or(trimmed.len());
    let first = &trimmed[..end];
    (!first.starts_with("/*") && first.contains(':') && !trimmed[end..].starts_with('{'))
        .then(|| &inner[..inner.len() - trimmed.len()])
}

/// The statements of `css` in postcss-import's order, nothing inlined: the
/// imports it keeps lead (after the first `@charset` and the empty
/// `@layer`s), and one after a rule is dropped.
#[cfg(test)]
fn hoist_imports(css: &str) -> String {
    let (statements, after) = parse_statements(css);
    let mut inliner = Inliner {
        stack: Vec::new(),
        resolve: &CssResolve::default(),
        deps: &mut Vec::new(),
        inline: false,
        imported: HashMap::new(),
        hashed: HashMap::new(),
    };
    match inliner.bundle(statements, Path::new("style.css"), &[]) {
        Ok(bundle) => print_bundle(bundle, &after),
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
/// block opens or closes first.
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

/// An inlinable `@import` with its conditions, as postcss-import parses them:
/// `layer` / `layer(x)`, then `supports(...)`, then a media query.
#[derive(Debug, PartialEq, Eq)]
struct PlainImport {
    spec: String,
    /// Bytes after `@import` through the closing `;`.
    len: usize,
    /// `Some("")` for an anonymous `layer`.
    layer: Option<String>,
    supports: Option<String>,
    media: Option<String>,
}

impl PlainImport {
    /// None for external urls, which stay for the browser, and for a spec
    /// with a query (`./x.css?inline`): postcss-import's isProcessableURL
    /// leaves a URL with a search string alone.
    fn parse(after: &str) -> Option<PlainImport> {
        let (spec, used) = import_target(after)?;
        let tail = &after[used..];
        let semi = statement_end(tail)?;
        if spec.is_empty()
            || is_external(spec)
            || spec.split_once('?').is_some_and(|(_, q)| !q.is_empty())
        {
            return None;
        }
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
        Some(PlainImport {
            spec: spec.to_string(),
            len: used + semi + 1,
            layer,
            supports,
            media: (!cond.is_empty()).then(|| cond.to_string()),
        })
    }

    fn has_conditions(&self) -> bool {
        self.layer.is_some() || self.supports.is_some() || self.media.is_some()
    }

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

    /// `css` inside the import's conditions: media outermost, then supports,
    /// then layer (postcss-import's applyConditions).
    fn wrap(&self, mut css: String) -> String {
        let block = |head: String, body: String| format!("{head} {{\n{body}\n}}");
        if let Some(layer) = &self.layer {
            css = block(format!("@layer {layer}").trim_end().to_string(), css);
        }
        if let Some(supports) = &self.supports {
            css = block(format!("@supports ({supports})"), css);
        }
        if let Some(media) = &self.media {
            css = block(format!("@media {media}"), css);
        }
        css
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
    let spec = strip_query(spec);
    let aliased = resolve.alias_spec(spec);
    let spec = match &aliased {
        Some(a) if Path::new(a).is_absolute() => return Ok(first_css_file(Path::new(a))),
        Some(a) => a.as_str(),
        None if spec.starts_with('/') => {
            return Ok(resolve
                .public_file(spec)
                .or_else(|| resolve.root_path(spec).and_then(|p| first_css_file(&p)))
                .or_else(|| first_css_file(Path::new(spec))));
        }
        None => spec,
    };
    let spec = spec.strip_prefix('~').unwrap_or(spec);
    if spec.is_empty() {
        return Ok(None);
    }
    if let Some(local) = first_css_file(&dir.join(spec)) {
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
        let from_root = package_css_file(spec, root, resolve.production).map_err(|e| {
            format!(
                "cannot resolve @import \"{spec}\" from the root's copy of \"{}\" (resolve.dedupe): {e}",
                oj_resolver::package_name(spec)
            )
        })?;
        if from_root.is_some() {
            return Ok(from_root);
        }
    }
    Ok(package_css_file(spec, dir, resolve.production).unwrap_or(None))
}

/// A bare `spec` from the `node_modules` above `dir`; an error where the
/// package's `exports` reject it.
fn package_css_file(spec: &str, dir: &Path, production: bool) -> Result<Option<PathBuf>, String> {
    let Some((pkg, rest)) = split_package_specifier(spec) else {
        return Ok(None);
    };
    for nm in node_modules_load_paths(dir) {
        let pkg_dir = nm.join(pkg);
        if !pkg_dir.is_dir() {
            continue;
        }
        if read_package_json(&pkg_dir).is_some_and(|json| json.get("exports").is_some()) {
            return exports_css_entry(spec, dir, production);
        }
        if rest.is_empty() {
            return Ok(package_css_entry(&pkg_dir));
        }
        if let Some(file) = first_css_file(&pkg_dir.join(rest)) {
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
fn package_css_entry(pkg_dir: &Path) -> Option<PathBuf> {
    let from_fields = read_package_json(pkg_dir).and_then(|json| {
        ["style", "main"]
            .iter()
            .filter_map(|field| json.get(field)?.as_str())
            .flat_map(|entry| css_file_candidates(&pkg_dir.join(entry)))
            .find(|c| c.is_file() && c.extension().is_some_and(|e| e == "css"))
    });
    from_fields.or_else(|| {
        let idx = pkg_dir.join("index.css");
        idx.is_file().then_some(idx)
    })
}

fn first_css_file(base: &Path) -> Option<PathBuf> {
    css_file_candidates(base).into_iter().find(|c| c.is_file())
}

/// `base`, `base.css` (when extensionless), `base/index.css`.
fn css_file_candidates(base: &Path) -> Vec<PathBuf> {
    let mut v = vec![base.to_path_buf()];
    if base.extension().is_none() {
        v.push(with_ext(base, "css"));
    }
    v.push(base.join("index.css"));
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
        assert!(
            out.contains("@media print {\n.print { display: none; }"),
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
        assert!(out.contains(".b{}") && out.contains(".a{}"), "{out}");
        // postcss-import: a file already on the import path (`from`) loads
        // nothing, and the import that named it goes (its children are none).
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
        assert!(
            out.starts_with("@layer base, components;\n"),
            "layer order statement first: {out}"
        );
        assert!(
            out.contains("@media print {\n@supports (display: grid) {\n@layer components {\n.a { color: red; }"),
            "media outermost, then supports, then layer: {out}"
        );
        assert!(
            out.contains("@layer {\n.a { color: red; }"),
            "anonymous layer: {out}"
        );
        assert!(!out.contains("@import"), "{out}");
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
