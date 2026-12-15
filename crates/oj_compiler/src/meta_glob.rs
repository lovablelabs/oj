// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Vite's `import.meta.glob` expansion and `new URL(..., import.meta.url)`
//! rewrites as source-text edits, for modules on their way through a bundler's
//! transform hooks (Vite's vite:import-glob, vite:worker-import-meta-url and
//! vite:asset-import-meta-url). Every edit keeps the module's line count: the
//! imports they hoist share the first line and a call that spanned several
//! lines keeps its line breaks, so the source map the bundler builds for the
//! module still points at the right lines.
//!
//! [`crate::glob`] holds the matching rules (Vite's picomatch dialect and its
//! tinyglobby walk), shared with oj's dev server.

use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::{ArrayExpressionElement, Expression, ObjectPropertyKind, PropertyKey};
use oxc_parser::Parser;
use oxc_span::SourceType;

use crate::glob::{relative_import, to_absolute_glob, GlobAlias, GlobCall};

/// A glob call that cannot be expanded as written, reported as Vite reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobError(pub String);

impl std::fmt::Display for GlobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GlobError {}

/// Expands every `import.meta.glob(...)` call of the module at `file` into
/// the object Vite writes for it. `root` is the project root (`/` patterns
/// and `/`-led keys), `alias` the app's `resolve.alias`. Each call's resolved patterns are pushed to `scopes`,
/// what a dev rebundle gate matches created files against. Arguments that
/// are not literals count for nothing, as in rolldown's native import-glob
/// plugin (a variable pattern is an empty object); a pattern the alias
/// cannot make absolute leaves its call as written.
pub fn transform_glob(
    code: &str,
    file: &Path,
    root: &Path,
    alias: GlobAlias,
    scopes: &mut Vec<GlobCall>,
) -> Result<String, GlobError> {
    transform_glob_as(code, file, root, alias, scopes, GlobPlugin::Native)
}

/// Which of Vite's two import-glob plugins the expansion mirrors: a bundled
/// environment (a build) runs rolldown's native plugin, an unbundled one
/// (the dev server) Vite's JS plugin, which still reads the deprecated `as`
/// option (parseGlobOptions).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobPlugin {
    Native,
    Dev,
}

/// [`transform_glob`] for the plugin `plugin` names.
pub fn transform_glob_as(
    code: &str,
    file: &Path,
    root: &Path,
    alias: GlobAlias,
    scopes: &mut Vec<GlobCall>,
    plugin: GlobPlugin,
) -> Result<String, GlobError> {
    const HEAD: &str = "import.meta.glob";
    if !code.contains(HEAD) {
        return Ok(code.to_string());
    }
    // Call sites are found on the literal-stripped code, so a call spelled
    // inside a string or a comment is none (Vite finds them in the AST).
    let clean = strip_literals(code);
    // A virtual module's patterns resolve from the root, and its entries
    // import root-relative paths (the native plugin's `is_virtual_module`).
    let virtual_module = crate::glob::is_virtual_id(&file.to_string_lossy());
    let file_dir = if virtual_module {
        root
    } else {
        file.parent().unwrap_or(file)
    };
    // The arguments parse as the file does (`import.meta.glob('./x' as
    // const)` in a TypeScript module); a module of no known language, a
    // virtual one, as TypeScript, which reads every JavaScript argument.
    let source_type = SourceType::from_path(file).unwrap_or_else(|_| SourceType::ts());
    // A pattern that is no `/`, `./`, `../` or `**` goes through the app's
    // alias, else a `#`-led one through the nearest package.json `imports`.
    let resolve = |p: &str| alias(p).or_else(|| crate::glob::subpath_imports_glob(file_dir, p));
    let alias: GlobAlias = &resolve;
    let mut prelude: Vec<String> = Vec::new();
    let mut out = String::with_capacity(code.len());
    let mut last = 0;
    let mut calls = 0usize;
    let mut from = 0;
    while let Some(found) = code[from..].find(HEAD) {
        let head = from + found;
        let after = head + HEAD.len();
        from = after;
        if clean.as_bytes()[head..after] != *HEAD.as_bytes() {
            continue;
        }
        // `\b`: `import.meta.globEager` is no call of this.
        if code[after..]
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$')
        {
            continue;
        }
        let Some(args_start) = call_args_start(code, after) else {
            continue;
        };
        let Some(args_end) = matching_paren(code, args_start) else {
            continue;
        };
        let Some(args) = glob_args(&code[args_start..args_end], source_type) else {
            continue;
        };
        from = args_end + 1;
        let call_end = args_end + 1;
        // `import.meta.glob()` with no argument is left as written and is
        // no call of the plugin's (it returns before collecting one), so
        // the calls after it are numbered as if it were not there.
        let Some((patterns, opts)) = args else {
            continue;
        };
        // The plugin numbers every call it collected, a call it then leaves
        // as written included.
        let call_index = calls;
        calls += 1;
        // The plugin's `Object.keys(import.meta.glob(…))` /
        // `Object.values(…)` forms, read off the code around the call: the
        // keys alone (`"k": 0`, nothing imported), or the values in an
        // array. The glob call must be the method's one argument (the
        // plugin matches `[arg]`); with another argument after it, it is
        // an ordinary call.
        let before = clean[..head].trim_end();
        let ends_with_call = |callee: &str| {
            before.strip_suffix(callee).is_some_and(|rest| {
                !rest
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        };
        let only_argument = clean[call_end..].trim_start().starts_with(')');
        let only_keys = only_argument && ends_with_call("Object.keys(");
        let only_values = only_argument && !only_keys && ends_with_call("Object.values(");

        let opts = GlobOpts::normalize(&opts, plugin)
            .map_err(|e| GlobError(format!("{e} (import.meta.glob in {})", file.display())))?;

        // The native plugin's `to_absolute_glob`: a pattern that is not
        // `/`, `**`, `./` or `../`-led goes through the resolver, and one it
        // cannot make absolute warns and leaves the whole call as written.
        if patterns.iter().any(|p| {
            let p = p.strip_prefix('!').unwrap_or(p);
            crate::glob::glob_needs_resolve(p) && crate::glob::aliased_glob(p, alias).is_none()
        }) {
            continue;
        }

        // Every affirmed pattern is `.`-led (vacuously, with none).
        let all_relative = patterns
            .iter()
            .all(|p| p.starts_with('.') || p.starts_with('!'));
        // The plugin's `In virtual modules, all globs must start with '/'`:
        // a virtual module has no directory for a relative pattern to
        // resolve from, unless `base` gives it one. A call with no pattern
        // at all is an empty object before the check.
        if virtual_module && all_relative && opts.base.is_none() && !patterns.is_empty() {
            return Err(GlobError(format!(
                "In virtual modules, all globs must start with '/' (import.meta.glob in {})",
                file.display()
            )));
        }
        let is_relative = !virtual_module && all_relative;
        let resolved: Vec<String> = patterns
            .iter()
            .map(|p| to_absolute_glob(p, file_dir, root, opts.base.as_deref(), alias))
            .collect();
        let call = GlobCall {
            patterns: resolved,
            exhaustive: opts.exhaustive,
            case_sensitive: opts.case_sensitive,
        };
        let files: Vec<PathBuf> = call
            .files_in(root)
            .into_iter()
            .filter(|f| f != file)
            .collect();
        scopes.push(call);

        // The replacement is the native import-glob plugin's, text for text
        // (rolldown sizes a module by this text when it splits chunks):
        // `/* #__PURE__ */ Object.assign({"k": () => import("s"),…})`, a
        // named import through `.then((m) => m["name"])`, an eager entry a
        // `__import_glob__<call>_<file>_` binding its static import
        // declares (`import { "foo-bar" as __import_glob__0_0_ }` for a
        // name that is no identifier, the plugin's
        // `to_module_import_export_name_with_ascii`).
        let import_name = opts.import.as_deref().filter(|i| *i != "*");
        let mut entries: Vec<String> = Vec::with_capacity(files.len());
        for (idx, f) in files.iter().enumerate() {
            let import_path = if virtual_module {
                let rel = relative_import(root, f);
                match rel.strip_prefix("./") {
                    Some(inside) => format!("/{inside}"),
                    None => format!("/{rel}"),
                }
            } else {
                relative_import(file_dir, f)
            };
            let spec = format!("{import_path}{}", opts.query);
            let key = json(&key_of(
                f,
                file_dir,
                root,
                opts.base.as_deref(),
                is_relative,
            ));
            if only_keys {
                entries.push(format!("{key}: 0"));
                continue;
            }
            let spec_json = json(&spec);
            let value = if opts.eager {
                let id = format!("__import_glob__{call_index}_{idx}_");
                prelude.push(match import_name {
                    Some(name) => format!(
                        "import {{ {} as {id} }} from {spec_json}",
                        module_export_name(name)
                    ),
                    None => format!("import * as {id} from {spec_json}"),
                });
                id
            } else {
                match import_name {
                    Some(name) => {
                        format!("() => import({spec_json}).then((m) => m[{}])", json(name))
                    }
                    None => format!("() => import({spec_json})"),
                }
            };
            entries.push(if only_values {
                value
            } else {
                format!("{key}: {value}")
            });
        }
        let spanned = code[head..call_end].matches('\n').count();
        out.push_str(&code[last..head]);
        let (open, close) = if only_keys {
            ("{", "}")
        } else if only_values {
            ("[", "]")
        } else {
            ("/* #__PURE__ */ Object.assign({", "})")
        };
        out.push_str(open);
        out.push_str(&entries.join(","));
        out.push_str(&"\n".repeat(spanned));
        out.push_str(close);
        last = call_end;
    }
    out.push_str(&code[last..]);
    Ok(if prelude.is_empty() {
        out
    } else {
        format!("{};{out}", prelude.join(";"))
    })
}

/// The literal `(key, value)` properties of a call's options object.
type GlobOptionPairs = Vec<(String, Value)>;

/// A call's options as rolldown's native import-glob plugin reads them
/// (`update_options`: `base`, `import`, `eager`, `exhaustive`,
/// `caseSensitive`, `query`).
///
/// The deprecated `as` was Vite's JS plugin's (`query` under another name,
/// `as: 'raw' | 'url'` forcing the default import): the native plugin,
/// which Vite 8 runs, has no `as` arm, so `{ as: 'raw' }` is dropped there
/// without a word and the entries import the modules themselves. oj
/// follows the plugin a build runs.
#[derive(Default)]
struct GlobOpts {
    eager: bool,
    import: Option<String>,
    /// `?`-led, or empty.
    query: String,
    exhaustive: bool,
    case_sensitive: bool,
    base: Option<String>,
}

impl GlobOpts {
    /// The native plugin's `update_options`: the properties are read in
    /// order and the last of the right type wins (`{ eager: false, eager:
    /// true }` is eager); one of another type is skipped (a template literal
    /// `query`, a template literal in a query object, a number `eager`). A
    /// `base` may be a string or a template literal, and any non-empty text
    /// (`"content"` joins the importer's directory as `./content` would);
    /// Vite's JS plugin, which required a `/`, `./` or `../` start, is not
    /// what a build runs.
    fn normalize(opts: &[(String, Value)], plugin: GlobPlugin) -> Result<GlobOpts, String> {
        let mut out = GlobOpts {
            case_sensitive: true,
            ..GlobOpts::default()
        };
        // Vite's JS plugin alone (parseGlobOptions): `as` is the query,
        // refused beside `query`; `as: "raw"` / `as: "url"` take the
        // default export unless `import` is `"default"` or `"*"`.
        let mut as_ = None;
        for (key, value) in opts {
            match (key.as_str(), value) {
                ("as", Value::Str(s)) if plugin == GlobPlugin::Dev => as_ = Some(s.clone()),
                ("base", Value::Str(b) | Value::Template(b)) if !b.is_empty() => {
                    out.base = Some(b.clone());
                }
                ("import", Value::Str(s)) => out.import = Some(s.clone()),
                ("eager", Value::Bool(b)) => out.eager = *b,
                ("exhaustive", Value::Bool(b)) => out.exhaustive = *b,
                ("caseSensitive", Value::Bool(b)) => out.case_sensitive = *b,
                ("query", Value::Str(s)) => out.query = s.clone(),
                // The native plugin's query object: `key=value` pairs joined
                // by `&`, written raw (no URL encoding), a string, boolean,
                // number or `null` value as its text and any other value
                // skipped; no query at all when nothing is left.
                ("query", Value::Object(pairs)) => {
                    let mut query = String::from("?");
                    for (k, v) in pairs {
                        let Some(v) = v.as_native_query_value() else {
                            continue;
                        };
                        if query.len() != 1 {
                            query.push('&');
                        }
                        query.push_str(k);
                        query.push('=');
                        query.push_str(&v);
                    }
                    if query.len() != 1 {
                        out.query = query;
                    }
                }
                _ => {}
            }
        }
        if let Some(as_) = as_ {
            if !out.query.is_empty() {
                return Err("Options \"as\" and \"query\" cannot be used together".into());
            }
            if matches!(as_.as_str(), "raw" | "url") {
                match out.import.as_deref() {
                    None => out.import = Some("default".to_string()),
                    Some("default" | "*") => {}
                    Some(i) => {
                        return Err(format!(
                            "Option \"import\" can only be \"default\" or \"*\" when \"as\" is \"{as_}\", but got \"{i}\""
                        ));
                    }
                }
            }
            out.query = as_;
        }
        if !out.query.is_empty() && !out.query.starts_with('?') {
            out.query.insert(0, '?');
        }
        Ok(out)
    }
}

/// An import's name as a module specifier spells it: as written when it is
/// an identifier name, else as a string literal (`import { "foo-bar" as x }`).
fn module_export_name(name: &str) -> String {
    let mut chars = name.chars();
    let identifier = chars
        .next()
        .is_some_and(oxc_syntax::identifier::is_identifier_start)
        && chars.all(oxc_syntax::identifier::is_identifier_part);
    if identifier {
        name.to_string()
    } else {
        json(name)
    }
}

/// The key of a matched file, as Vite writes it: relative to `base` when
/// set, to the importer for relative patterns, and root-relative (`/src/...`)
/// otherwise.
fn key_of(file: &Path, file_dir: &Path, root: &Path, base: Option<&str>, relative: bool) -> String {
    if let Some(base) = base {
        let base_dir = match base.strip_prefix('/') {
            Some(rest) => root.join(rest),
            None => file_dir.join(base),
        };
        return relative_import(&base_dir, file);
    }
    if relative {
        return relative_import(file_dir, file);
    }
    let rel = relative_import(root, file);
    match rel.strip_prefix("./") {
        Some(inside) => format!("/{inside}"),
        None => rel,
    }
}

/// Past whitespace and an optional balanced TypeScript type argument
/// (`<Record<string, unknown>>`, strings inside skipped), the offset just
/// past the call's `(`.
fn call_args_start(code: &str, from: usize) -> Option<usize> {
    let b = code.as_bytes();
    let mut i = from;
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    if b.get(i) == Some(&b'<') {
        let mut depth = 0i32;
        let mut quote: Option<u8> = None;
        while i < b.len() {
            let c = b[i];
            if let Some(q) = quote {
                if c == b'\\' {
                    i += 1;
                } else if c == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            match c {
                b'"' | b'\'' | b'`' => quote = Some(c),
                b'<' => depth += 1,
                b'>' => {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
    }
    (b.get(i) == Some(&b'(')).then_some(i + 1)
}

/// From just past a `(`, the offset of its matching `)`, strings skipped.
fn matching_paren(code: &str, from: usize) -> Option<usize> {
    let b = code.as_bytes();
    let mut depth = 1i32;
    let mut quote: Option<u8> = None;
    let mut i = from;
    while i < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            if c == b'\\' {
                i += 1;
            } else if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' | b'`' => quote = Some(c),
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// A literal argument value: what `new Function("return [" + args + "]")()`
/// evaluates to for the static forms Vite accepts.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    /// A string literal.
    Str(String),
    /// A template literal without substitutions: a pattern or a `base`
    /// (the plugin's `glob_values`, `update_options`), nothing else.
    Template(String),
    Num(f64),
    Bool(bool),
    Null,
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

impl Value {
    /// The value as the native plugin's query object writes it: a string
    /// literal as is, a boolean as `true`/`false`, a number as Rust prints
    /// the f64, `null`; a template, an array or an object is skipped
    /// (`None`, the plugin's `_ => continue`).
    fn as_native_query_value(&self) -> Option<String> {
        match self {
            Value::Str(s) => Some(s.clone()),
            Value::Num(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            Value::Null => Some("null".into()),
            Value::Template(_) | Value::Array(_) | Value::Object(_) => None,
        }
    }
}

/// The call's arguments as the native plugin reads them (`glob_values`,
/// `update_options`): the patterns are the first argument's string literals
/// and substitution-free templates, alone or as an array's elements, and
/// the options the second argument's literal properties; anything else (a
/// variable, a call, a spread) counts for nothing, so `import.meta.glob(p)`
/// is an empty object. `Some(None)` for no argument at all (the plugin
/// leaves the call as written), `None` only when the arguments do not
/// parse as the file's language (`source_type`).
#[allow(clippy::type_complexity)]
fn glob_args(src: &str, source_type: SourceType) -> Option<Option<(Vec<String>, GlobOptionPairs)>> {
    let wrapped = format!("[{src}]");
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &wrapped, source_type).parse_expression();
    let Expression::ArrayExpression(args) = parsed.ok()? else {
        return None;
    };
    if args.elements.is_empty() {
        return Some(None);
    }
    let string_of = |expr: &Expression| match static_value(expr) {
        Some(Value::Str(s) | Value::Template(s)) => Some(s),
        _ => None,
    };
    // TypeScript's `as const` and its kin around an argument are looked
    // through: the plugin runs after the TypeScript transform stripped
    // them.
    let argument = |at: usize| {
        args.elements
            .get(at)
            .and_then(|el| el.as_expression())
            .map(Expression::get_inner_expression)
    };
    let patterns = match argument(0) {
        Some(Expression::ArrayExpression(items)) => items
            .elements
            .iter()
            .filter_map(|el| el.as_expression().and_then(string_of))
            .collect(),
        Some(expr) => string_of(expr).into_iter().collect(),
        None => Vec::new(),
    };
    let opts = match argument(1) {
        Some(Expression::ObjectExpression(obj)) => obj
            .properties
            .iter()
            .filter_map(|prop| {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return None;
                };
                let key = match &p.key {
                    PropertyKey::StaticIdentifier(id) => id.name.to_string(),
                    // Written plainly or computed from a literal: the same key.
                    PropertyKey::StaticStringLiteral(s) | PropertyKey::StringLiteral(s) => {
                        crate::lit_str(s.value).to_string()
                    }
                    _ => return None,
                };
                Some((key, static_value(&p.value)?))
            })
            .collect(),
        _ => Vec::new(),
    };
    Some(Some((patterns, opts)))
}

fn static_value(expr: &Expression) -> Option<Value> {
    Some(match expr {
        Expression::StringLiteral(s) => Value::Str(crate::lit_str(s.value).to_string()),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => Value::Template(
            t.quasis
                .iter()
                .map(|q| q.value.cooked.map_or(q.value.raw.as_str(), crate::lit_str))
                .collect(),
        ),
        Expression::NumericLiteral(n) => Value::Num(n.value),
        Expression::BooleanLiteral(b) => Value::Bool(b.value),
        Expression::NullLiteral(_) => Value::Null,
        Expression::ParenthesizedExpression(p) => static_value(&p.expression)?,
        Expression::TSAsExpression(a) => static_value(&a.expression)?,
        Expression::TSSatisfiesExpression(a) => static_value(&a.expression)?,
        Expression::ArrayExpression(a) => {
            let mut items = Vec::with_capacity(a.elements.len());
            for el in &a.elements {
                match el {
                    ArrayExpressionElement::SpreadElement(_)
                    | ArrayExpressionElement::Elision(_) => return None,
                    other => items.push(static_value(other.as_expression()?)?),
                }
            }
            Value::Array(items)
        }
        Expression::ObjectExpression(o) => {
            let mut pairs = Vec::with_capacity(o.properties.len());
            for prop in &o.properties {
                let ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return None;
                };
                if p.key.is_computed() {
                    return None;
                }
                let key = match &p.key {
                    PropertyKey::StaticIdentifier(id) => id.name.to_string(),
                    PropertyKey::StaticStringLiteral(s) => crate::lit_str(s.value).to_string(),
                    PropertyKey::StaticNumericLiteral(n) => n.value.to_string(),
                    _ => return None,
                };
                pairs.push((key, static_value(&p.value)?));
            }
            Value::Object(pairs)
        }
        _ => return None,
    })
}

fn json(s: &str) -> String {
    serde_json::to_string(s).expect("a string serializes")
}

/// Vite's stripLiteral (strip-literal) on `code`: every comment, string body,
/// template text and regex literal body blanked to spaces, offsets and line
/// breaks kept (a multi-byte character becomes as many spaces as it has
/// bytes). A template's `${...}` code stays, as does every other piece of
/// code.
pub fn strip_literals(code: &str) -> String {
    const REGEX_AFTER_WORD: &[&str] = &[
        "return",
        "typeof",
        "instanceof",
        "in",
        "of",
        "new",
        "delete",
        "void",
        "throw",
        "case",
        "do",
        "else",
        "yield",
        "await",
    ];
    let src = code.as_bytes();
    let mut out = src.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for b in &mut out[from..to] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    };
    let is_word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80;
    // Open `${` substitutions, each with the `{` depth inside it.
    let mut templates: Vec<i32> = Vec::new();
    // A template's text from `from` to its closing backtick or next `${`.
    let quasi = |out: &mut Vec<u8>, templates: &mut Vec<i32>, from: usize| -> usize {
        let mut j = from;
        while j < src.len() {
            match src[j] {
                b'\\' => j += 2,
                b'`' => {
                    blank(out, from, j);
                    return j + 1;
                }
                b'$' if src.get(j + 1) == Some(&b'{') => {
                    blank(out, from, j);
                    templates.push(0);
                    return j + 2;
                }
                _ => j += 1,
            }
        }
        blank(out, from, src.len());
        src.len()
    };
    // js-tokens' regex-or-division call from the last significant token.
    let regex_allowed = |out: &[u8], at: usize| -> bool {
        let mut k = at;
        while k > 0 && out[k - 1].is_ascii_whitespace() {
            k -= 1;
        }
        if k == 0 {
            return true;
        }
        let ch = out[k - 1];
        if is_word(ch) {
            let mut w = k - 1;
            while w > 0 && is_word(out[w - 1]) {
                w -= 1;
            }
            let word = std::str::from_utf8(&out[w..k]).unwrap_or("");
            return REGEX_AFTER_WORD.contains(&word);
        }
        !matches!(ch, b')' | b']' | b'}' | b'"' | b'\'' | b'`')
    };
    let mut i = 0;
    while i < src.len() {
        let c = src[i];
        if c == b'/' && src.get(i + 1) == Some(&b'/') {
            let stop = memchr::memchr(b'\n', &src[i..]).map_or(src.len(), |n| i + n);
            blank(&mut out, i, stop);
            i = stop;
        } else if c == b'/' && src.get(i + 1) == Some(&b'*') {
            let stop =
                memchr::memmem::find(&src[i + 2..], b"*/").map_or(src.len(), |n| i + 2 + n + 2);
            blank(&mut out, i, stop);
            i = stop;
        } else if c == b'"' || c == b'\'' {
            let mut j = i + 1;
            while j < src.len() && src[j] != c && src[j] != b'\n' {
                j += if src[j] == b'\\' { 2 } else { 1 };
            }
            // strip-literal keeps an unclosed string as written.
            if src.get(j) == Some(&c) {
                blank(&mut out, i + 1, j);
            }
            i = j + 1;
        } else if c == b'`' {
            i = quasi(&mut out, &mut templates, i + 1);
        } else if c == b'}' && templates.last() == Some(&0) {
            templates.pop();
            i = quasi(&mut out, &mut templates, i + 1);
        } else if c == b'/' && regex_allowed(&out, i) {
            let mut j = i + 1;
            let mut class = false;
            while j < src.len() && src[j] != b'\n' && (class || src[j] != b'/') {
                match src[j] {
                    b'\\' => j += 1,
                    b'[' => class = true,
                    b']' => class = false,
                    _ => {}
                }
                j += 1;
            }
            if src.get(j) == Some(&b'/') {
                blank(&mut out, i + 1, j);
            }
            i = j + 1;
        } else {
            if let Some(depth) = templates.last_mut() {
                match c {
                    b'{' => *depth += 1,
                    b'}' => *depth -= 1,
                    _ => {}
                }
            }
            i += 1;
        }
    }
    // Only ASCII spaces replaced whole UTF-8 sequences' bytes, and every
    // blanked range starts and ends on a character boundary of `code`.
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Vite's getWorkerType (workerImportMetaUrl.ts) for the `new Worker(...)` call
/// whose `new URL(...)` argument ends at `from`: `classic` with no options,
/// `ignore` for options marked `/* @vite-ignore */`, else the options' static
/// `type` when it is `module` or `classic`, and `classic` otherwise.
fn worker_type(raw: &str, clean: &str, from: usize) -> &'static str {
    let Some(comma) = clean[from..].find(',').map(|i| from + i) else {
        return "classic";
    };
    // findClosingParen: the `)` closing `new Worker(`.
    let mut depth = 1;
    let mut end = None;
    for (i, c) in clean[from..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(from + i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(end) = end.filter(|&end| comma < end) else {
        return "classic";
    };
    static IGNORE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let ignore = IGNORE.get_or_init(|| regex::Regex::new(r"/\*\s*@vite-ignore\s*\*/").unwrap());
    let options = &raw[comma + 1..end];
    if ignore.is_match(options) {
        return "ignore";
    }
    if clean[comma + 1..end].trim().is_empty() {
        return "classic";
    }
    // Keys and values are read off the raw options, but only where they are
    // code: strip_literals keeps a string's quotes and blanks its body and
    // every comment, so a match inside either has no twin in `clean`, and a
    // comment between key, colon and value reads as spaces. Only the options
    // object's own keys count, and the last `type` wins, as in the evaluated
    // object.
    static TYPE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let type_re =
        TYPE.get_or_init(|| regex::Regex::new(r#"(?:^|[^\w$])(["']?type["']?)"#).unwrap());
    let base = comma + 1;
    let is_code = |at: usize| clean.as_bytes().get(base + at) == raw.as_bytes().get(base + at);
    let depth_at = |at: usize| {
        clean.as_bytes()[base..base + at]
            .iter()
            .fold(0i32, |depth, b| match b {
                b'{' | b'[' | b'(' => depth + 1,
                b'}' | b']' | b')' => depth - 1,
                _ => depth,
            })
    };
    let code = &clean.as_bytes()[base..end];
    let skip_space = |mut at: usize| {
        while code.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        at
    };
    let mut found = "classic";
    for caps in type_re.captures_iter(options) {
        let key = caps.get(1).expect("key group");
        if !is_code(key.start()) || !is_code(key.end() - 1) || depth_at(key.start()) != 1 {
            continue;
        }
        let colon = skip_space(key.end());
        if code.get(colon) != Some(&b':') {
            continue;
        }
        let open = skip_space(colon + 1);
        let value = code
            .get(open)
            .filter(|q| matches!(q, b'"' | b'\'' | b'`'))
            .and_then(|q| code[open + 1..].iter().position(|c| c == q))
            .map(|len| &options[open + 1..open + 1 + len]);
        found = if value == Some("module") {
            "module"
        } else {
            "classic"
        };
    }
    found
}

/// One `new URL(<literal>, import.meta.url)` site (or the URL of a
/// `new Worker(new URL(...))`), found on the stripped code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaUrl {
    /// The span the rewrite replaces: the `new URL(...)` expression.
    pub start: usize,
    pub end: usize,
    pub kind: MetaUrlKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaUrlKind {
    /// `new Worker(new URL(file, ...))`: `shared` for a SharedWorker;
    /// `worker_type` as Vite's getWorkerType reads the options (`module`,
    /// `classic` or `ignore`).
    Worker {
        file: String,
        postfix: String,
        shared: bool,
        worker_type: &'static str,
    },
    /// `new URL(file, import.meta.url)` of an asset.
    Asset { file: String, postfix: String },
    /// A template URL with substitutions: Vite's eager `?url` glob lookup.
    Template { replacement: String },
}

impl MetaUrlKind {
    /// The file part to resolve, when the site names one.
    pub fn file(&self) -> Option<&str> {
        match self {
            MetaUrlKind::Worker { file, .. } | MetaUrlKind::Asset { file, .. } => Some(file),
            MetaUrlKind::Template { .. } => None,
        }
    }
}

/// The `new URL(..., import.meta.url)` sites of a client module, in order,
/// as Vite's worker and asset import-meta-url plugins match them: on the
/// code with literals stripped (a commented-out call or one spelled inside a
/// string is none), skipping `/* @vite-ignore */` and `data:` URLs. A
/// template worker URL with substitutions is an error, as in Vite.
pub fn scan_import_meta_urls(code: &str, id: &str) -> Result<Vec<MetaUrl>, GlobError> {
    if !code.contains("import.meta.url") {
        return Ok(Vec::new());
    }
    static WORKER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static ASSET: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let worker_re = WORKER.get_or_init(|| {
        regex::Regex::new(
            r#"\bnew\s+(Worker|SharedWorker)\s*\(\s*(new\s+URL\s*\(\s*('[^']+'|"[^"]+"|`[^`]+`)\s*,\s*import\.meta\.url\s*(?:,\s*)?\))"#,
        )
        .expect("worker url regex")
    });
    let asset_re = ASSET.get_or_init(|| {
        regex::Regex::new(
            r#"\bnew\s+URL\s*\(\s*('[^']+'|"[^"]+"|`[^`]+`)\s*,\s*import\.meta\.url\s*(?:,\s*)?\)"#,
        )
        .expect("asset url regex")
    });
    let clean = strip_literals(code);
    let mut sites = Vec::new();
    for caps in worker_re.captures_iter(&clean) {
        let exp = caps.get(2).expect("expression group");
        let url = caps.get(3).expect("url group");
        let raw = &code[url.start()..url.end()];
        if raw.starts_with('`') && raw.contains("${") {
            return Err(GlobError(format!(
                "`new URL(url, import.meta.url)` is not supported in dynamic template string. ({id})"
            )));
        }
        let (file, postfix) = split_postfix(&raw[1..raw.len() - 1]);
        sites.push(MetaUrl {
            start: exp.start(),
            end: exp.end(),
            kind: MetaUrlKind::Worker {
                file: file.to_string(),
                postfix: postfix.to_string(),
                shared: &caps[1] == "SharedWorker",
                worker_type: worker_type(code, &clean, exp.end()),
            },
        });
    }
    static IGNORE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let ignore = IGNORE.get_or_init(|| regex::Regex::new(r"/\*\s*@vite-ignore\s*\*/").unwrap());
    let mut assets = Vec::new();
    for caps in asset_re.captures_iter(&clean) {
        let whole = caps.get(0).expect("match");
        let url = caps.get(1).expect("url group");
        // A worker's URL, taken above.
        if sites
            .iter()
            .any(|s: &MetaUrl| whole.start() >= s.start && whole.end() <= s.end)
        {
            continue;
        }
        if ignore.is_match(&code[whole.start()..url.start()]) {
            continue;
        }
        let raw = &code[url.start()..url.end()];
        if raw.starts_with('`') && raw.contains("${") {
            let q = query_delimiter(raw);
            let (pure, query_string) = match q {
                Some(q) => (format!("{}`", &raw[..q]), &raw[q..raw.len() - 1]),
                None => (raw.to_string(), ""),
            };
            let pattern = template_glob(&pure);
            // Vite leaves a pattern that starts with a wildcard alone.
            if pattern.starts_with('*') {
                continue;
            }
            let query = if query_string.is_empty() {
                "?url".to_string()
            } else {
                format!("?url&{}", &query_string[1..])
            };
            let opts = format!(
                "{{\"eager\":true,\"import\":\"default\",\"query\":{}}}",
                json(&query)
            );
            assets.push(MetaUrl {
                start: whole.start(),
                end: whole.end(),
                kind: MetaUrlKind::Template {
                    replacement: format!(
                        "new URL((import.meta.glob({}, {opts}))[{pure}], import.meta.url)",
                        json(&pattern)
                    ),
                },
            });
            continue;
        }
        let url_text = &raw[1..raw.len() - 1];
        if url_text
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("data:")
        {
            continue;
        }
        let (file, postfix) = split_postfix(url_text);
        assets.push(MetaUrl {
            start: whole.start(),
            end: whole.end(),
            kind: MetaUrlKind::Asset {
                file: file.to_string(),
                postfix: postfix.to_string(),
            },
        });
    }
    sites.extend(assets);
    Ok(sites)
}

/// Whether a URL names no file at all (`https:`, `blob:`).
pub fn has_scheme(file: &str) -> bool {
    let mut chars = file.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && file.find(':').is_some_and(|i| {
            file[..i]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
        })
}

/// How a site resolved: the file it names, the worker entry itself, or
/// nothing (the site stays as written).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaUrlTarget {
    File(PathBuf),
    /// The file's built URL, known already (a build that bundled the worker
    /// or wrote the asset as it resolved the site): the literal Vite's
    /// plugins leave once renderChunk fills their placeholder in, written
    /// as it is, so it carries the site's `#hash` when the URL keeps one.
    Literal(String),
    /// A worker starting its own entry: `self.location.href`.
    SelfWorker,
    /// The built URL as a JavaScript expression the bundler fills in when
    /// the chunk renders (a file URL reference, a data URL string), spliced
    /// as it is: Vite's `__VITE_ASSET__` placeholder in a string, which its
    /// asset plugin's renderChunk replaces.
    Expr(String),
    Unresolved,
}

/// Applies the rewrites for `sites` (as [`scan_import_meta_urls`] returned
/// them) with their resolved `targets`: a worker URL becomes its file's
/// `?worker&url` import, an asset URL its `?url` import (Vite's injectQuery:
/// the new query first, then the URL's own; a hash stays on the URL), a
/// template URL the eager glob lookup [`transform_glob`] expands next.
pub fn apply_import_meta_urls(code: &str, sites: &[MetaUrl], targets: &[MetaUrlTarget]) -> String {
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut hoisted: Vec<String> = Vec::new();
    let hoist = |prefix: &str, spec: String, hoisted: &mut Vec<String>| {
        let ident = format!("__oj_{prefix}{}", hoisted.len());
        hoisted.push(format!("import {ident} from {};", json(&spec)));
        ident
    };
    for (site, target) in sites.iter().zip(targets) {
        match (&site.kind, target) {
            (MetaUrlKind::Template { replacement }, _) => {
                edits.push((site.start, site.end, replacement.clone()))
            }
            (_, MetaUrlTarget::Unresolved) => {}
            (MetaUrlKind::Worker { .. }, MetaUrlTarget::SelfWorker) => {
                edits.push((site.start, site.end, "self.location.href".into()))
            }
            (
                MetaUrlKind::Worker {
                    postfix,
                    shared,
                    worker_type,
                    ..
                },
                MetaUrlTarget::File(abs),
            ) => {
                let kind = if *shared { "sharedworker" } else { "worker" };
                // `worker_type` (oj's own) carries the options' worker type to
                // the URL module, which names the file `?worker_file&type=<type>`.
                let ident = hoist(
                    "worker_url",
                    inject_query(
                        &abs.to_string_lossy(),
                        postfix,
                        &format!("{kind}&url&worker_type={worker_type}"),
                    ),
                    &mut hoisted,
                );
                edits.push((
                    site.start,
                    site.end,
                    format!("new URL(/* @vite-ignore */ {ident}, '' + import.meta.url)"),
                ));
            }
            (MetaUrlKind::Asset { postfix, .. }, MetaUrlTarget::File(abs)) => {
                let hash = postfix.starts_with('#');
                let query_postfix = if hash { "" } else { postfix.as_str() };
                let ident = hoist(
                    "asset_url",
                    inject_query(&abs.to_string_lossy(), query_postfix, "url"),
                    &mut hoisted,
                );
                let href = if hash {
                    format!("{ident} + {}", json(postfix))
                } else {
                    ident
                };
                edits.push((
                    site.start,
                    site.end,
                    format!("new URL({href}, '' + import.meta.url)"),
                ));
            }
            // The built URL as Vite's plugins leave it (the worker plugin's
            // `/* @vite-ignore */`, the asset plugin's not): a string in the
            // call, nothing hoisted.
            (MetaUrlKind::Worker { .. }, MetaUrlTarget::Expr(expr)) => edits.push((
                site.start,
                site.end,
                format!("new URL(/* @vite-ignore */ {expr}, '' + import.meta.url)"),
            )),
            (MetaUrlKind::Asset { .. }, MetaUrlTarget::Expr(expr)) => edits.push((
                site.start,
                site.end,
                format!("new URL({expr}, '' + import.meta.url)"),
            )),
            (MetaUrlKind::Worker { .. }, MetaUrlTarget::Literal(url)) => edits.push((
                site.start,
                site.end,
                format!(
                    "new URL(/* @vite-ignore */ {}, '' + import.meta.url)",
                    json(url)
                ),
            )),
            // The literal is the final URL, the caller's to write with or
            // without the site's postfix (Vite keeps a `#hash` on a file's
            // URL and none on a data URL).
            (MetaUrlKind::Asset { .. }, MetaUrlTarget::Literal(url)) => edits.push((
                site.start,
                site.end,
                format!("new URL({}, '' + import.meta.url)", json(url)),
            )),
            (MetaUrlKind::Asset { .. }, MetaUrlTarget::SelfWorker) => {}
        }
    }
    if edits.is_empty() {
        return code.to_string();
    }
    edits.sort_by_key(|e| e.0);
    let mut out = String::with_capacity(code.len());
    let mut last = 0;
    for (start, end, text) in edits {
        out.push_str(&code[last..start]);
        out.push_str(&text);
        out.push_str(&"\n".repeat(code[start..end].matches('\n').count()));
        last = end;
    }
    out.push_str(&code[last..]);
    if hoisted.is_empty() {
        out
    } else {
        format!("{} {out}", hoisted.join(" "))
    }
}

fn split_postfix(url: &str) -> (&str, &str) {
    match url.find(['?', '#']) {
        Some(i) => (&url[..i], &url[i..]),
        None => (url, ""),
    }
}

/// Vite's injectQuery: the new query first, then the URL's own.
fn inject_query(file: &str, postfix: &str, query: &str) -> String {
    match postfix.strip_prefix('?') {
        Some(own) => format!("{file}?{query}&{own}"),
        None => format!("{file}?{query}{postfix}"),
    }
}

/// Vite's getQueryDelimiterIndex: the first `?` outside a `${...}`.
fn query_delimiter(raw: &str) -> Option<usize> {
    let mut depth = 0i32;
    for (i, c) in raw.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            '?' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

/// Vite's buildGlobPattern: a template's text with each `${...}` run as one
/// `*`.
fn template_glob(raw: &str) -> String {
    let body = &raw[1..raw.len() - 1];
    let b = body.as_bytes();
    let mut pattern = String::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' && b.get(i + 1) == Some(&b'{') {
            let mut depth = 1;
            i += 2;
            while i < b.len() && depth > 0 {
                match b[i] {
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            if !pattern.ends_with('*') {
                pattern.push('*');
            }
        } else {
            let ch = body[i..].chars().next().expect("in bounds");
            pattern.push(ch);
            i += ch.len_utf8();
        }
    }
    pattern
}

#[cfg(test)]
#[path = "meta_glob_tests.rs"]
mod tests;

/// Vite's worker-post plugin for a classic (`iife`) worker bundle, which a
/// build runs natively (rolldown's `builtin:vite-web-worker-post`, a "post"
/// transformAst over every module, its `visit_expression`): an
/// `import.meta.url` read as a member expression is `self.location.href`;
/// `import.meta`'s other members (`import.meta.env.MODE`,
/// `import.meta.ROLLUP_FILE_URL_<ref>`, which the bundler fills in later)
/// are left as written, the member expression not walked into; a bare
/// `import.meta` anywhere else (`import.meta[k]`, `import.meta?.url`, the
/// object of an assignment target, as the mozjpeg codec's `import.meta.url
/// = "https://localhost"` has it, a value) is `_vite_importMeta`, a `var
/// _vite_importMeta = { url: self.location.href }` the plugin puts first
/// in the module. `None` when the module has no `import.meta`.
pub fn rewrite_classic_worker_import_meta(code: &str) -> Option<String> {
    if !code.contains("import.meta") {
        return None;
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, SourceType::mjs()).parse();
    if parsed.fatal_error {
        return None;
    }
    struct Finder {
        edits: Vec<(usize, usize, &'static str)>,
        inject: bool,
    }
    impl<'a> oxc_ast_visit::Visit<'a> for Finder {
        fn visit_expression(&mut self, it: &Expression<'a>) {
            match it {
                Expression::StaticMemberExpression(m)
                    if matches!(m.object, Expression::ImportMeta(_)) =>
                {
                    if m.property.name == "url" {
                        self.edits.push((
                            m.span.start as usize,
                            m.span.end as usize,
                            "self.location.href",
                        ));
                    }
                }
                Expression::ImportMeta(meta) => {
                    self.inject = true;
                    self.edits.push((
                        meta.span.start as usize,
                        meta.span.end as usize,
                        "_vite_importMeta",
                    ));
                }
                _ => oxc_ast_visit::walk::walk_expression(self, it),
            }
        }
    }
    let mut finder = Finder {
        edits: Vec::new(),
        inject: false,
    };
    oxc_ast_visit::Visit::visit_program(&mut finder, &parsed.program);
    if finder.edits.is_empty() {
        return None;
    }
    finder.edits.sort_by_key(|e| e.0);
    let mut out = String::with_capacity(code.len() + 64);
    if finder.inject {
        out.push_str("var _vite_importMeta = { url: self.location.href };\n");
    }
    let mut last = 0;
    for (start, end, text) in finder.edits {
        out.push_str(&code[last..start]);
        out.push_str(text);
        last = end;
    }
    out.push_str(&code[last..]);
    Some(out)
}

#[cfg(test)]
mod classic_worker_tests {
    use super::rewrite_classic_worker_import_meta;

    #[test]
    fn import_meta_in_a_classic_worker_is_vites() {
        let code = "const u = import.meta.url;\nif (import.meta.url === undefined) import.meta.url = \"https://localhost\";\nconst m = import.meta;\nconsole.log(\"import.meta.url stays in a string\");\n";
        let out = rewrite_classic_worker_import_meta(code).unwrap();
        assert!(out.starts_with("var _vite_importMeta = { url: self.location.href };\nconst u = self.location.href;\n"), "{out}");
        // An assignment to `import.meta.url` goes through the object, as
        // Vite's build leaves it.
        assert!(
            out.contains(
                "self.location.href === undefined) _vite_importMeta.url = \"https://localhost\""
            ),
            "{out}"
        );
        assert!(out.contains("const m = _vite_importMeta;"), "{out}");
        assert!(
            out.contains("\"import.meta.url stays in a string\""),
            "{out}"
        );
        assert_eq!(out.matches('\n').count(), code.matches('\n').count() + 1);
        let compound = rewrite_classic_worker_import_meta("import.meta.url += \"a\";\nimport.meta.url ??= \"z\";\nconst eq = import.meta.url == \"b\";\n").unwrap();
        assert!(
            compound.contains("_vite_importMeta.url += \"a\";\n_vite_importMeta.url ??= \"z\";\nconst eq = self.location.href == \"b\";"),
            "{compound}"
        );
        assert!(rewrite_classic_worker_import_meta("const x = 1;\n").is_none());
        let reads =
            rewrite_classic_worker_import_meta("new URL(\"/a.wasm\", '' + import.meta.url)\n")
                .unwrap();
        assert_eq!(reads, "new URL(\"/a.wasm\", '' + self.location.href)\n");
    }

    // rolldown's visitor leaves a member expression on `import.meta` that
    // is not `.url` alone, so the bundler's own `import.meta.env` and
    // `import.meta.ROLLUP_FILE_URL_<ref>` placeholders survive the worker
    // bundle (a text rewrite of every `import.meta` left them `undefined`
    // at runtime). A bare `import.meta` in any other position is the
    // object, which the module then declares.
    #[test]
    fn only_import_meta_url_and_a_bare_import_meta_are_rewritten() {
        let code = "const mode = import.meta.env.MODE;\nconst asset = import.meta.ROLLUP_FILE_URL_abc;\nconst dev = import.meta.env?.DEV;\n";
        assert_eq!(rewrite_classic_worker_import_meta(code), None);
        assert_eq!(
            rewrite_classic_worker_import_meta("const u = import.meta.url;\n").unwrap(),
            "const u = self.location.href;\n"
        );
        let bare = rewrite_classic_worker_import_meta(
            "const m = import.meta;\nconst k = import.meta[\"url\"];\nconst o = import.meta?.url;\nimport.meta.url = \"x\";\nconst e = import.meta.env.MODE;\n",
        )
        .unwrap();
        assert_eq!(
            bare,
            "var _vite_importMeta = { url: self.location.href };\nconst m = _vite_importMeta;\nconst k = _vite_importMeta[\"url\"];\nconst o = _vite_importMeta?.url;\n_vite_importMeta.url = \"x\";\nconst e = import.meta.env.MODE;\n"
        );
        // Inside functions, calls and templates alike, and nothing in a
        // string.
        let nested = rewrite_classic_worker_import_meta(
            "function f() { return `${import.meta.url}?x` + \"import.meta.url\"; }\nself.onmessage = () => fetch(new URL(\"./a.bin\", import.meta.url));\n",
        )
        .unwrap();
        assert_eq!(
            nested,
            "function f() { return `${self.location.href}?x` + \"import.meta.url\"; }\nself.onmessage = () => fetch(new URL(\"./a.bin\", self.location.href));\n"
        );
    }
}
