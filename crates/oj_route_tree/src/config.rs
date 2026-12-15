// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The generator's configuration (`config.ts`): its defaults, the
//! `tsr.config.json` + inline merge, its validation, and the token regexes
//! built from it.

use crate::paths::{self, AddExtensions};
use crate::{Error, Result};
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    React,
    Solid,
    Vue,
}

impl Target {
    /// The framework package the tree imports from (`fullPkg`).
    pub fn full_pkg(self) -> &'static str {
        match self {
            Target::React => "@tanstack/react-router",
            Target::Solid => "@tanstack/solid-router",
            Target::Vue => "@tanstack/vue-router",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuoteStyle {
    Single,
    Double,
}

/// `indexToken` / `routeToken`: a literal or a regular expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenMatcher {
    Literal(String),
    Regex { source: String, flags: String },
}

/// `virtualRouteConfig`: the route tree given inline, or the path of the
/// module exporting it.
#[derive(Clone, Debug)]
pub enum VirtualRouteConfig {
    Inline(crate::virtual_routes::VirtualRootRoute),
    File(String),
}

#[derive(Clone, Debug)]
pub struct Config {
    pub target: Target,
    pub virtual_route_config: Option<VirtualRouteConfig>,
    pub route_file_prefix: Option<String>,
    pub route_file_ignore_prefix: String,
    pub route_file_ignore_pattern: Option<String>,
    /// Absolute.
    pub routes_directory: String,
    /// Absolute.
    pub generated_route_tree: String,
    pub quote_style: QuoteStyle,
    pub semicolons: bool,
    pub route_tree_file_header: Vec<String>,
    pub route_tree_file_footer: Vec<String>,
    pub index_token: TokenMatcher,
    pub route_token: TokenMatcher,
    pub disable_types: bool,
    pub add_extensions: AddExtensions,
    pub enable_route_tree_formatting: bool,
    pub import_routes_using_absolute_paths: bool,
    /// `disableLogging`: the package's logger says nothing; the warnings a
    /// run collects are then the caller's to keep quiet.
    pub disable_logging: bool,
}

pub const DEFAULT_HEADER: [&str; 3] = [
    "/* eslint-disable */",
    "// @ts-nocheck",
    "// noinspection JSUnusedGlobalSymbols",
];

fn take_str(m: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(Error::Unsupported(format!(
            "option {key} is not a string: {other}"
        ))),
    }
}

fn take_bool(m: &Map<String, Value>, key: &str) -> Result<Option<bool>> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(other) => Err(Error::Unsupported(format!(
            "option {key} is not a boolean: {other}"
        ))),
    }
}

fn take_lines(m: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| match v {
                Value::String(s) => Ok(s.clone()),
                other => Err(Error::Unsupported(format!(
                    "option {key} holds a non-string: {other}"
                ))),
            })
            .collect::<Result<Vec<_>>>()
            .map(Some),
        Some(other) => Err(Error::Unsupported(format!(
            "option {key} is not an array: {other}"
        ))),
    }
}

fn take_token(m: &Map<String, Value>, key: &str) -> Result<Option<TokenMatcher>> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(TokenMatcher::Literal(s.clone()))),
        Some(Value::Object(o)) => {
            let source = match o.get("regex") {
                Some(Value::String(s)) => s.clone(),
                _ => {
                    return Err(Error::Unsupported(format!(
                        "option {key} is an object without a regex string"
                    )));
                }
            };
            let flags = match o.get("flags") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.clone(),
                _ => return Err(Error::Unsupported(format!("option {key} has odd flags"))),
            };
            Ok(Some(TokenMatcher::Regex { source, flags }))
        }
        Some(other) => Err(Error::Unsupported(format!(
            "option {key} is neither a string nor a regex object: {other}"
        ))),
    }
}

impl Config {
    /// `getConfig(inline, configDirectory)`: `tsr.config.json` under
    /// `config_directory` (when there is one) merged with `inline`, inline
    /// winning; defaults applied; relative paths resolved against
    /// `config_directory`.
    pub fn load(inline: &Map<String, Value>, config_directory: &str) -> Result<Config> {
        let file = std::fs::read_to_string(format!("{config_directory}/tsr.config.json")).ok();
        let mut merged: Map<String, Value> = match file {
            Some(text) => match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(o)) => o,
                Ok(_) => {
                    return Err(Error::Unsupported(
                        "tsr.config.json is not an object".into(),
                    ));
                }
                Err(e) => return Err(Error::Unsupported(format!("tsr.config.json: {e}"))),
            },
            None => Map::new(),
        };
        for (k, v) in inline {
            merged.insert(k.clone(), v.clone());
        }
        Config::from_merged(&merged, config_directory)
    }

    pub fn from_merged(m: &Map<String, Value>, config_directory: &str) -> Result<Config> {
        if let Some(Value::Object(exp)) = m.get("experimental")
            && exp.get("enableCodeSplitting").is_some()
        {
            return Err(Error::Route("\n------\n⚠️ ⚠️ ⚠️\nERROR: The \"experimental.enableCodeSplitting\" flag has been made stable and is now \"autoCodeSplitting\". Please update your configuration file to use \"autoCodeSplitting\" instead of \"experimental.enableCodeSplitting\".\n------\n".into()));
        }
        for key in ["customScaffolding", "plugins"] {
            if matches!(m.get(key), Some(v) if !v.is_null()) {
                return Err(Error::Unsupported(format!("option {key} is set")));
            }
        }
        let target = match take_str(m, "target")?.as_deref() {
            None | Some("react") => Target::React,
            Some("solid") => Target::Solid,
            Some("vue") => Target::Vue,
            Some(other) => return Err(Error::Unsupported(format!("target {other}"))),
        };
        let virtual_route_config = match m.get("virtualRouteConfig") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(VirtualRouteConfig::File(s.clone())),
            Some(v @ Value::Object(_)) => Some(VirtualRouteConfig::Inline(
                crate::virtual_routes::VirtualRootRoute::from_json(v)?,
            )),
            Some(other) => {
                return Err(Error::Unsupported(format!(
                    "virtualRouteConfig is neither a path nor a route object: {other}"
                )));
            }
        };
        let quote_style = match take_str(m, "quoteStyle")?.as_deref() {
            None | Some("single") => QuoteStyle::Single,
            Some("double") => QuoteStyle::Double,
            Some(other) => return Err(Error::Unsupported(format!("quoteStyle {other}"))),
        };
        let disable_types = take_bool(m, "disableTypes")?.unwrap_or(false);
        let add_extensions = match m.get("addExtensions") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => AddExtensions::Strip,
            Some(Value::Bool(true)) => AddExtensions::Keep,
            Some(Value::String(s)) => AddExtensions::Ext(if s.starts_with('.') {
                s.clone()
            } else {
                format!(".{s}")
            }),
            Some(other) => {
                return Err(Error::Unsupported(format!("addExtensions {other}")));
            }
        };
        let mut generated_route_tree =
            take_str(m, "generatedRouteTree")?.unwrap_or_else(|| "./src/routeTree.gen.ts".into());
        if disable_types
            && let Some(stripped) = generated_route_tree
                .strip_suffix(".tsx")
                .or_else(|| generated_route_tree.strip_suffix(".ts"))
        {
            generated_route_tree = format!("{stripped}.js");
        }
        let routes_directory =
            take_str(m, "routesDirectory")?.unwrap_or_else(|| "./src/routes".into());
        let config = Config {
            target,
            virtual_route_config,
            route_file_prefix: take_str(m, "routeFilePrefix")?,
            route_file_ignore_prefix: take_str(m, "routeFileIgnorePrefix")?
                .unwrap_or_else(|| "-".into()),
            // The package tests the option for truthiness: an empty pattern
            // is none (where `new RegExp('')` would match every name).
            route_file_ignore_pattern: take_str(m, "routeFileIgnorePattern")?
                .filter(|p| !p.is_empty()),
            routes_directory: paths::resolve(config_directory, &routes_directory),
            generated_route_tree: paths::resolve(config_directory, &generated_route_tree),
            quote_style,
            semicolons: take_bool(m, "semicolons")?.unwrap_or(false),
            route_tree_file_header: take_lines(m, "routeTreeFileHeader")?
                .unwrap_or_else(|| DEFAULT_HEADER.iter().map(|s| s.to_string()).collect()),
            route_tree_file_footer: take_lines(m, "routeTreeFileFooter")?.unwrap_or_default(),
            index_token: take_token(m, "indexToken")?
                .unwrap_or(TokenMatcher::Literal("index".into())),
            route_token: take_token(m, "routeToken")?
                .unwrap_or(TokenMatcher::Literal("route".into())),
            disable_types,
            add_extensions,
            enable_route_tree_formatting: take_bool(m, "enableRouteTreeFormatting")?
                .unwrap_or(true),
            import_routes_using_absolute_paths: take_bool(m, "importRoutesUsingAbsolutePaths")?
                .unwrap_or(false),
            disable_logging: take_bool(m, "disableLogging")?.unwrap_or(false),
        };
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        if self.index_token == self.route_token {
            return Err(Error::Route(
                "The \"indexToken\" and \"routeToken\" options must be different.".into(),
            ));
        }
        if self.route_file_ignore_prefix.trim() == "_" {
            return Err(Error::Route("The \"routeFileIgnorePrefix\" cannot be an underscore (\"_\"). This is a reserved character used to denote a pathless route. Please use a different prefix.".into()));
        }
        Ok(())
    }

    /// The quote the tree's strings are written with.
    pub fn quote(&self) -> char {
        match self.quote_style {
            QuoteStyle::Single => '\'',
            QuoteStyle::Double => '"',
        }
    }
}

/// The `escapeRegExp` of a literal token.
pub fn escape_regex(s: &str) -> String {
    regex::escape(s)
}

/// A JS regular expression's flags as a Rust inline flag group; `g` and `y`
/// are dropped as the generator drops them, `u` means nothing here.
///
/// `i` folds case by Unicode's simple folding where JS (without `u`) folds
/// by `toUpperCase` per code unit: the two agree on every letter but the
/// few whose upper case is ASCII (`\u{17F}`, `\u{212A}`), which JS leaves
/// unmatched; ASCII-only folding would miss every non-ASCII letter instead.
fn rust_flags(flags: &str) -> Result<String> {
    let mut out = String::new();
    for f in flags.chars() {
        match f {
            'g' | 'y' | 'u' => {}
            'i' | 'm' | 's' => out.push(f),
            other => {
                return Err(Error::Unsupported(format!("regex flag {other}")));
            }
        }
    }
    Ok(if out.is_empty() {
        out
    } else {
        format!("(?{out})")
    })
}

/// JS's `\s` (the same with or without `u`): WhiteSpace and LineTerminator.
const JS_SPACE: &str =
    "\\t\\n\\x0B\\x0C\\r \\u00A0\\u1680\\u2000-\\u200A\\u2028\\u2029\\u202F\\u205F\\u3000\\uFEFF";

/// The escaped letters JS gives a meaning without `u`; any other escaped
/// letter is the letter itself (`\p` is `p`, `\A` is `A`), where the crate
/// reads `\p{L}` as a Unicode class and `\A` as an anchor.
const JS_ESCAPE_LETTERS: &str = "bBdDwWsSfnrtvcxuk";

/// `{n}`, `{n,}` or `{n,m}` at the start of `rest`: the quantifier's text
/// after the brace. Any other brace is a literal in JS without `u`, where
/// the crate rejects it.
fn quantifier(rest: &str) -> Option<&str> {
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let n = digits(rest);
    if n == 0 {
        return None;
    }
    let mut end = n;
    if rest[end..].starts_with(',') {
        end += 1;
        end += digits(&rest[end..]);
    }
    rest[end..].starts_with('}').then(|| &rest[..end + 1])
}

/// A JS pattern (the generator compiles its patterns without the `u` flag)
/// as the regex crate reads it: `\d`, `\w` and `\b` are ASCII in JS where
/// the crate's are Unicode, `\s` is JS's own list, an escaped letter with
/// no JS meaning is the letter, a brace that opens no quantifier is a
/// literal, `[^]` is any character, and inside a class `[` is a literal in
/// JS where the crate opens a nested class. What the crate cannot say the
/// same way (`\B`, the empty class `[]`, a lookaround, a backreference)
/// comes back as unsupported, from here or from its parser.
fn translate(pattern: &str) -> Result<String> {
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut chars = pattern.chars();
    let mut in_class = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let Some(e) = chars.next() else {
                    return Err(Error::Unsupported(format!(
                        "regex {pattern:?} ends with a backslash"
                    )));
                };
                match (e, in_class) {
                    (l, _) if l.is_ascii_alphabetic() && !JS_ESCAPE_LETTERS.contains(l) => {
                        out.push(l);
                    }
                    ('d', false) => out.push_str("[0-9]"),
                    ('d', true) => out.push_str("0-9"),
                    ('D', _) => out.push_str("[^0-9]"),
                    ('w', false) => out.push_str("[0-9A-Za-z_]"),
                    ('w', true) => out.push_str("0-9A-Za-z_"),
                    ('W', _) => out.push_str("[^0-9A-Za-z_]"),
                    ('s', false) => out.push_str(&format!("[{JS_SPACE}]")),
                    ('s', true) => out.push_str(JS_SPACE),
                    ('S', _) => out.push_str(&format!("[^{JS_SPACE}]")),
                    ('b', false) => out.push_str("(?-u:\\b)"),
                    ('B', false) => {
                        return Err(Error::Unsupported(format!(
                            "regex {pattern:?} uses \\B, which has no ASCII form here"
                        )));
                    }
                    _ => {
                        out.push('\\');
                        out.push(e);
                    }
                }
            }
            // JS knows `(?:`, `(?=`, `(?!`, `(?<name>`, `(?<=` and `(?<!`
            // and rejects any other `(?` group; the crate would read `(?i)`
            // as an inline flag and `(?P<n>` as a named group.
            '(' if !in_class && chars.as_str().starts_with('?') => {
                let mut rest = chars.as_str()[1..].chars();
                if !matches!(rest.next(), Some(':' | '=' | '!' | '<')) {
                    return Err(Error::Unsupported(format!(
                        "regex {pattern:?} has a group JS does not know"
                    )));
                }
                out.push('(');
            }
            '[' if !in_class => {
                let rest = chars.as_str();
                if rest.starts_with(']') {
                    return Err(Error::Unsupported(format!(
                        "regex {pattern:?} has an empty class, which matches nothing in JS"
                    )));
                }
                if let Some(after) = rest.strip_prefix("^]") {
                    out.push_str("(?s:.)");
                    chars = after.chars();
                    continue;
                }
                in_class = true;
                out.push('[');
            }
            '{' if !in_class => match quantifier(chars.as_str()) {
                Some(q) => {
                    out.push('{');
                    out.push_str(q);
                    chars = chars.as_str()[q.len()..].chars();
                }
                None => out.push_str("\\{"),
            },
            '}' if !in_class => out.push_str("\\}"),
            // Literal in a JS class; a nested class or a set operation here.
            '[' | '&' | '~' if in_class => {
                out.push('\\');
                out.push(c);
            }
            ']' if in_class => {
                in_class = false;
                out.push(']');
            }
            _ => out.push(c),
        }
    }
    Ok(out)
}

fn compile(pattern: &str, flags: &str, what: &str) -> Result<regex::Regex> {
    let p = format!("{}{}", rust_flags(flags)?, translate(pattern)?);
    regex::Regex::new(&p).map_err(|e| Error::Unsupported(format!("{what} regex {pattern:?}: {e}")))
}

/// `createTokenRegex` for both uses: the whole segment, and the token between
/// path separators or dots inside a file path.
#[derive(Clone, Debug)]
pub struct TokenRegex {
    pub segment: regex::Regex,
    pub filename: regex::Regex,
}

impl TokenRegex {
    pub fn new(token: &TokenMatcher) -> Result<TokenRegex> {
        match token {
            TokenMatcher::Literal(s) => {
                let e = escape_regex(s);
                Ok(TokenRegex {
                    segment: compile(&format!("^{e}$"), "", "token")?,
                    filename: compile(&format!("[./]{e}[.]"), "", "token")?,
                })
            }
            TokenMatcher::Regex { source, flags } => Ok(TokenRegex {
                segment: compile(&format!("^(?:{source})$"), flags, "token")?,
                filename: compile(&format!("[./](?:{source})[.]"), flags, "token")?,
            }),
        }
    }
}

/// Both tokens' regexes, built once per run.
#[derive(Clone, Debug)]
pub struct TokenRegexes {
    pub index: TokenRegex,
    pub route: TokenRegex,
}

impl TokenRegexes {
    pub fn new(config: &Config) -> Result<TokenRegexes> {
        Ok(TokenRegexes {
            index: TokenRegex::new(&config.index_token)?,
            route: TokenRegex::new(&config.route_token)?,
        })
    }
}

/// `new RegExp(routeFileIgnorePattern ?? '', 'g')`.
pub fn ignore_pattern(config: &Config) -> Result<Option<regex::Regex>> {
    match &config.route_file_ignore_pattern {
        None => Ok(None),
        Some(p) => compile(p, "", "routeFileIgnorePattern").map(Some),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: &str, flags: &str, name: &str) -> bool {
        compile(pattern, flags, "test").unwrap().is_match(name)
    }

    /// JS without `u`: `\d` and `\w` are ASCII, `[` is a literal in a class.
    #[test]
    fn js_classes_are_ascii() {
        assert!(matches(r"page\d", "", "page1.tsx"));
        assert!(
            !matches(r"page\d", "", "page\u{661}.tsx"),
            "an Arabic digit is no \\d"
        );
        assert!(matches(r"x\w\.", "", "xa.tsx"));
        assert!(
            !matches(r"x\w\.", "", "x\u{e9}.tsx"),
            "a letter outside ASCII is no \\w"
        );
        assert!(matches(r"[\d]x", "", "1x"));
        assert!(!matches(r"[\d]x", "", "\u{661}x"));
        assert!(matches(r"[\w-]+\.tsx$", "", "a-b.tsx"));
        assert!(matches(r"[\D]", "", "\u{661}"));
        assert!(
            matches(r"[[]", "", "a[b"),
            "a bracket is literal inside a JS class"
        );
        assert!(matches(r"\bpage\b", "", "my page.tsx"));
        assert!(
            matches(r"a\sb", "", "a\u{feff}b"),
            "JS's \\s has the byte order mark"
        );
        assert!(!matches(r"a\sb", "", "a\u{85}b"), "JS's \\s has no NEL");
        assert!(
            matches(r"caf\u00e9", "i", "CAF\u{c9}"),
            "`i` folds beyond ASCII"
        );
        assert!(matches(r"^(?:page)$", "i", "PAGE"));
        assert!(
            compile(r"^d(?=rop)", "", "test").is_err(),
            "a lookahead is unsupported"
        );
        assert!(compile(r"a\Bb", "", "test").is_err());
    }

    /// `(?i)`, `(?s)` and `(?P<n>` are groups JS rejects (`Invalid group`),
    /// so the package's config parsing fails on them; the crate would read
    /// the first two as inline flags and the third as a named group.
    #[test]
    fn groups_js_rejects_are_refused() {
        assert!(compile(r"(?i)\.test\.", "", "test").is_err());
        assert!(compile(r"a(?s)b", "", "test").is_err());
        assert!(compile(r"(?P<n>a)", "", "test").is_err());
        assert!(compile(r"(?", "", "test").is_err());
        assert!(matches(r"(?<n>pa)ge", "", "page.tsx"));
        assert!(matches(r"(?:pa|ba)ge", "", "page.tsx"));
        assert!(
            matches(r"[(?]x", "", "a?x.tsx"),
            "`(?` in a class is literal"
        );
    }

    /// JS without `u` reads `\p{L}` as the letters `p{L}`, a brace that
    /// opens no quantifier as a literal, `[^]` as any character and `[]` as
    /// a class matching nothing; the crate reads each differently.
    #[test]
    fn js_identity_escapes_and_bare_braces_and_empty_classes() {
        assert!(matches(r"\p{L}", "", "p{L}"));
        assert!(!matches(r"\p{L}", "", "\u{e9}"));
        assert!(matches(r"\pL", "", "pL"));
        assert!(
            matches(r"x\Ay", "", "xAy"),
            "`\\A` is the letter, no anchor"
        );
        assert!(matches(r"a{2}", "", "aa"));
        assert!(matches(r"a{1,}b{0,1}", "", "aab"));
        assert!(matches(r"a{,2}", "", "a{,2}"));
        assert!(matches(r"x}", "", "x}"));
        assert!(matches(r"[{]", "", "{"));
        assert!(matches(r"[^]x", "", "\nx"));
        assert!(!matches(r"[^]x", "", "x"));
        assert!(compile(r"[]x]", "", "test").is_err());
    }

    #[test]
    fn disable_logging_is_read() {
        let mut m = Map::new();
        assert!(!Config::from_merged(&m, "/app").unwrap().disable_logging);
        m.insert("disableLogging".into(), Value::Bool(true));
        assert!(Config::from_merged(&m, "/app").unwrap().disable_logging);
    }
}
