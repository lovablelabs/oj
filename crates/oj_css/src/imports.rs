//! `@import` inlining and resolution, as Vite's postcss-import step does it.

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
/// Laid out as postcss-import (the copy Vite bundles) prints the result: an
/// inlined file replaces its `@import` in place, the whitespace before the
/// statement that follows it (and before the inlined rules themselves) a
/// single linebreak, an inlined file's trailing whitespace gone; the first
/// `@charset` goes to the top and the others go; an `@import` after a rule
/// (anything but a comment, `@charset`, an empty `@layer` or an import) is
/// dropped with a warning, as postcss-import drops the statement it warns
/// about. A stylesheet without `@import` is left as it is, as Vite runs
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
    let mut inliner = Inliner {
        stack: vec![file.to_path_buf()],
        resolve,
        deps,
    };
    let out = inliner.inline(source, file)?;
    let out = if source.contains(IMPORT) && out.contains("@charset") {
        hoist_charset(&out)
    } else {
        out
    };
    Ok(if out.contains(IMPORT) {
        hoist_imports(&out)
    } else {
        out
    })
}

const MAX_DEPTH: usize = 32;

struct Inliner<'a, 'r> {
    /// Files being inlined, for cycle detection.
    stack: Vec<PathBuf>,
    resolve: &'a CssResolve<'r>,
    deps: &'a mut Vec<PathBuf>,
}

impl Inliner<'_, '_> {
    fn inline(&mut self, source: &str, file: &Path) -> Result<String, String> {
        if !source.contains(IMPORT) || self.stack.len() > MAX_DEPTH {
            return Ok(source.to_string());
        }
        let dir = file.parent().unwrap_or(Path::new("."));
        let mut out = String::with_capacity(source.len());
        let mut rest = source;
        // postcss-import's applyRaws: the first node of every statement after
        // the first loses the whitespace before it, which prints as one
        // linebreak. Set once an `@import` was replaced: the text that follows
        // starts on a new line, unless nothing but whitespace follows (the
        // file's trailing whitespace is its own).
        let mut pending_break = false;
        // A statement other than a comment, `@charset`, an empty `@layer` or
        // an `@import` has gone by: an `@import` after it is misplaced.
        let mut saw_other = false;
        while let Some(pos) = rest.find(IMPORT) {
            let (before, at) = rest.split_at(pos);
            let import = at_statement_start(before)
                .then(|| PlainImport::parse(&at[IMPORT.len()..]))
                .flatten();
            let Some(import) = import else {
                saw_other |= has_other_statements(before);
                // An external import at a statement start stays for the
                // browser, as written, the whitespace before it its own
                // (postcss-import keeps the node).
                if let Some(end) = at_statement_start(before)
                    .then(|| statement_end(&at[IMPORT.len()..]))
                    .flatten()
                {
                    if pending_break && before.trim().is_empty() {
                        out.push_str(before);
                        pending_break = false;
                    } else {
                        push_text(&mut out, before, &mut pending_break);
                    }
                    let statement = &at[..IMPORT.len() + end + 1];
                    out.push_str(statement);
                    rest = &at[statement.len()..];
                    continue;
                }
                // Not a statement (inside a block or a string): text.
                push_text(&mut out, before, &mut pending_break);
                out.push_str(IMPORT);
                pending_break = false;
                rest = &at[IMPORT.len()..];
                continue;
            };
            let statement = &at[..IMPORT.len() + import.len];
            rest = &at[statement.len()..];
            saw_other |= has_other_statements(before);
            if saw_other {
                eprintln!(
                    "oj: css warning in {}: @import statements must precede all other statements (besides @charset or empty @layer) and be consecutive; `{}` dropped",
                    file.display(),
                    statement.trim()
                );
                replace_statement(&mut out, before, "", &mut pending_break);
                continue;
            }
            let target = resolve_css_import_with(&import.spec, dir, self.resolve)?
                .filter(|t| !self.stack.contains(t));
            let Some(target) = target else {
                // Kept for the browser (external, unresolved): the statement
                // as written, the whitespace before it its own.
                if pending_break && before.trim().is_empty() {
                    out.push_str(before);
                    pending_break = false;
                } else {
                    push_text(&mut out, before, &mut pending_break);
                }
                out.push_str(statement);
                continue;
            };
            let child = std::fs::read_to_string(&target).map_err(|e| {
                format!(
                    "cannot read @import {} ({}): {e}",
                    import.spec,
                    target.display()
                )
            })?;
            self.deps.push(target.clone());
            self.stack.push(target.clone());
            let child = self.inline(&child, &target)?;
            self.stack.pop();
            let child_dir = target.parent().unwrap_or(Path::new("."));
            let rebased = rebase_to_dir(&child, child_dir, dir, self.resolve);
            let body = if import.has_conditions() {
                import.wrap(rebased.trim().to_string())
            } else {
                rebased
            };
            replace_statement(&mut out, before, &body, &mut pending_break);
        }
        push_text(&mut out, rest, &mut pending_break);
        Ok(out)
    }
}

/// Text following a replaced `@import` statement: on a new line once some
/// content comes (`pending`), a whitespace-only tail as it is.
fn push_text(out: &mut String, text: &str, pending: &mut bool) {
    if *pending && !text.trim().is_empty() {
        out.push('\n');
        out.push_str(text.trim_start());
    } else {
        out.push_str(text);
    }
    if !text.trim().is_empty() {
        *pending = false;
    }
}

/// An `@import` statement preceded by `before` becomes `body` (an inlined
/// file, or nothing for a dropped statement): the first statement of the
/// file keeps the inlined file's own leading whitespace, any other starts
/// on a new line; the inlined file's trailing whitespace goes.
fn replace_statement(out: &mut String, before: &str, body: &str, pending: &mut bool) {
    let first = out.trim().is_empty() && before.trim().is_empty();
    if first {
        out.clear();
        out.push_str(body.trim_end());
    } else {
        if *pending {
            if !before.trim().is_empty() {
                out.push('\n');
                out.push_str(before.trim());
            }
        } else {
            out.push_str(before.trim_end());
        }
        let body = body.trim();
        if !body.is_empty() {
            out.push('\n');
            out.push_str(body);
        }
    }
    *pending = true;
}

/// Whether `text` holds a statement other than a comment, `@charset`, an
/// empty `@layer a, b;` or an `@import` (postcss-import's "must precede all
/// other statements" rule).
fn has_other_statements(text: &str) -> bool {
    let mut rest = text;
    loop {
        let trimmed = rest.trim_start();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(comment) = trimmed.strip_prefix("/*") {
            match comment.find("*/") {
                Some(end) => rest = &comment[end + 2..],
                None => return false,
            }
            continue;
        }
        let keyword = ["@charset", "@layer", "@import"]
            .into_iter()
            .find(|k| trimmed.starts_with(k));
        match keyword {
            Some(k) => match statement_end(&trimmed[k.len()..]) {
                Some(end) => rest = &trimmed[k.len() + end + 1..],
                None => return true,
            },
            None => return true,
        }
    }
}

/// postcss-import's `@charset` handling: the first one goes first, the
/// others go (`handleCharset`), each removal leaving one linebreak between
/// what was around it.
fn hoist_charset(css: &str) -> String {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut from = 0;
    while let Some(found) = css[from..].find("@charset") {
        let start = from + found;
        let after = &css[start + "@charset".len()..];
        match (at_statement_start(&css[..start]), statement_end(after)) {
            (true, Some(end)) => {
                let end = start + "@charset".len() + end + 1;
                spans.push((start, end));
                from = end;
            }
            _ => from = start + "@charset".len(),
        }
    }
    let Some(&(first_start, first_end)) = spans.first() else {
        return css.to_string();
    };
    let first = &css[first_start..first_end];
    let mut body = String::with_capacity(css.len());
    let mut last = 0;
    let mut pending = false;
    for (start, end) in spans {
        push_text(&mut body, &css[last..start], &mut pending);
        let trimmed = body.trim_end().len();
        body.truncate(trimmed);
        pending = true;
        last = end;
    }
    push_text(&mut body, &css[last..], &mut pending);
    if body.trim().is_empty() {
        return format!("{first}{body}");
    }
    if body.starts_with('\n') {
        format!("{first}{body}")
    } else {
        format!("{first}\n{body}")
    }
}

/// Whether an `@import` after `before` starts a statement (and is not inside
/// a string or a rule).
fn at_statement_start(before: &str) -> bool {
    before
        .trim_end()
        .chars()
        .next_back()
        .is_none_or(|c| matches!(c, ';' | '}' | '{' | '/'))
}

/// Move every `@import` left after inlining to the top, after `@charset` and
/// leading `@layer a, b;` statements (postcss-import's order), as CSS
/// requires imports to precede all other rules.
fn hoist_imports(css: &str) -> String {
    let mut imports: Vec<&str> = Vec::new();
    let mut body = String::with_capacity(css.len());
    let mut rest = css;
    // A moved import leaves one linebreak where it stood (its neighbours'
    // whitespace, see `push_text`).
    let mut pending = false;
    while let Some(pos) = rest.find(IMPORT) {
        let (before, at) = rest.split_at(pos);
        match at_statement_start(before)
            .then(|| statement_end(at))
            .flatten()
        {
            Some(end) => {
                if pending {
                    if !before.trim().is_empty() {
                        body.push('\n');
                        body.push_str(before.trim());
                    }
                } else {
                    body.push_str(before.trim_end());
                }
                pending = true;
                imports.push(&at[..=end]);
                rest = &at[end + 1..];
            }
            None => {
                push_text(&mut body, before, &mut pending);
                body.push_str(IMPORT);
                pending = false;
                rest = &at[IMPORT.len()..];
            }
        }
    }
    push_text(&mut body, rest, &mut pending);
    if imports.is_empty() {
        return body;
    }
    let mut out = String::with_capacity(css.len());
    let mut body_rest = body.as_str();
    if let Some(after) = body_rest.trim_start().strip_prefix("@charset") {
        if let Some(end) = after.find(';') {
            let stmt_end = body_rest.len() - after.len() + end + 1;
            out.push_str(&body_rest[..stmt_end]);
            out.push('\n');
            body_rest = body_rest[stmt_end..].trim_start();
        }
    }
    let layers = leading_layer_statements(body_rest);
    out.push_str(body_rest[..layers].trim_end());
    if layers > 0 {
        out.push('\n');
    }
    for imp in imports {
        out.push_str(imp.trim_start());
        out.push('\n');
    }
    out.push_str(body_rest[layers..].trim_start());
    out
}

/// The bytes of `css`'s leading run of comments and empty `@layer a, b;`
/// statements, which may precede imports.
fn leading_layer_statements(css: &str) -> usize {
    let mut at = 0;
    loop {
        let rest = &css[at..];
        let trimmed = rest.trim_start();
        let ws = rest.len() - trimmed.len();
        if let Some(comment) = trimmed.strip_prefix("/*") {
            match comment.find("*/") {
                Some(end) => at += ws + 2 + end + 2,
                None => return at,
            }
        } else if let Some(after) = trimmed
            .strip_prefix("@layer")
            .filter(|a| a.starts_with(char::is_whitespace))
        {
            match statement_end(after) {
                Some(end) => at += ws + "@layer".len() + end + 1,
                None => return at,
            }
        } else {
            return at;
        }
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
    /// None for external urls, which stay for the browser.
    fn parse(after: &str) -> Option<PlainImport> {
        let (spec, used) = import_target(after)?;
        let tail = &after[used..];
        let semi = statement_end(tail)?;
        if spec.is_empty() || is_external(spec) {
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
        std::fs::write(base.join("sub/part2.css"), "/* c */\n.part2 { color: red; }\n").unwrap();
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
        // An external import after an inlined one: kept, and hoisted above
        // the rules (postcss-import's beforeBundle), the inlined rules on
        // one line after it.
        let out = inline_imports(
            "@import \"./sub/part2.css\";\n\n@import url(https://x/y.css);\n.x {}\n",
            &base.join("imp.css"),
        )
        .unwrap();
        assert_eq!(
            out,
            "@import url(https://x/y.css);\n/* c */\n.part2 { color: red; }\n.x {}\n"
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
        assert!(
            out.contains("@import \"./a.css\";"),
            "the cycle edge stays as written: {out}"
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
        let out = hoist_imports(".a{}\n/* c */\n@import url(https://x.test/a.css);\n");
        assert!(
            out.starts_with("@import url(https://x.test/a.css);"),
            "{out}"
        );
    }

    const FONTS: &str =
        "@import url('https://fonts.test/css2?family=X:wght@400;500;700&display=swap');";

    #[test]
    fn remote_import_with_semicolons_hoists_whole() {
        let out = hoist_imports(&format!(".a{{}}\n{FONTS}\n.b{{}}\n"));
        assert!(out.starts_with(&format!("{FONTS}\n")), "{out}");
        assert!(out.contains(".a{}") && out.contains(".b{}"), "{out}");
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

    #[test]
    fn kept_imports_hoist_below_leading_layer_statements() {
        let out = hoist_imports(&format!("/* c */\n@layer a, b;\n.x{{}}\n{FONTS}\n"));
        assert!(
            out.starts_with(&format!("/* c */\n@layer a, b;\n{FONTS}\n")),
            "{out}"
        );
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
