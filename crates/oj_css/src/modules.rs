//! CSS modules: scoping options, `composes`, `localsConvention` and the JS
//! module body, matching postcss-modules as Vite configures it.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use lightningcss::css_modules::{self, CssModuleExport, CssModuleExports, CssModuleReference};
use lightningcss::printer::PrinterOptions;
use lightningcss::stylesheet::ParserFlags;
use regex::Regex;

use crate::compile::{compile_css_parts, modules_config, parse_stylesheet, Mode};
use crate::generic_names::GenericNames;
use crate::path::{normalize, strip_query};
use crate::resolve::CssResolve;
use crate::sass::{compile_sass, is_sass};
use crate::scope::{localize_sheet, Walk};

pub fn is_css_module(url: &str) -> bool {
    let path = url.split('?').next().unwrap_or(url);
    path.rsplit('/')
        .next()
        .is_some_and(|f| f.contains(".module."))
}

/// The JS module for a class map, as Vite's css-post writes it:
/// `dataToEsm(map, { namedExports: true, preferConst: true })` of
/// @rollup/pluginutils (Vite's copy), text for text. Every legal identifier
/// is a `const` named export and the default map names it (`dialog: dialog`,
/// so a minifier keeps the one string); a key that is an identifier name but
/// no legal identifier (a reserved word, a global's name) is exported
/// through an `_arbitraryN` const; the rest are in the default map alone,
/// quoted. The map is tab-indented, one key a line. oj repeated each string
/// in the default map, so a chunk holding a CSS module minified to
/// different text from Vite's (`H={dialog:"…"}` for `H="…",W={dialog:H}`).
pub fn css_modules_esm(exports: &[(String, String)]) -> String {
    let max_underbars = exports
        .iter()
        .map(|(key, _)| key.chars().take_while(|c| *c == '_').count())
        .max()
        .unwrap_or(0);
    let arbitrary_prefix = format!("{}arbitrary", "_".repeat(max_underbars + 1));
    let mut named = String::new();
    let mut rows: Vec<String> = Vec::new();
    let mut arbitrary: Vec<String> = Vec::new();
    for (key, scoped) in exports {
        let value = serde_json::Value::String(scoped.clone());
        if is_legal_identifier(key) {
            rows.push(format!("{key}: {key}"));
            named.push_str(&format!("export const {key} = {value};\n"));
        } else {
            rows.push(format!(
                "{}: {value}",
                serde_json::Value::String(key.clone())
            ));
            if key != "default" && is_identifier_name(key) {
                let var = format!("{arbitrary_prefix}{}", arbitrary.len());
                named.push_str(&format!("const {var} = {value};\n"));
                arbitrary.push(format!("{var} as {key}"));
            }
        }
    }
    let mut out = named;
    if !arbitrary.is_empty() {
        out.push_str(&format!("export {{\n\t{}\n}};\n", arbitrary.join(",\n\t")));
    }
    out.push_str(&format!(
        "export default {{\n\t{}\n}};\n",
        rows.join(",\n\t")
    ));
    out
}

/// Reserved words and global builtins @rollup/pluginutils' makeLegalIdentifier
/// rejects.
#[rustfmt::skip]
static FORBIDDEN: LazyLock<HashSet<&str>> = LazyLock::new(|| HashSet::from([
    "break", "case", "class", "catch", "const", "continue", "debugger", "default", "delete",
    "do", "else", "export", "extends", "finally", "for", "function", "if", "import", "in",
    "instanceof", "let", "new", "return", "super", "switch", "this", "throw", "try",
    "typeof", "var", "void", "while", "with", "yield", "enum", "await", "implements",
    "package", "protected", "static", "interface", "private", "public", "arguments",
    "Infinity", "NaN", "undefined", "null", "true", "false", "eval", "uneval", "isFinite",
    "isNaN", "parseFloat", "parseInt", "decodeURI", "decodeURIComponent", "encodeURI",
    "encodeURIComponent", "escape", "unescape", "Object", "Function", "Boolean", "Symbol",
    "Error", "EvalError", "InternalError", "RangeError", "ReferenceError", "SyntaxError",
    "TypeError", "URIError", "Number", "Math", "Date", "String", "RegExp", "Array",
    "Int8Array", "Uint8Array", "Uint8ClampedArray", "Int16Array", "Uint16Array",
    "Int32Array", "Uint32Array", "Float32Array", "Float64Array", "Map", "Set", "WeakMap",
    "WeakSet", "SIMD", "ArrayBuffer", "DataView", "JSON", "Promise", "Generator",
    "GeneratorFunction", "Reflect", "Proxy", "Intl",
]));

/// `key === makeLegalIdentifier(key)`.
fn is_legal_identifier(name: &str) -> bool {
    let ident_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    name.chars().next().is_some_and(|c| !c.is_ascii_digit())
        && name.chars().all(ident_char)
        && !FORBIDDEN.contains(name)
}

/// dataToEsm's `identifierNameRE`: an IdentifierName (`/^[$_\p{ID_Start}]
/// [$‌‍\p{ID_Continue}]*$/u`), reserved words included.
fn is_identifier_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c == '$' || c == '_' || c.is_alphabetic())
        && chars.all(|c| {
            c == '$' || c == '_' || c == '\u{200c}' || c == '\u{200d}' || c.is_alphanumeric()
        })
}

/// Whether a `.module.css` file is scoped: not `scopeBehaviour: "global"` and
/// not matched by `globalModulePaths`.
pub(crate) fn module_is_scoped(url: &str, resolve: &CssResolve<'_>) -> bool {
    let modules = resolve.modules;
    if modules.global_scope {
        return false;
    }
    if modules.global_module_paths.is_empty() {
        return true;
    }
    let path = strip_query(url);
    let abs = module_file_path(url, resolve).map(|p| p.to_string_lossy().into_owned());
    !modules.global_module_paths.iter().any(|src| {
        compiled(src)
            .is_some_and(|re| re.is_match(path) || abs.as_deref().is_some_and(|a| re.is_match(a)))
    })
}

/// `globalModulePaths` sources compiled once per process (None: invalid).
fn compiled(src: &str) -> Option<Regex> {
    static CACHE: LazyLock<Mutex<HashMap<String, Option<Regex>>>> = LazyLock::new(Default::default);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .entry(src.to_string())
        .or_insert_with(|| Regex::new(src).ok())
        .clone()
}

/// What lightningcss appends to each scoped local, until
/// [`ScopedNames::rename`] gives it the name Vite would.
const DEFAULT_NAME_MARK: &str = "__oj_scoped__";

/// The lightningcss pattern for a module's locals: each one marked, to be
/// named by [`ScopedNames`].
pub(crate) fn scoped_name_pattern() -> css_modules::Pattern {
    css_modules::Pattern::parse(&format!("[local]{DEFAULT_NAME_MARK}")).expect("static pattern")
}

/// The names Vite gives a CSS module's locals: postcss-modules'
/// generateScopedNameDefault, or generic-names for a string
/// `generateScopedName` ([`GenericNames`]).
pub(crate) enum ScopedNames<'a> {
    /// `_${name}_${hash}_${line}`, the hash being string-hash over
    /// `hashPrefix + css` in base 36 (5 characters), the line that of the
    /// first `.${name}` in `css`, or the sheet's line count when there is
    /// none ([`Self::sheet_name`]). `css` is what Vite hands PostCSS: the
    /// sheet after the "pre" plugins and the preprocessor, before `@import`s
    /// inline.
    Default {
        css: &'a str,
        hash: String,
        /// The byte offset of every `\r` and `\n` in `css`, ascending: a
        /// name's line is the count before its first occurrence.
        breaks: Vec<usize>,
    },
    Pattern(GenericNames),
}

impl<'a> ScopedNames<'a> {
    /// `url` names the module (root-relative or absolute); `css` is the sheet
    /// the default names hash.
    pub(crate) fn new(css: &'a str, url: &str, resolve: &CssResolve<'_>) -> Self {
        let modules = resolve.modules;
        let hash_prefix = modules.hash_prefix.as_deref();
        match modules
            .generate_scoped_name
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            Some(pattern) => {
                let root = resolve.root.unwrap_or(Path::new("/"));
                let context = modules.context.as_deref().unwrap_or(root);
                let path = strip_query(url);
                // A dev url outside the root names the file after `/@fs`.
                let file = match path.strip_prefix("/@fs") {
                    Some(abs) if abs.starts_with('/') => PathBuf::from(abs),
                    _ => match Path::new(path) {
                        p if p.is_absolute() && p.is_file() => p.to_path_buf(),
                        _ => root.join(path.trim_start_matches('/')),
                    },
                };
                Self::Pattern(GenericNames::new(pattern, &file, context, hash_prefix))
            }
            None => {
                let digest = string_hash(hash_prefix.unwrap_or(""), css);
                let mut hash = base36(digest);
                hash.truncate(5);
                let breaks = css
                    .bytes()
                    .enumerate()
                    .filter_map(|(i, b)| matches!(b, b'\r' | b'\n').then_some(i))
                    .collect();
                Self::Default { css, hash, breaks }
            }
        }
    }

    /// The name a local spelled `raw` in the sheet takes there:
    /// postcss-modules-scope hands generateScopedName the selector's raw
    /// text (selector-parser's `raws.value`), escapes included, so the
    /// default name is `_` + the raw spelling + hash and line, and a
    /// pattern's `[local]` and `[hash]` take the escaped text (`\31 0`
    /// becomes `-31-0` once generic-names sanitizes it).
    pub(crate) fn sheet_name(&self, raw: &str) -> String {
        match self {
            Self::Default { css, hash, breaks } => {
                // `css.slice(0, i).split(/[\r\n]/).length` for the first
                // `.${raw}` (`indexOf`; postcss-modules 9.1, where 9.0's
                // `substr` took nothing for i = -1): a missing name (a
                // `:local` keyframes name, a class an `@value` renamed)
                // slices off the sheet's last code unit and counts the rest,
                // so it takes the sheet's line count, one less when the sheet
                // ends on a break; `\r\n` counts twice.
                let upto = css
                    .match_indices('.')
                    .find(|(i, _)| css[i + 1..].starts_with(raw))
                    .map_or(css.len().saturating_sub(1), |(i, _)| i);
                let line = breaks.partition_point(|&at| at < upto) + 1;
                format!("_{raw}_{hash}_{line}")
            }
            Self::Pattern(names) => names.name(raw),
        }
    }

    /// The class map's value for `local` (the name as lightningcss exports
    /// it, unescaped): scope's generateExportEntry unescapes the scoped
    /// name of the raw spelling.
    pub(crate) fn name(&self, local: &str) -> String {
        css_unescape(&self.sheet_name(&css_escape_ident(local))).into_owned()
    }

    /// A class map value (scoped names, space-separated) with its marked
    /// locals renamed.
    pub(crate) fn rename_value(&self, value: &str) -> String {
        value
            .split(' ')
            .map(|part| match part.strip_suffix(DEFAULT_NAME_MARK) {
                Some(local) => self.name(local),
                None => part.to_string(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// A JS object's key order, which the class map takes at every step Vite
/// builds it through one (scope's `exports`, postcss-modules' tokens,
/// `dataToEsm`): the integer-like keys (`"0"`, `"10"`: an array index as
/// written) first in numeric order, then the rest as inserted.
pub(crate) fn js_key_order(pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    fn array_index(key: &str) -> Option<u32> {
        if key != "0" && (key.starts_with('0') || key.is_empty()) {
            return None;
        }
        if !key.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        key.parse::<u32>().ok().filter(|n| *n < u32::MAX)
    }
    let (mut indexed, rest): (Vec<_>, Vec<_>) = pairs
        .into_iter()
        .partition(|(key, _)| array_index(key).is_some());
    indexed.sort_by_key(|(key, _)| array_index(key));
    indexed.extend(rest);
    indexed
}

/// string-hash 1.1.3 of `prefix + s`: djb2 over UTF-16 code units from the
/// end, `hash * 33 ^ c` wrapping to 32 bits as JS's `^` does, read as
/// unsigned.
pub(crate) fn string_hash(prefix: &str, s: &str) -> u32 {
    let mut hash: i32 = 5381;
    let mut units = [0u16; 2];
    for c in s.chars().rev().chain(prefix.chars().rev()) {
        for &unit in c.encode_utf16(&mut units).iter().rev() {
            hash = hash.wrapping_mul(33) ^ i32::from(unit);
        }
    }
    hash as u32
}

/// `n.toString(36)`.
fn base36(mut n: u32) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    loop {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).expect("ascii digits")
}

/// A CSS identifier's escapes undone: `\XX ` hex code points and `\c`.
pub(crate) fn css_unescape(token: &str) -> Cow<'_, str> {
    if !token.contains('\\') {
        return Cow::Borrowed(token);
    }
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 && chars.peek().is_some_and(char::is_ascii_hexdigit) {
            hex.push(chars.next().unwrap());
        }
        if hex.is_empty() {
            if let Some(next) = chars.next() {
                out.push(next);
            }
            continue;
        }
        if chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
            chars.next();
        }
        out.extend(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32));
    }
    Cow::Owned(out)
}

/// `name` as cssparser serializes an identifier, which is how lightningcss
/// prints a class and how a selector spells an escaped one: a leading digit
/// (or one after a leading `-`) and a control character as a hex escape
/// with its closing space, another character outside the name set
/// backslashed.
pub(crate) fn css_escape_ident(name: &str) -> Cow<'_, str> {
    let in_name_set = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii();
    let body = match name.strip_prefix("--") {
        Some(_) => "",
        None => name.strip_prefix('-').unwrap_or(name),
    };
    if name != "-"
        && !body.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(in_name_set)
    {
        return Cow::Borrowed(name);
    }
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    if let Some(after) = name.strip_prefix("--") {
        out.push_str("--");
        rest = after;
    } else if name == "-" {
        return Cow::Borrowed("\\-");
    } else {
        if let Some(after) = rest.strip_prefix('-') {
            out.push('-');
            rest = after;
        }
        if let Some(digit) = rest.chars().next().filter(char::is_ascii_digit) {
            out.push_str(&format!("\\{:x} ", digit as u32));
            rest = &rest[1..];
        }
    }
    for c in rest.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() {
            out.push(c);
        } else if c == '\0' {
            out.push('\u{FFFD}');
        } else if c.is_ascii_control() {
            out.push_str(&format!("\\{:x} ", c as u32));
        } else {
            out.push('\\');
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// The file a compile `url` names on disk: an absolute path as-is, else
/// root-relative.
fn module_file_path(url: &str, resolve: &CssResolve<'_>) -> Option<PathBuf> {
    let path = strip_query(url);
    let p = Path::new(path);
    if p.is_absolute() && p.is_file() {
        return Some(p.to_path_buf());
    }
    let joined = resolve.root?.join(path.trim_start_matches('/'));
    joined.is_file().then_some(joined)
}

/// lodash.camelcase 4.3.0: `words(deburr(s).replace(/['’]/g, ''))`, the
/// first word lowercased and the rest capitalized (`upperFirst` of the
/// lowercased word).
fn camel_case(s: &str) -> String {
    let deburred: String = deburr(s)
        .chars()
        .filter(|c| !matches!(c, '\'' | '’'))
        .collect();
    let mut out = String::new();
    for (i, word) in lodash_words(&deburred).iter().enumerate() {
        let lower = word.to_lowercase();
        if i == 0 {
            out.push_str(&lower);
            continue;
        }
        let mut chars = lower.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
        }
        out.push_str(chars.as_str());
    }
    out
}

/// lodash `deburr`: Latin-1 Supplement and Latin Extended-A letters to
/// basic Latin, combining marks removed.
fn deburr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match deburr_letter(c) {
            Some(plain) => out.push_str(plain),
            None if matches!(c, '\u{300}'..='\u{36f}' | '\u{fe20}'..='\u{fe23}' | '\u{20d0}'..='\u{20f0}') =>
                {}
            None => out.push(c),
        }
    }
    out
}

/// lodash's `deburredLetters` table.
fn deburr_letter(c: char) -> Option<&'static str> {
    Some(match c {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ā' | 'Ă' | 'Ą' => "A",
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => "a",
        'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => "C",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'Ð' | 'Ď' | 'Đ' => "D",
        'ð' | 'ď' | 'đ' => "d",
        'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' => "E",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'Ĝ' | 'Ğ' | 'Ġ' | 'Ģ' => "G",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'Ĥ' | 'Ħ' => "H",
        'ĥ' | 'ħ' => "h",
        'Ì' | 'Í' | 'Î' | 'Ï' | 'Ĩ' | 'Ī' | 'Ĭ' | 'Į' | 'İ' => "I",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'Ĵ' => "J",
        'ĵ' => "j",
        'Ķ' => "K",
        'ķ' | 'ĸ' => "k",
        'Ĺ' | 'Ļ' | 'Ľ' | 'Ŀ' | 'Ł' => "L",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'Ñ' | 'Ń' | 'Ņ' | 'Ň' | 'Ŋ' => "N",
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ŋ' => "n",
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'Ō' | 'Ŏ' | 'Ő' => "O",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'Ŕ' | 'Ŗ' | 'Ř' => "R",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'Ś' | 'Ŝ' | 'Ş' | 'Š' => "S",
        'ś' | 'ŝ' | 'ş' | 'š' => "s",
        'Ţ' | 'Ť' | 'Ŧ' => "T",
        'ţ' | 'ť' | 'ŧ' => "t",
        'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ũ' | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => "U",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'Ŵ' => "W",
        'ŵ' => "w",
        'Ý' | 'Ŷ' | 'Ÿ' => "Y",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'Ź' | 'Ż' | 'Ž' => "Z",
        'ź' | 'ż' | 'ž' => "z",
        'Æ' => "Ae",
        'æ' => "ae",
        'Þ' => "Th",
        'þ' => "th",
        'ß' | 'ſ' => "ss",
        'Ĳ' => "IJ",
        'ĳ' => "ij",
        'Œ' => "Oe",
        'œ' => "oe",
        'ŉ' => "'n",
        _ => return None,
    })
}

/// lodash `words`: `asciiWords` (runs of ASCII alphanumerics and non-ASCII
/// characters) unless the string has a case change, a letter next to a
/// digit or a character outside `[a-zA-Z0-9 ]`, then `unicodeWords`.
fn lodash_words(s: &str) -> Vec<String> {
    let bytes = s.as_bytes();
    let has_unicode_word = bytes.windows(2).any(|w| {
        (w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
            || (w[0].is_ascii_digit() && w[1].is_ascii_alphabetic())
            || (w[0].is_ascii_alphabetic() && w[1].is_ascii_digit())
    }) || bytes.windows(3).any(|w| {
        w[0].is_ascii_uppercase() && w[1].is_ascii_uppercase() && w[2].is_ascii_lowercase()
    }) || s.chars().any(|c| !(c.is_ascii_alphanumeric() || c == ' '));
    if !has_unicode_word {
        return s
            .split(|c: char| c.is_ascii() && !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect();
    }
    unicode_words(s)
}

/// lodash's `reUnicodeWord`, alternative by alternative at each position:
/// an optional upper then lowers before a break, an upper or the end; a
/// run of uppers (and other letters) before a break, the end or an upper
/// followed by a lower; an optional upper then lowers; uppers; digits; an
/// emoji (here any astral character). The contractions the pattern allows
/// never occur: the apostrophes are gone before `words` runs.
fn unicode_words(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let is_upper = |c: char| matches!(c, 'A'..='Z' | '\u{c0}'..='\u{d6}' | '\u{d8}'..='\u{de}');
    let is_lower = |c: char| matches!(c, 'a'..='z' | '\u{df}'..='\u{f6}' | '\u{f8}'..='\u{ff}');
    let is_digit = |c: char| c.is_ascii_digit();
    let is_break = |c: char| {
        matches!(c, '\u{ac}' | '\u{b1}' | '\u{d7}' | '\u{f7}')
            || matches!(c, '\0'..='\u{2f}' | '\u{3a}'..='\u{40}' | '\u{5b}'..='\u{60}' | '\u{7b}'..='\u{bf}')
            || matches!(c, '\u{2000}'..='\u{206f}')
            || matches!(
                c,
                '\u{1680}' | '\u{180e}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
            )
    };
    let is_dingbat = |c: char| matches!(c, '\u{2700}'..='\u{27bf}');
    let is_astral = |c: char| c as u32 > 0xffff;
    let is_misc = |c: char| {
        !(is_astral(c) || is_break(c) || is_digit(c) || is_dingbat(c) || is_lower(c) || is_upper(c))
    };
    let is_lower_misc = |c: char| is_lower(c) || is_misc(c);
    let is_upper_misc = |c: char| is_upper(c) || is_misc(c);
    let run = |from: usize, pred: &dyn Fn(char) -> bool| -> usize {
        chars[from..].iter().take_while(|c| pred(**c)).count()
    };
    let mut words = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let mut end = None;
        // rsUpper? rsLower+ (?= rsBreak | rsUpper | $)
        {
            let start = i + usize::from(is_upper(c));
            let n = run(start, &is_lower);
            if n > 0
                && chars
                    .get(start + n)
                    .is_none_or(|&next| is_break(next) || is_upper(next))
            {
                end = Some(start + n);
            }
        }
        // rsUpperMisc+ (?= rsBreak | rsUpper rsLowerMisc | $), backtracking
        if end.is_none() {
            let n = run(i, &is_upper_misc);
            end = (1..=n)
                .rev()
                .find(|&k| {
                    let at = i + k;
                    match chars.get(at) {
                        None => true,
                        Some(&next) => {
                            is_break(next)
                                || (is_upper(next)
                                    && chars.get(at + 1).is_some_and(|&c2| is_lower_misc(c2)))
                        }
                    }
                })
                .map(|k| i + k);
        }
        // rsUpper? rsLowerMisc+
        if end.is_none() {
            let start = i + usize::from(is_upper(c));
            let n = run(start, &is_lower_misc);
            if n > 0 {
                end = Some(start + n);
            }
        }
        // rsUpper+
        if end.is_none() {
            let n = run(i, &is_upper);
            if n > 0 {
                end = Some(i + n);
            }
        }
        // rsDigits
        if end.is_none() {
            let n = run(i, &is_digit);
            if n > 0 {
                end = Some(i + n);
            }
        }
        // rsEmoji
        if end.is_none() && (is_dingbat(c) || is_astral(c)) {
            end = Some(i + 1);
        }
        match end {
            Some(end) => {
                words.push(chars[i..end].iter().collect());
                i = end;
            }
            None => i += 1,
        }
    }
    words
}

/// postcss-modules' `dashesCamelCase`: `string.replace(/-+(\w)/g, (_, c)
/// => c.toUpperCase())`, `\w` being ASCII: `a--b` is `aB`, `foo-` and
/// `a-é` stay.
fn dashes_camel_case(s: &str) -> String {
    static DASHES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-+([A-Za-z0-9_])").unwrap());
    DASHES
        .replace_all(s, |caps: &regex::Captures<'_>| caps[1].to_ascii_uppercase())
        .into_owned()
}

/// `localsConvention` on an export map, as postcss-modules'
/// makeLocalsConventionReducer assigns the keys: per entry, in the map's
/// order, the original key (not for the `*Only` forms) then the converted
/// one; `all` adds both conversions. A key assigned again keeps its place
/// and takes the new value, as a JS object's does.
fn apply_locals_convention(
    pairs: Vec<(String, String)>,
    convention: Option<&str>,
) -> Vec<(String, String)> {
    type Convert = fn(&str) -> String;
    let (converters, keep): (&[Convert], bool) = match convention {
        Some("all") => (&[camel_case, dashes_camel_case], true),
        Some("camelCase") => (&[camel_case], true),
        Some("camelCaseOnly") => (&[camel_case], false),
        Some("dashes") => (&[dashes_camel_case], true),
        Some("dashesOnly") => (&[dashes_camel_case], false),
        _ => return pairs,
    };
    let mut out: Vec<(String, String)> = Vec::with_capacity(pairs.len());
    let mut assign = |key: String, value: &str| match out.iter_mut().find(|(k, _)| *k == key) {
        Some((_, v)) => *v = value.to_string(),
        None => out.push((key, value.to_string())),
    };
    for (name, value) in &pairs {
        if keep {
            assign(name.clone(), value);
        }
        for convert in converters {
            assign(convert(name), value);
        }
    }
    out
}

/// What postcss-modules-values and -local-by-default do to a module's
/// source ahead of the scoping, done here before lightningcss parses it
/// (which drops an `@value` rule, and a `@keyframes :global(x)` block on
/// the `:`): the `@value` definitions and imports collected and removed,
/// each name substituted for its value, whole words in every declaration
/// value, selector and at-rule prelude (icss-utils' replaceSymbols), and a
/// `@keyframes :global(x)` / `:local(x)` prelude unwrapped.
pub(crate) struct PreparedModule<'a> {
    pub css: Cow<'a, str>,
    /// `@keyframes :global(name)` names: left as written and not exported.
    /// An `animation: name` reference is still scoped and exported, as
    /// local-by-default wraps every reference that is not an alias.
    pub globals: HashSet<String>,
    /// The `@value` definitions in order, substituted, imports included:
    /// postcss-modules-values exports them ahead of the classes.
    pub values: Vec<(String, String)>,
    /// The files `@value … from "spec"` named, compiled: the loader writes
    /// their sheets before the module's own, after the `composes` files'.
    pub value_deps: Vec<(String, Option<ComposedModule>)>,
}

impl<'a> PreparedModule<'a> {
    /// A plain sheet, or a module in global mode: nothing to do.
    pub(crate) fn unchanged(css: &'a str) -> Self {
        PreparedModule {
            css: Cow::Borrowed(css),
            globals: HashSet::new(),
            values: Vec::new(),
            value_deps: Vec::new(),
        }
    }
}

pub(crate) fn prepare_module<'a>(
    source: &'a str,
    url: &str,
    resolve: &CssResolve<'_>,
    depth: u8,
    mode: Mode,
) -> PreparedModule<'a> {
    let mut prepared = PreparedModule::unchanged(source);
    if source.contains("@value") {
        prepared.css = Cow::Owned(collect_values(
            source,
            url,
            resolve,
            depth,
            mode,
            &mut prepared,
        ));
    }
    if prepared.css.contains("keyframes") {
        let css = unwrap_keyframes_scope(&prepared.css, &mut prepared.globals);
        prepared.css = Cow::Owned(css);
    }
    prepared
}

/// local-by-default on a `@keyframes` prelude: `:global(x)` becomes `x`,
/// left global; `:local(x)` becomes `x`, scoped as a bare name is.
fn unwrap_keyframes_scope(css: &str, globals: &mut HashSet<String>) -> String {
    static KEYFRAMES_SCOPE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(@(?:-[a-z]+-)?keyframes)\s+:(global|local)\s*\(([^{)]+)\)(\s*)\{")
            .unwrap()
    });
    KEYFRAMES_SCOPE
        .replace_all(css, |caps: &regex::Captures<'_>| {
            let name = caps[3].trim();
            if caps[2].eq_ignore_ascii_case("global") {
                globals.insert(name.to_string());
            }
            // postcss keeps the at-rule's `afterName` and `between` raws.
            format!("{} {name}{}{{", &caps[1], &caps[4])
        })
        .into_owned()
}

/// postcss-modules-values: every `@value` rule removed; `name: value`
/// defines (the value with the earlier names substituted), `a, b as c from
/// "spec"` imports the file's exports (a `from` naming a defined value
/// takes the value); then, with any definition, every name is substituted
/// through the sheet. The exports are the definitions, in order.
fn collect_values(
    source: &str,
    url: &str,
    resolve: &CssResolve<'_>,
    depth: u8,
    mode: Mode,
    prepared: &mut PreparedModule<'_>,
) -> String {
    static VALUE_IMPORT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^(.+?|\([\s\S]+?\))\s+from\s+("[^"]*"|'[^']*'|[A-Za-z0-9_-]+)$"#).unwrap()
    });
    static VALUE_DEFINITION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:\s+|^)([A-Za-z0-9_-]+):?(.*?)$").unwrap());
    static VALUE_ALIAS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([A-Za-z0-9_-]+)(?:\s+as\s+([A-Za-z0-9_-]+))?").unwrap());
    static PARENS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\(\s*([\s\S]+)\s*\)$").unwrap());
    static COMMA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*,\s*").unwrap());
    static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/\*.*?\*/").unwrap());

    let mut defs: Vec<(String, String)> = Vec::new();
    let mut imports = 0;
    let define = |defs: &mut Vec<(String, String)>, key: &str, value: String| match defs
        .iter_mut()
        .find(|(k, _)| k == key)
    {
        Some((_, v)) => *v = value,
        None => defs.push((key.to_string(), value)),
    };
    let stripped = rewrite_parts(source, &mut |name, params| {
        if !name.eq_ignore_ascii_case("@value") {
            return false;
        }
        let params = params.trim();
        if let Some(m) = VALUE_IMPORT.captures(params) {
            let mut path = m[2].to_string();
            if let Some((_, value)) = defs.iter().find(|(k, _)| *k == path) {
                path = value.clone();
            }
            let spec = path.trim_matches(|c| c == '"' || c == '\'').to_string();
            let at = match prepared.value_deps.iter().position(|(s, _)| *s == spec) {
                Some(at) => at,
                None => {
                    let module = dependency_exports(&spec, url, resolve, depth, mode);
                    prepared.value_deps.push((spec.clone(), module));
                    prepared.value_deps.len() - 1
                }
            };
            let aliases = PARENS.replace(&m[1], "$1");
            for alias in COMMA.split(&aliases) {
                let Some(a) = VALUE_ALIAS.captures(alias) else {
                    oj_env::log_warn!("css", "module {url}: @value import \"{alias}\" is invalid");
                    continue;
                };
                let theirs = &a[1];
                let mine = a.get(2).map_or(theirs, |m| m.as_str());
                let value = prepared.value_deps[at]
                    .1
                    .as_ref()
                    .and_then(|module| module.exports.get(theirs).cloned());
                let value = value.unwrap_or_else(|| {
                    oj_env::log_error!(
                        "css",
                        "module {url}: cannot resolve `@value {theirs} from {path}`"
                    );
                    let placeholder =
                        mine.replace(|c: char| !(c.is_ascii_alphanumeric() || c == '_'), "_");
                    format!("i__const_{placeholder}_{imports}")
                });
                imports += 1;
                define(&mut defs, mine, value);
            }
            return true;
        }
        let Some(m) = VALUE_DEFINITION.captures(params) else {
            return true;
        };
        let (key, value) = (&m[1], &m[2]);
        let normalized = COMMENT.replace_all(value, "");
        if normalized.is_empty() {
            oj_env::log_error!("css", "module {url}: invalid value definition: {params}");
            return true;
        }
        let value = if normalized.trim().is_empty() {
            value
        } else {
            value.trim()
        };
        let value = replace_value_symbols(value, &defs);
        define(&mut defs, key, value);
        true
    });
    prepared.values = defs;
    if prepared.values.is_empty() {
        return stripped;
    }
    let defs = &prepared.values;
    rewrite_parts_mapped(&stripped, &|text| replace_value_symbols(text, defs))
}

/// icss-utils' replaceValueSymbols: each `[$]?[\w-]+` token (`\w` ASCII)
/// that names a definition is replaced, once, left to right. A comment is
/// left alone (postcss keeps it out of a value).
fn replace_value_symbols(text: &str, defs: &[(String, String)]) -> String {
    let bytes = text.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if text[i..].starts_with("/*") {
            let end = text[i + 2..]
                .find("*/")
                .map_or(bytes.len(), |e| i + 2 + e + 2);
            out.push_str(&text[i..end]);
            i = end;
            continue;
        }
        if bytes[i] == b'$' || is_word(bytes[i]) {
            let start = i;
            i += usize::from(bytes[i] == b'$');
            while i < bytes.len() && is_word(bytes[i]) {
                i += 1;
            }
            let token = &text[start..i];
            match defs.iter().find(|(k, _)| k == token) {
                Some((_, value)) if token != "$" => out.push_str(value),
                _ => out.push_str(token),
            }
            continue;
        }
        let c = text[i..].chars().next().expect("char at a byte boundary");
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// A stylesheet's statements at every depth, as postcss reads them, for a
/// text rewrite that leaves comments and property names alone.
pub(crate) enum Part<'a> {
    /// Whitespace and comments between statements.
    Gap(&'a str),
    /// `@name` and its params (the text through the block's `{` or the
    /// `;`, exclusive); `open` when a block follows.
    AtRule {
        name: &'a str,
        params: &'a str,
        open: bool,
    },
    /// A rule's selector; its block follows.
    Rule(&'a str),
    /// `prop: value` (the value from after the colon); `prop` alone when
    /// there is no colon.
    Decl {
        prop: &'a str,
        value: Option<&'a str>,
    },
    Semi,
    Close,
}

pub(crate) fn parts(css: &str) -> Vec<Part<'_>> {
    let bytes = css.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        loop {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if css[i..].starts_with("/*") {
                i = css[i + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |e| i + 2 + e + 2);
            } else {
                break;
            }
        }
        if i > start {
            out.push(Part::Gap(&css[start..i]));
        }
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'}' => {
                out.push(Part::Close);
                i += 1;
                continue;
            }
            b';' => {
                out.push(Part::Semi);
                i += 1;
                continue;
            }
            _ => {}
        }
        let (end, terminator) = statement_terminator(css, i);
        let text = &css[i..end];
        let open = terminator == Some(b'{');
        if let Some(name) = text.strip_prefix('@') {
            let name_len = 1 + name
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(name.len());
            out.push(Part::AtRule {
                name: &text[..name_len],
                params: &text[name_len..],
                open,
            });
        } else if open {
            out.push(Part::Rule(text));
        } else {
            out.push(match text.find(':') {
                Some(colon) => Part::Decl {
                    prop: &text[..colon],
                    value: Some(&text[colon + 1..]),
                },
                None => Part::Decl {
                    prop: text,
                    value: None,
                },
            });
        }
        i = end + usize::from(open);
    }
    out
}

/// Where the statement starting at `from` ends: the byte of its `;`, `{`
/// or (not its own) `}` outside strings, parentheses and comments, or the
/// end of `css`.
fn statement_terminator(css: &str, from: usize) -> (usize, Option<u8>) {
    let bytes = css.as_bytes();
    let mut i = from;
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
                    i = css[i + 2..]
                        .find("*/")
                        .map_or(bytes.len(), |e| i + 2 + e + 2);
                    continue;
                }
                b'(' => parens += 1,
                b')' => parens = parens.saturating_sub(1),
                b';' | b'{' | b'}' if parens == 0 => return (i, Some(b)),
                _ => {}
            },
        }
        i += 1;
    }
    (bytes.len(), None)
}

/// `css` with each blockless at-rule `drop(name, params)` says to removed
/// (its `;` with it), the rest as written.
fn rewrite_parts(css: &str, drop: &mut dyn FnMut(&str, &str) -> bool) -> String {
    let mut out = String::with_capacity(css.len());
    let mut skip_semi = false;
    for part in parts(css) {
        match part {
            Part::AtRule {
                name,
                params,
                open: false,
            } if drop(name, params) => {
                skip_semi = true;
                continue;
            }
            Part::Semi if skip_semi => {}
            other => write_part(&mut out, &other, &|s| s.to_string()),
        }
        skip_semi = false;
    }
    out
}

/// `css` with every at-rule prelude, selector and declaration value passed
/// through `map`.
fn rewrite_parts_mapped(css: &str, map: &dyn Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(css.len());
    for part in parts(css) {
        write_part(&mut out, &part, map);
    }
    out
}

fn write_part(out: &mut String, part: &Part<'_>, map: &dyn Fn(&str) -> String) {
    match part {
        Part::Gap(s) => out.push_str(s),
        Part::AtRule { name, params, open } => {
            out.push_str(name);
            out.push_str(&map(params));
            if *open {
                out.push('{');
            }
        }
        Part::Rule(selector) => {
            out.push_str(&map(selector));
            out.push('{');
        }
        Part::Decl { prop, value } => {
            out.push_str(prop);
            if let Some(value) = value {
                out.push(':');
                out.push_str(&map(value));
            }
        }
        Part::Semi => out.push(';'),
        Part::Close => out.push('}'),
    }
}

/// A sheet postcss-modules' loader writes before a module's own: a file a
/// `composes: … from` names, compiled, by its resolved path.
pub(crate) type ComposedSheet = (PathBuf, String);

/// The module's sheet `css` with the composed `sheets` ahead of it, as
/// postcss-modules' `root.prepend(loader.finalSource)` lays them out
/// (postcss's raws dance): the composed text is parsed on its own and its
/// nodes moved over one by one, each taking the whitespace before the one
/// moved before it (`Root.removeChild` hands the first node's `before` to
/// the next), so every composed node gets the first one's, and the text's
/// trailing whitespace goes; the module's first node takes the whitespace
/// before its second node (`Root.normalize` on a prepend), or, alone, the
/// whitespace the stringifier detects: the second composed node's, else a
/// linebreak.
pub(crate) fn with_composed(sheets: &[ComposedSheet], css: &str) -> String {
    if sheets.is_empty() {
        return css.to_string();
    }
    let prefix: String = sheets.iter().map(|(_, css)| css.as_str()).collect();
    let composed = top_level_nodes(&prefix);
    let module = top_level_nodes(css);
    let mut out = String::with_capacity(prefix.len() + css.len() + 2);
    let first_before = composed.first().map_or("", |(before, _)| before);
    for (_, text) in &composed {
        out.push_str(first_before);
        out.push_str(text);
    }
    if module.is_empty() {
        out.push_str(css);
        return out;
    }
    match module.get(1) {
        Some((second, _)) => out.push_str(second),
        None => match composed.get(1) {
            Some((before, _)) => out.push_str(before),
            None => out.push('\n'),
        },
    }
    out.push_str(&css[module[0].0.len()..]);
    out
}

/// A sheet's top-level nodes (comments, statements, blocks) as (the
/// whitespace before, the text), postcss's `raws.before` and node.
fn top_level_nodes(css: &str) -> Vec<(&str, &str)> {
    let mut nodes = Vec::new();
    let mut rest = css;
    loop {
        let trimmed = rest.trim_start();
        if trimmed.is_empty() {
            return nodes;
        }
        let before = &rest[..rest.len() - trimmed.len()];
        let len = crate::imports::node_len(trimmed);
        nodes.push((before, &trimmed[..len]));
        rest = &trimmed[len..];
    }
}

/// A CSS module scoped as postcss-modules scopes it: the sheet (the
/// source with the locals renamed, see [`crate::scope`]), the class map,
/// and the sheets of the files its `composes` name.
pub(crate) struct ScopedModule {
    pub css: String,
    pub exports: Vec<(String, String)>,
    pub composed: Vec<ComposedSheet>,
}

/// postcss-modules on a module `source` (which [`module_is_scoped`] said
/// is scoped): the values pre-pass, the text scoping, and lightningcss's
/// parse of the sheet for the `composes` references the class map
/// resolves. `scope_source` is the sheet the default names hash, when it
/// is not `source` ([`crate::scope_css_module`]).
pub(crate) fn scope_module(
    url: &str,
    source: &str,
    scope_source: Option<&str>,
    resolve: &CssResolve<'_>,
    depth: u8,
    mode: Mode,
) -> Result<ScopedModule, String> {
    let prepared = prepare_module(source, url, resolve, depth, mode);
    let names = ScopedNames::new(scope_source.unwrap_or(source), url, resolve);
    let localized = localize_sheet(
        &prepared.css,
        &prepared.globals,
        &names,
        mode.export_globals,
    );
    // lightningcss's parse serves the class map's `composes` alone (every
    // other value is the local's scoped name, which `module_exports` falls
    // back to), so a sheet without a `composes` / `compose-with` skips it.
    // Its syntax errors are the compile's to find: the pass after this one
    // parses the scoped sheet, or `check_syntax` does where none would.
    let map = if contains_ignore_ascii_case(&prepared.css, "compose") {
        lightning_exports(&localized.lightning, url)?
    } else {
        CssModuleExports::default()
    };
    let (exports, composed) = module_exports(
        map,
        url,
        resolve,
        depth,
        &localized.order,
        &prepared,
        mode,
        &names,
    );
    Ok(ScopedModule {
        css: localized.css,
        exports,
        composed,
    })
}

/// lightningcss's export map of a module's `lightning` sheet
/// ([`crate::scope::Localized`]): each local's composition.
fn lightning_exports(lightning: &str, url: &str) -> Result<CssModuleExports, String> {
    let stylesheet =
        parse_stylesheet(lightning, url, Some(modules_config()), ParserFlags::empty())?;
    let printed = stylesheet
        .to_css(PrinterOptions::default())
        .map_err(|err| format!("css print error in {url}: {err}"))?;
    Ok(printed.exports.unwrap_or_default())
}

/// Whether `hay` holds `needle` (ASCII) in any letter case.
fn contains_ignore_ascii_case(hay: &str, needle: &str) -> bool {
    hay.as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

/// The class map of a module, as postcss-modules exports it: the names in
/// scope's walk `order` (a global one only under `exportGlobals`, a
/// keyframes name after the rules unless referenced), each local the
/// scoped name then every composed class from lightningcss's export `map`
/// (locals transitively, globals as written, `from "./other.css"`
/// compiled from that file); and the sheets of the `from` files, which
/// postcss-modules prepends to the module's own, in the order its loader
/// writes them: each file once, the files a file composes from before it,
/// the module's imports in extract-imports' order.
#[allow(clippy::too_many_arguments)]
pub(crate) fn module_exports(
    map: CssModuleExports,
    url: &str,
    resolve: &CssResolve<'_>,
    depth: u8,
    order: &[Walk],
    prepared: &PreparedModule<'_>,
    mode: Mode,
    names: &ScopedNames<'_>,
) -> (Vec<(String, String)>, Vec<ComposedSheet>) {
    // The rules' locals first, then the keyframes not met yet, as scope's
    // two walks export them.
    let mut walked: Vec<&str> = Vec::new();
    let mut keyframes: Vec<&str> = Vec::new();
    for walk in order {
        match walk {
            Walk::Local(name) => {
                if !walked.contains(&name.as_str()) {
                    walked.push(name);
                }
            }
            Walk::Keyframes(name) => {
                if !keyframes.contains(&name.as_str()) {
                    keyframes.push(name);
                }
            }
            Walk::Global(_) => {}
        }
    }
    let exports: Vec<(&str, &CssModuleExport)> = walked
        .iter()
        .chain(keyframes.iter())
        .filter_map(|name| map.get_key_value(*name))
        .map(|(name, export)| (name.as_str(), export))
        .collect();
    // extract-imports prepends its `:import`s to the values plugin's, so the
    // loader fetches (and writes) the `composes` files first.
    let mut specifiers = import_order(exports.iter().map(|(_, export)| *export));
    let mut deps: HashMap<&str, Option<ComposedModule>> = specifiers
        .iter()
        .map(|spec| (*spec, dependency_exports(spec, url, resolve, depth, mode)))
        .collect();
    for (spec, module) in &prepared.value_deps {
        if !specifiers.contains(&spec.as_str()) {
            specifiers.push(spec);
            deps.insert(spec, module.clone());
        }
    }
    let composer = Composer {
        by_scoped: map.values().map(|e| (e.name.as_str(), e)).collect(),
        deps: &deps,
        url,
    };
    // A local's value: its composition from lightningcss's map, or (a rule
    // lightningcss could not parse) its scoped name alone.
    let local_value = |name: &str| match map.get(name) {
        Some(export) => names.rename_value(&composer.value(export, &mut Vec::new())),
        None => names.name(name),
    };
    // The values plugin prepends its `:export`, so the parser reads the
    // values before the classes; a class named like a value takes the
    // value's place with the class's name, as a JS object assignment does.
    let mut pairs: Vec<(String, String)> = prepared.values.clone();
    let assign = |pairs: &mut Vec<(String, String)>, name: &str, value: String| match pairs
        .iter_mut()
        .find(|(k, _)| k == name)
    {
        Some((_, v)) => *v = value,
        None => pairs.push((name.to_string(), value)),
    };
    for walk in order {
        match walk {
            Walk::Local(name) => assign(&mut pairs, name, local_value(name)),
            Walk::Global(name) if mode.export_globals => {
                assign(&mut pairs, name, name.clone());
            }
            Walk::Global(_) | Walk::Keyframes(_) => {}
        }
    }
    for name in keyframes {
        if !pairs.iter().any(|(k, _)| k == name) {
            assign(&mut pairs, name, local_value(name));
        }
    }
    // FileSystemLoader.finalSource: the traced files sorted children first,
    // each written once.
    let mut sheets: Vec<ComposedSheet> = Vec::new();
    let mut write_once = |path: &Path, css: &str| {
        if !sheets.iter().any(|(p, _)| p == path) {
            sheets.push((path.to_path_buf(), css.to_string()));
        }
    };
    for module in specifiers.iter().filter_map(|spec| deps[spec].as_ref()) {
        for (path, css) in &module.composed {
            write_once(path, css);
        }
        write_once(&module.path, &module.css);
    }
    (
        js_key_order(apply_locals_convention(
            pairs,
            resolve.modules.locals_convention.as_deref(),
        )),
        sheets,
    )
}

/// The `from "spec"` files of a module's `composes`, in the order
/// postcss-modules-extract-imports lists its `:import`s (the order the
/// loader fetches, and so writes, them): a topological sort of the
/// specifiers in the order first named, each after the ones a rule names
/// before it. `exports` stand for the rules, in walk order.
fn import_order<'a>(exports: impl Iterator<Item = &'a CssModuleExport>) -> Vec<&'a str> {
    let mut graph: Vec<(&str, Vec<&str>)> = Vec::new();
    for export in exports {
        let mut siblings: Vec<&str> = Vec::new();
        for reference in &export.composes {
            let CssModuleReference::Dependency { specifier, .. } = reference else {
                continue;
            };
            let spec = specifier.as_str();
            if siblings.contains(&spec) {
                continue;
            }
            match graph.iter_mut().find(|(s, _)| *s == spec) {
                Some((_, after)) => after.extend(siblings.iter().copied()),
                None => graph.push((spec, siblings.clone())),
            }
            siblings.push(spec);
        }
    }
    fn walk<'a>(
        spec: &'a str,
        graph: &[(&'a str, Vec<&'a str>)],
        state: &mut HashMap<&'a str, bool>,
        out: &mut Vec<&'a str>,
    ) {
        // Visited, done or (a cycle) in progress: nothing more to add.
        if state.insert(spec, false).is_some() {
            return;
        }
        if let Some((_, after)) = graph.iter().find(|(s, _)| *s == spec) {
            for dep in after {
                walk(dep, graph, state, out);
            }
        }
        state.insert(spec, true);
        out.push(spec);
    }
    let mut state = HashMap::new();
    let mut out = Vec::new();
    for (spec, _) in &graph {
        walk(spec, &graph, &mut state, &mut out);
    }
    out
}

/// A `composes: … from "spec"` file as compiled.
#[derive(Clone)]
pub(crate) struct ComposedModule {
    exports: HashMap<String, String>,
    /// The file, resolved: the loader writes each file once.
    path: PathBuf,
    /// Its own scoped sheet.
    css: String,
    /// The sheets of the files it composes from, in their written order.
    composed: Vec<ComposedSheet>,
}

struct Composer<'a> {
    by_scoped: HashMap<&'a str, &'a CssModuleExport>,
    /// The `from "..."` files by specifier, compiled.
    deps: &'a HashMap<&'a str, Option<ComposedModule>>,
    url: &'a str,
}

impl<'a> Composer<'a> {
    fn value(&self, export: &'a CssModuleExport, seen: &mut Vec<&'a str>) -> String {
        let mut value = export.name.clone();
        for r in &export.composes {
            let part = match r {
                CssModuleReference::Local { name } => {
                    match self.by_scoped.get_key_value(name.as_str()) {
                        Some((&key, inner)) if !seen.contains(&key) => {
                            seen.push(key);
                            let v = self.value(inner, seen);
                            seen.pop();
                            v
                        }
                        _ => name.clone(),
                    }
                }
                CssModuleReference::Global { name } => name.clone(),
                CssModuleReference::Dependency { name, specifier } => {
                    let exports = self
                        .deps
                        .get(specifier.as_str())
                        .and_then(|module| module.as_ref());
                    match exports.and_then(|module| module.exports.get(name)) {
                        Some(v) => v.clone(),
                        None => {
                            oj_env::log_error!(
                                "css",
                                "module {}: cannot resolve `composes: {name} from {specifier:?}`",
                                self.url
                            );
                            continue;
                        }
                    }
                }
            };
            if !part.is_empty() {
                value.push(' ');
                value.push_str(&part);
            }
        }
        value
    }
}

/// The module file a `composes: ... from "spec"` names (relative,
/// root-absolute or aliased), compiled with the same settings: its export
/// map, its own sheet and the sheets of its own `from` files. In dev its
/// urls are rebased from its own directory (`mode.rebase`), the sheet
/// being served from the composing module's url.
fn dependency_exports(
    spec: &str,
    url: &str,
    resolve: &CssResolve<'_>,
    depth: u8,
    mode: Mode,
) -> Option<ComposedModule> {
    if depth > 8 {
        return None;
    }
    let file = module_file_path(url, resolve)?;
    let dep = if let Some(p) = resolve.alias_path(spec) {
        p
    } else if let Some(rest) = spec.strip_prefix('/') {
        resolve.root?.join(rest)
    } else {
        file.parent()?.join(spec)
    };
    // Lexical only: the url (and so the `[hash]`) must match the spelling the
    // file gets when imported directly.
    let dep = normalize(&dep);
    let mut source = std::fs::read_to_string(&dep).ok()?;
    if is_sass(&dep.to_string_lossy()) {
        source = compile_sass(&source, dep.parent()).ok()?;
    }
    let dep_url = match resolve.root.and_then(|r| dep.strip_prefix(r).ok()) {
        Some(rel) => format!("/{}", rel.display()),
        None => dep.to_string_lossy().into_owned(),
    };
    let dep_mode = Mode {
        rebase: mode.rebase,
        export_globals: mode.export_globals,
        ..Mode::default()
    };
    let (out, composed) =
        compile_css_parts(&dep_url, &source, None, dep_mode, resolve, depth + 1).ok()?;
    Some(ComposedModule {
        exports: out.exports?.into_iter().collect(),
        path: dep,
        css: out.css,
        composed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;

    #[test]
    fn is_css_module_matches_only_the_filename() {
        assert!(is_css_module("/src/app.module.css"));
        assert!(is_css_module("app.module.scss"));
        assert!(is_css_module("/a/b.module.css?used"));
        assert!(!is_css_module("/src/styles.css"));
        assert!(!is_css_module("/module.styles/app.css"));
    }

    #[test]
    fn css_modules_scope_and_export_class_names() {
        let out = compile_css(
            "/src/Counter.module.css",
            ".button { padding: 1rem; } .button:hover { opacity: 0.9; }",
            false,
        )
        .unwrap();
        let exports = out.exports.expect("module exports");
        assert_eq!(exports.len(), 1);
        let (name, scoped) = &exports[0];
        assert_eq!(name, "button");
        assert_ne!(scoped, "button", "class must be scoped: {scoped}");
        assert!(out.css.contains(scoped.as_str()), "{}", out.css);
    }

    // The build scopes a CSS module first when plugins run between the two
    // steps (Vite's "normal" slot); with nothing in between, the two steps
    // ship what the one-step compile does, and the same class map.
    #[test]
    fn scoping_then_compiling_matches_the_one_step_compile() {
        let url = "/src/Counter.module.css";
        let plain = ".button { padding: 1rem; display: flex; }\n.button:hover { opacity: 0.9; }\n:global(.app) .label { color: rebeccapurple; user-select: none; }\n";
        let composing = ".button { padding: 1rem; }\n.other { composes: button; color: red; }\n";
        for minify in [true, false] {
            let cfg = CssResolveConfig {
                minify,
                ..Default::default()
            };
            for src in [plain, composing] {
                let one = compile_css_with(url, src, &cfg.as_ref()).unwrap();
                let scoped = scope_css_module(url, src, src, &cfg.as_ref()).unwrap();
                assert!(!scoped.css.contains(".button"), "scoped: {}", scoped.css);
                assert_eq!(scoped.exports, one.exports, "minify {minify}: {src}");
                let two = compile_scoped_css_with(url, &scoped.css, &cfg.as_ref()).unwrap();
                assert_eq!(two.exports, None, "the scoped compile makes no class map");
                if src == plain {
                    if minify {
                        assert_eq!(two.css, one.css, "minify {minify}");
                    } else {
                        // Neither step re-prints an unminified module: the
                        // sheet is the source with the locals renamed.
                        assert_eq!(one.css, scoped.css);
                        assert_eq!(
                            scoped.css,
                            plain
                                .replace(".button", "._button_2ilg5_1")
                                .replace(".label", "._label_2ilg5_3")
                                .replace(":global(.app)", ".app")
                        );
                    }
                }
            }
        }
    }

    /// The dev server scopes a module, hands the sheet to its "normal"
    /// plugins, then compiles it with urls rebased: the names are still
    /// Vite's (recorded from Vite 8.3.5's dev server), in the map and the sheet.
    #[test]
    fn dev_scoping_then_compiling_keeps_vites_names() {
        let url = "/src/Counter.module.css";
        let src = ".button { color: red; }\n";
        let cfg = CssResolveConfig::default();
        let scoped = scope_css_module(url, src, src, &cfg.as_ref()).unwrap();
        assert_eq!(
            scoped.exports,
            Some(vec![("button".to_string(), "_button_hwshl_1".to_string())])
        );
        let out = crate::compile_scoped_css_dev(url, &scoped.css, false, &cfg.as_ref()).unwrap();
        assert_eq!(out.exports, None, "the scoped compile makes no class map");
        assert!(out.css.contains("._button_hwshl_1"), "{}", out.css);
        assert!(!out.css.contains(".button"), "{}", out.css);
    }

    fn with_modules(modules: CssModulesOptions) -> CssResolveConfig {
        CssResolveConfig {
            modules,
            minify: true,
            ..Default::default()
        }
    }

    #[test]
    fn css_modules_locals_convention_shapes_the_export_map() {
        let src = ".my-class { color: red } .foo_bar { color: blue } .Plain { color: green }";
        let keys = |conv: &str| {
            let cfg = with_modules(CssModulesOptions {
                locals_convention: Some(conv.into()),
                ..Default::default()
            });
            compile_css_with("/src/a.module.css", src, &cfg.as_ref())
                .unwrap()
                .exports
                .unwrap()
                .into_iter()
                .map(|(k, _)| k)
                .collect::<Vec<_>>()
        };
        // makeLocalsConventionReducer assigns, per class in export order, the
        // class then its conversion: the keys interleave in source order.
        assert_eq!(
            keys("camelCase"),
            ["my-class", "myClass", "foo_bar", "fooBar", "Plain", "plain"]
        );
        assert_eq!(keys("camelCaseOnly"), ["myClass", "fooBar", "plain"]);
        assert_eq!(keys("dashes"), ["my-class", "myClass", "foo_bar", "Plain"]);
        assert_eq!(keys("dashesOnly"), ["myClass", "foo_bar", "Plain"]);
        assert_eq!(
            keys("all"),
            ["my-class", "myClass", "foo_bar", "fooBar", "Plain", "plain"]
        );
        // Converted keys carry the same scoped value as the original.
        let cfg = with_modules(CssModulesOptions {
            locals_convention: Some("camelCase".into()),
            ..Default::default()
        });
        let out = compile_css_with("/src/a.module.css", src, &cfg.as_ref())
            .unwrap()
            .exports
            .unwrap();
        let get = |k: &str| {
            out.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        assert_eq!(get("my-class"), get("myClass"));
    }

    #[test]
    fn css_modules_generate_scoped_name_pattern_is_honored() {
        let cfg = with_modules(CssModulesOptions {
            generate_scoped_name: Some("[local]__[hash:base64:5]".into()),
            ..Default::default()
        });
        let out = compile_css_with(
            "/src/Btn.module.css",
            ".button { color: red }",
            &cfg.as_ref(),
        )
        .unwrap();
        let (_, scoped) = &out.exports.unwrap()[0];
        assert!(scoped.starts_with("button__"), "{scoped}");
        assert!(!scoped.contains("Btn"), "{scoped}");
        let cfg = with_modules(CssModulesOptions {
            generate_scoped_name: Some("app-[name]-[local]".into()),
            ..Default::default()
        });
        let out = compile_css_with(
            "/src/Btn.module.css",
            ".button { color: red }",
            &cfg.as_ref(),
        )
        .unwrap();
        assert_eq!(out.exports.unwrap()[0].1, "app-Btn-module-button");
        // generic-names takes any text: no `[local]` names every class the
        // same, `[nope]` included, as in Vite.
        let cfg = with_modules(CssModulesOptions {
            generate_scoped_name: Some("[nope]".into()),
            ..Default::default()
        });
        let out = compile_css_with(
            "/src/Btn.module.css",
            ".button { color: red }",
            &cfg.as_ref(),
        )
        .unwrap();
        assert_eq!(out.exports.unwrap()[0].1, "-nope-");
    }

    #[test]
    fn css_modules_global_scope_and_global_module_paths_compile_unscoped() {
        let cfg = with_modules(CssModulesOptions {
            global_scope: true,
            ..Default::default()
        });
        let out =
            compile_css_with("/src/a.module.css", ".x { color: red }", &cfg.as_ref()).unwrap();
        assert_eq!(out.css, ".x{color:red}");
        assert_eq!(
            out.exports,
            Some(Vec::new()),
            "still a module to its importer, with no locals"
        );

        let cfg = with_modules(CssModulesOptions {
            global_module_paths: vec![r"global\.module\.css$".into()],
            ..Default::default()
        });
        let g = compile_css_with(
            "/src/theme.global.module.css",
            ".x { color: red }",
            &cfg.as_ref(),
        )
        .unwrap();
        assert_eq!(g.css, ".x{color:red}");
        assert_eq!(g.exports, Some(Vec::new()));
        let scoped =
            compile_css_with("/src/a.module.css", ".x { color: red }", &cfg.as_ref()).unwrap();
        assert_ne!(
            scoped.css, ".x{color:red}",
            "non-matching modules stay scoped"
        );
    }

    #[test]
    fn css_modules_composes_locals_globals_and_other_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/base.module.css"),
            ".base { padding: 1px } .more { composes: base; margin: 0 }",
        )
        .unwrap();
        let cfg = CssResolveConfig {
            root: dir.path().to_path_buf(),
            ..Default::default()
        };
        std::fs::write(
            dir.path().join("src/a.module.css"),
            ".a { color: red } .b { composes: a; color: blue } .c { composes: g from global; } .d { composes: more from \"./base.module.css\"; }",
        )
        .unwrap();
        let out = compile_css_with(
            "/src/a.module.css",
            &std::fs::read_to_string(dir.path().join("src/a.module.css")).unwrap(),
            &cfg.as_ref(),
        )
        .unwrap();
        let exports = out.exports.unwrap();
        let get = |k: &str| {
            exports
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        assert_eq!(
            get("b"),
            format!("{} {}", get("b").split(' ').next().unwrap(), get("a"))
        );
        assert_eq!(get("c").split(' ').nth(1), Some("g"));
        let base = compile_css_with(
            "/src/base.module.css",
            &std::fs::read_to_string(dir.path().join("src/base.module.css")).unwrap(),
            &cfg.as_ref(),
        )
        .unwrap()
        .exports
        .unwrap();
        let base_more = base
            .iter()
            .find(|(n, _)| n == "more")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert!(
            base_more.contains(' '),
            "more composes base transitively: {base_more}"
        );
        let d = get("d");
        assert!(
            d.ends_with(&base_more),
            "d = {d}, expected suffix {base_more}"
        );
    }

    // Vite's names for these sheets (postcss-modules' generateScopedNameDefault,
    // recorded from a Vite 8.3.5 build and re-read against 8.4.0's postcss-modules
    // 9.1): `_${local}_${hash}_${line}`, the hash over the sheet, the line of the
    // first `.${local}` in it, so `\r\n` counts as two lines, and an id or a
    // keyframes name, with no `.name` in the sheet, takes the sheet's line count
    // (9.1's `slice(0, -1)` of the text; 9.0's `substr` gave line 1).
    #[test]
    fn default_scoped_names_are_vites() {
        // The map comes in source order (the goldens check that); the names
        // are what this test is about, so both sides are sorted.
        let names = |url: &str, src: &str| {
            let mut v = compile_css(url, src, false)
                .unwrap()
                .exports
                .expect("module exports");
            v.sort();
            v
        };
        let pairs = |list: &[(&str, &str)]| {
            let mut v: Vec<(String, String)> = list
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            v.sort();
            v
        };
        assert_eq!(
            names("/src/Counter.module.css", ".button { color: red; }\n"),
            pairs(&[("button", "_button_hwshl_1")])
        );
        assert_eq!(
            names(
                "/src/multi.module.css",
                ".a { color: red; }\n\n.b { color: blue; }\n.c { composes: a; }\n#main { color: green; }\n@keyframes spin { to { opacity: 1 } }\n.d { animation: spin 1s; }\n",
            ),
            pairs(&[
                ("a", "_a_hn2ce_1"),
                ("b", "_b_hn2ce_3"),
                ("c", "_c_hn2ce_4 _a_hn2ce_1"),
                ("main", "_main_hn2ce_7"),
                ("d", "_d_hn2ce_7"),
                ("spin", "_spin_hn2ce_7"),
            ])
        );
        assert_eq!(
            names(
                "/src/crlf.module.css",
                ".x {\r\n  color: red;\r\n}\r\n.y { color: blue; }\r\n",
            ),
            pairs(&[("x", "_x_1kb7v_1"), ("y", "_y_1kb7v_7")])
        );
        assert_eq!(
            names(
                "/src/prefix.module.css",
                ".btn-primary { color: red; }\n.btn { color: blue; }\n",
            ),
            pairs(&[
                ("btn", "_btn_n9bj6_1"),
                ("btn-primary", "_btn-primary_n9bj6_1")
            ])
        );
        assert_eq!(
            names(
                "/src/uni.module.css",
                ".h\u{e9}llo { color: red; }\n.ok { color: blue; }\n",
            ),
            pairs(&[("h\u{e9}llo", "_h\u{e9}llo_1vvgd_1"), ("ok", "_ok_1vvgd_2")])
        );
    }

    #[test]
    fn default_scoped_names_rename_the_sheet_too() {
        let out = compile_css(
            "/src/multi.module.css",
            ".a { color: red; }\n\n.b { color: blue; }\n.c { composes: a; }\n#main { color: green; }\n@keyframes spin { to { opacity: 1 } }\n.d { animation: spin 1s; }\n",
            true,
        )
        .unwrap();
        for name in [
            "._a_hn2ce_1",
            "._b_hn2ce_3",
            "#_main_hn2ce_7",
            "@keyframes _spin_hn2ce_7",
            "1s _spin_hn2ce_7",
        ] {
            assert!(out.css.contains(name), "{name} in {}", out.css);
        }
        assert!(!out.css.contains("__oj_scoped__"), "{}", out.css);
        // An escaped local keeps its escape around the new name.
        let out = compile_css(
            "/src/e.module.css",
            ".a\\:b { color: red; }\n.\\31 x { color: blue; }\n",
            false,
        )
        .unwrap();
        let exports = out.exports.unwrap();
        let get = |k: &str| {
            exports
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        assert!(get("a:b").starts_with("_a:b_"), "{exports:?}");
        assert!(
            out.css
                .contains(&format!(".{}", get("a:b").replace(':', "\\:"))),
            "{}",
            out.css
        );
        // A hex escape (a leading digit) and its closing space stay whole,
        // and the line is the selector's as written (`.\31 x`, line 2):
        // postcss-modules-scope hands generateScopedName the raw class.
        assert!(
            get("1x").starts_with("_1x_") && get("1x").ends_with("_2"),
            "{exports:?}"
        );
        let tail = get("1x")["_1x".len()..].to_string();
        assert!(out.css.contains(&format!("._\\31 x{tail}")), "{}", out.css);
        // Recorded from Vite 8.4: `.q` line 1, `.\31 x` line 2, `.a\:b`
        // line 3, the map keys unescaped.
        let out = compile_css(
            "/src/e3.module.css",
            ".q { color: red; }\n.\\31 x { color: blue; }\n.a\\:b { color: green; }\n",
            false,
        )
        .unwrap();
        let exports = out.exports.unwrap();
        assert_eq!(
            exports
                .iter()
                .map(|(k, v)| (k.as_str(), &v[v.len() - 2..]))
                .collect::<Vec<_>>(),
            [("q", "_1"), ("1x", "_2"), ("a:b", "_3")]
        );
        assert!(
            out.css.contains("._\\31 x_") && out.css.contains("._a\\:b_"),
            "{}",
            out.css
        );
    }

    /// local-by-default unwraps a `@keyframes :global(x)` prelude to `x`,
    /// left global and not exported, and `:local(x)` to `x`, scoped; an
    /// `animation: x` reference is wrapped `:local()` either way, so the
    /// map still has `spin`, scoped at the declaration, as Vite 8.4's does
    /// (`a, spin, b, pulse`), and the sheet keeps `@keyframes spin`.
    #[test]
    fn global_and_local_keyframes_preludes_follow_local_by_default() {
        let src = "@keyframes :global(spin){to{opacity:1}} .a{animation:spin 1s}\n@keyframes :local(pulse){to{opacity:0}} .b{animation:pulse 1s}";
        let out = compile_css("/a.module.css", src, true).unwrap();
        let exports = out.exports.unwrap();
        assert_eq!(
            exports.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["a", "spin", "b", "pulse"]
        );
        let get = |k: &str| exports.iter().find(|(n, _)| n == k).unwrap().1.clone();
        assert!(out.css.contains("@keyframes spin{"), "{}", out.css);
        assert!(!out.css.contains("@keyframes _spin"), "{}", out.css);
        assert!(
            get("spin").starts_with("_spin_") && get("spin").ends_with("_2"),
            "{exports:?}"
        );
        assert!(
            out.css.contains(&format!("animation:1s {}", get("spin"))),
            "{}",
            out.css
        );
        assert!(get("pulse").starts_with("_pulse_"), "{exports:?}");
        assert!(
            out.css.contains(&format!("@keyframes {}{{", get("pulse"))),
            "{}",
            out.css
        );
        assert!(
            !out.css.contains(":global") && !out.css.contains(":local"),
            "{}",
            out.css
        );
        // The two-step path (dev, the build's normal slot) agrees.
        let cfg = CssResolveConfig::default();
        let scoped = scope_css_module("/a.module.css", src, src, &cfg.as_ref()).unwrap();
        assert_eq!(scoped.exports, Some(exports));
        // postcss keeps the at-rule's raws: `@keyframes :global(spin){`
        // prints as `@keyframes spin{`.
        assert!(scoped.css.contains("@keyframes spin{"), "{}", scoped.css);
    }

    /// local-by-default's bare `:global` / `:local` (no parentheses)
    /// switch the mode for the rest of the selector; the token and the
    /// whitespace after it go. lightningcss rejects the form ("Ambiguous
    /// CSS module class"), so the rule used to be dropped. Vite 8.4:
    /// `.g .h`, `._j_ .k`, the map `x, j`.
    #[test]
    fn bare_global_and_local_switch_the_rest_of_the_selector() {
        let src = ".x { color: red; }\n:global .g .h { color: green; }\n.j :global .k { color: olive; }\n:global .m :local .n { color: teal; }\n";
        let cfg = CssResolveConfig::default();
        let scoped = scope_css_module("/src/a.module.css", src, src, &cfg.as_ref()).unwrap();
        let mut h = base36(string_hash("", src));
        h.truncate(5);
        assert_eq!(
            scoped.css,
            format!(
                "._x_{h}_1 {{ color: red; }}\n.g .h {{ color: green; }}\n._j_{h}_3 .k {{ color: olive; }}\n.m ._n_{h}_4 {{ color: teal; }}\n"
            )
        );
        let keys: Vec<String> = scoped
            .exports
            .unwrap()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(keys, ["x", "j", "n"]);
        // Minified, the rules survive too.
        let min = CssResolveConfig {
            minify: true,
            ..Default::default()
        };
        let out = compile_css_with("/src/a.module.css", src, &min.as_ref()).unwrap();
        assert_eq!(
            out.css,
            format!(
                "._x_{h}_1{{color:red}}.g .h{{color:green}}._j_{h}_3 .k{{color:olive}}.m ._n_{h}_4{{color:teal}}"
            )
        );
    }

    /// `root.prepend(finalSource)` as postcss lays it out (recorded from
    /// Vite 8.4 under `cssMinify: false`: the composed files run together
    /// after the first, the module's first rule takes the whitespace before
    /// its second).
    #[test]
    fn composed_sheets_prepend_with_postcss_raws() {
        let sheets = |texts: &[&str]| -> Vec<ComposedSheet> {
            texts
                .iter()
                .enumerate()
                .map(|(i, t)| (PathBuf::from(format!("/{i}.css")), t.to_string()))
                .collect()
        };
        assert_eq!(
            with_composed(
                &sheets(&[".r {\n  a: b;\n}\n", ".b {\n  c: d;\n}\n"]),
                ".card {\n  e: f;\n}\n\n@keyframes s {\n  to { x: 1 }\n}\n"
            ),
            ".r {\n  a: b;\n}.b {\n  c: d;\n}\n\n.card {\n  e: f;\n}\n\n@keyframes s {\n  to { x: 1 }\n}\n"
        );
        // A module of one node: the detected `before` (a linebreak with one
        // composed node, the second composed node's otherwise).
        assert_eq!(
            with_composed(&sheets(&[".r {\n  a: b;\n}\n"]), ".card {\n  e: f;\n}\n"),
            ".r {\n  a: b;\n}\n.card {\n  e: f;\n}\n"
        );
        assert_eq!(
            with_composed(&sheets(&["\n.r {}\n.s {}\n"]), ".card {}\n"),
            "\n.r {}\n.s {}\n.card {}\n"
        );
        assert_eq!(with_composed(&[], ".a {}\n"), ".a {}\n");
    }

    /// A pattern name of an escaped class takes the selector's raw spelling
    /// (`\31 0`), as scope hands generic-names, in the sheet and the map
    /// (Vite 8.4: `.src_a-module__-31-0___Wt6fN_css_src-`, key `10`).
    #[test]
    fn pattern_names_take_the_escaped_spelling_of_a_local() {
        let cfg = CssResolveConfig {
            root: "/w/app".into(),
            modules: CssModulesOptions {
                generate_scoped_name: Some(
                    "[folder]_[name]__[local]___[hash:base64:5]_[ext]_[path]".into(),
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        let src = ".\\31 0 { color: red; }\n";
        let out = compile_css_with("/src/a.module.css", src, &cfg.as_ref()).unwrap();
        assert_eq!(
            out.exports,
            Some(vec![(
                "10".to_string(),
                "src_a-module__-31-0___Wt6fN_css_src-".to_string()
            )])
        );
        assert_eq!(
            out.css,
            ".src_a-module__-31-0___Wt6fN_css_src- { color: red; }\n"
        );
    }

    /// `css.modules.exportGlobals`: scope's `exports[name] = [name]` for
    /// every class and id met outside `:local`, in walk order (Vite 8.4:
    /// `x, g, h, gg, i, j, k`).
    #[test]
    fn export_globals_exports_the_global_classes_as_themselves() {
        let src = ".x {}\n:global .g .h {}\n:global(.gg) .i {}\n.j :global .k {}\n";
        let cfg = CssResolveConfig::default();
        let out =
            scope_css_module_opts("/src/a.module.css", src, src, &cfg.as_ref(), true).unwrap();
        let exports = out.exports.unwrap();
        assert_eq!(
            exports.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["x", "g", "h", "gg", "i", "j", "k"]
        );
        for name in ["g", "h", "gg", "k"] {
            assert_eq!(exports.iter().find(|(k, _)| k == name).unwrap().1, name);
        }
        assert!(exports
            .iter()
            .find(|(k, _)| k == "i")
            .unwrap()
            .1
            .starts_with("_i_"));
        // Off by default.
        let plain = scope_css_module("/src/a.module.css", src, src, &cfg.as_ref()).unwrap();
        assert_eq!(
            plain
                .exports
                .unwrap()
                .iter()
                .map(|(k, _)| k.as_str())
                .collect::<Vec<_>>(),
            ["x", "i", "j"]
        );
    }

    /// The class map is a JS object: integer-like keys come first, in
    /// numeric order, the rest as inserted (Vite 8.4: `"10"` leads the
    /// map of a module whose `.\31 0` is its eleventh rule).
    #[test]
    fn integer_like_keys_lead_the_class_map() {
        let src = ".x {}\n.\\31 0 {}\n.\\32 {}\n.y {}\n.\\30 {}\n.\\30 1 {}\n";
        let out = compile_css("/src/a.module.css", src, false).unwrap();
        let keys: Vec<String> = out.exports.unwrap().into_iter().map(|(k, _)| k).collect();
        // `01` is not an array index: it keeps its place.
        assert_eq!(keys, ["0", "2", "10", "x", "y", "01"]);
        let ordered = js_key_order(vec![
            ("b".to_string(), "1".to_string()),
            ("4294967295".to_string(), "2".to_string()),
            ("4294967294".to_string(), "3".to_string()),
            ("-1".to_string(), "4".to_string()),
            ("1".to_string(), "5".to_string()),
        ]);
        assert_eq!(
            ordered.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["1", "4294967294", "b", "4294967295", "-1"]
        );
    }

    /// Under `build.cssMinify: false` the module's sheet is Vite's: the
    /// source with the locals renamed and the `composes` gone, a composed
    /// file's sheet (as written too) ahead of it.
    #[test]
    fn an_unminified_module_is_the_source_with_its_locals_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("base.module.css"),
            ".base {\n  color: blue;\n  padding: 0 }\n\n.base2 { margin: 0 }\n",
        )
        .unwrap();
        let source = ".card {\n  composes: base from \"./base.module.css\";\n  color: blue;\n  .child { margin: 0 }\n}\n\n@media (min-width: 1px) { .card { color: blue } }\n";
        std::fs::write(src.join("card.module.css"), source).unwrap();
        let cfg = CssResolveConfig {
            root: dir.path().to_path_buf(),
            ..Default::default()
        };
        let out = scope_css_module("/src/card.module.css", source, source, &cfg.as_ref()).unwrap();
        let exports = out.exports.unwrap();
        let card = &exports[0].1;
        let (card_name, base_name) = card.split_once(' ').unwrap();
        let base2 = base_name.replace("_base_", "_base2_").replace("_1", "_5");
        // postcss's prepend: the composed file's nodes run together (each
        // takes the first one's `before`, the trailing newline goes), and
        // the module's first node takes the whitespace before its second.
        assert_eq!(
            out.css,
            format!(
                ".{base_name} {{\n  color: blue;\n  padding: 0 }}.{base2} {{ margin: 0 }}\n\n.{card_name} {{\n  color: blue;\n  .{child} {{ margin: 0 }}\n}}\n\n@media (min-width: 1px) {{ .{card_name} {{ color: blue }} }}\n",
                child = exports[1].1
            )
        );
        // The one-step unminified build compile agrees.
        let one = compile_css_with("/src/card.module.css", source, &cfg.as_ref()).unwrap();
        assert_eq!(one.css, out.css);
        assert_eq!(one.exports, Some(exports));
    }

    /// postcss-modules-values: `@value name: value;` defines, the names are
    /// substituted whole-word through declaration values, selectors and
    /// at-rule preludes (not property names), a later value may use an
    /// earlier one, and the values lead the map (Vite 8.4: `primary, gap,
    /// dark, a, b, tomato`).
    #[test]
    fn at_value_definitions_substitute_and_lead_the_exports() {
        let src = "@value primary: tomato;\n@value gap: 4px;\n@value dark: color-mix(in srgb, primary, black);\n.a { color: primary; margin: gap; gap: gap; border: 1px solid dark }\n@media (min-width: gap) { .b { color: primary } }\n.primary { color: red }\n";
        let out = compile_css("/v.module.css", src, true).unwrap();
        let exports = out.exports.unwrap();
        assert_eq!(
            exports.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["primary", "gap", "dark", "a", "b", "tomato"]
        );
        let get = |k: &str| exports.iter().find(|(n, _)| n == k).unwrap().1.clone();
        assert_eq!(get("primary"), "tomato");
        assert_eq!(get("gap"), "4px");
        assert_eq!(get("dark"), "color-mix(in srgb, tomato, black)");
        assert!(
            get("a").starts_with("_a_") && get("a").ends_with("_4"),
            "{exports:?}"
        );
        // `.primary` is `.tomato` before the scoping; no `.tomato` in the
        // source, so the sheet's line count, 6.
        assert!(
            get("tomato").starts_with("_tomato_") && get("tomato").ends_with("_6"),
            "{exports:?}"
        );
        // lightningcss reorders the declarations and lowers the color-mix.
        for want in [
            "color:tomato",
            "margin:4px",
            "gap:4px",
            "@media (width>=4px)",
            "._tomato_",
        ] {
            assert!(out.css.contains(want), "{want} in {}", out.css);
        }
        assert!(
            !out.css.contains("@value") && !out.css.contains("primary"),
            "{}",
            out.css
        );
        // The reviewer's shape: two values and a class, in that order.
        let out = compile_css(
            "/w.module.css",
            "@value primary: tomato;\n@value gap: 4px;\n.a { color: primary; margin: gap }",
            true,
        )
        .unwrap();
        let exports = out.exports.unwrap();
        assert_eq!(exports.len(), 3);
        assert_eq!(exports[0], ("primary".to_string(), "tomato".to_string()));
        assert_eq!(exports[1], ("gap".to_string(), "4px".to_string()));
        assert!(
            exports[2].0 == "a" && exports[2].1.starts_with("_a_") && exports[2].1.ends_with("_3")
        );
        assert!(out.css.contains("color:tomato;margin:4px"), "{}", out.css);
    }

    /// `@value a as b, c from "./x.css"` imports another module's exports
    /// (values or classes), and the file's sheet is written before the
    /// module's own, once, like a `composes` file's (Vite 8.4: `p, gap, x`).
    #[test]
    fn at_value_imports_take_another_modules_exports() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("v.module.css"),
            "@value primary: tomato;\n@value gap: 4px;\n.a { color: primary }\n",
        )
        .unwrap();
        let source = "@value primary as p, gap from \"./v.module.css\";\n.x { color: p; margin: gap; composes: a from \"./v.module.css\" }\n";
        std::fs::write(src.join("v2.module.css"), source).unwrap();
        let cfg = CssResolveConfig {
            root: dir.path().to_path_buf(),
            minify: true,
            ..Default::default()
        };
        let out = compile_css_with("/src/v2.module.css", source, &cfg.as_ref()).unwrap();
        let exports = out.exports.unwrap();
        assert_eq!(
            exports.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["p", "gap", "x"]
        );
        assert_eq!(exports[0].1, "tomato");
        assert_eq!(exports[1].1, "4px");
        let x: Vec<&str> = exports[2].1.split(' ').collect();
        assert!(
            x.len() == 2 && x[0].starts_with("_x_") && x[1].starts_with("_a_"),
            "{exports:?}"
        );
        assert!(out.css.contains("color:tomato;margin:4px"), "{}", out.css);
        assert_eq!(
            out.css.matches(&format!(".{}", x[1])).count(),
            1,
            "the composed file once: {}",
            out.css
        );
        assert!(
            out.css.find(x[1]).unwrap() < out.css.find(x[0]).unwrap(),
            "{}",
            out.css
        );
    }

    /// lodash.camelcase, as postcss-modules' `camelCase` convention runs it:
    /// digit runs are words, an upper run stops before an upper followed by
    /// a lower, letters are deburred.
    #[test]
    fn camel_case_is_lodashs() {
        for (input, want) in [
            ("text-2xl", "text2Xl"),
            ("grid2col", "grid2Col"),
            ("FOOBar", "fooBar"),
            ("café-x", "cafeX"),
            ("XMLHttpRequest", "xmlHttpRequest"),
            ("foo_bar", "fooBar"),
            ("Plain", "plain"),
            ("my-class", "myClass"),
            ("__FOO_BAR__", "fooBar"),
            ("don't-stop", "dontStop"),
            ("a1", "a1"),
            ("1a", "1A"),
        ] {
            assert_eq!(camel_case(input), want, "{input}");
        }
    }

    /// postcss-modules' `dashesCamelCase`: `string.replace(/-+(\w)/g, (_, c)
    /// => c.toUpperCase())`.
    #[test]
    fn dashes_camel_case_is_postcss_modules() {
        for (input, want) in [
            ("foo-", "foo-"),
            ("a--b", "aB"),
            ("a-é", "a-é"),
            ("my-class", "myClass"),
            ("foo_bar", "foo_bar"),
            ("text-2xl", "text2xl"),
            ("-x", "X"),
        ] {
            assert_eq!(dashes_camel_case(input), want, "{input}");
        }
    }

    /// A `composes: … from` file's sheet is served from the composing
    /// module's url, so in dev its relative urls are rebased from its own
    /// directory, not the module's; the build keeps them as written, as
    /// Vite's does.
    #[test]
    fn a_composed_files_urls_rebase_from_its_own_directory_in_dev() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(
            src.join("sub/b.module.css"),
            ".b { background: url(./i.png) }\n",
        )
        .unwrap();
        std::fs::write(src.join("sub/i.png"), b"png").unwrap();
        let source = ".a { composes: b from \"./sub/b.module.css\"; color: red }\n";
        std::fs::write(src.join("a.module.css"), source).unwrap();
        let cfg = CssResolveConfig {
            root: dir.path().to_path_buf(),
            ..Default::default()
        };
        let dev = compile_css_dev("/src/a.module.css", source, false, &cfg.as_ref()).unwrap();
        assert!(dev.css.contains("/src/sub/i.png"), "{}", dev.css);
        assert!(!dev.css.contains("./i.png"), "{}", dev.css);
        let built = compile_css_with("/src/a.module.css", source, &cfg.as_ref()).unwrap();
        assert!(
            built.css.contains("./i.png") && !built.css.contains("/src/"),
            "{}",
            built.css
        );
    }

    /// postcss-modules-scope resolves `composes` as it walks the rules: a
    /// class composed before its own rule is "referenced class name not
    /// found", and Vite's build fails. lightningcss resolves it, so the
    /// sheet compiles here: a known divergence, pinned.
    #[test]
    fn a_class_composed_before_its_rule_compiles_here_where_vite_errors() {
        let out = compile_css(
            "/f.module.css",
            ".a { composes: b; color: red }\n.b { color: blue }\n",
            true,
        )
        .unwrap();
        let exports = out.exports.unwrap();
        let a: Vec<&str> = exports[0].1.split(' ').collect();
        assert!(
            a.len() == 2 && a[0].starts_with("_a_") && a[1].starts_with("_b_"),
            "{exports:?}"
        );
    }

    // `css.modules.hashPrefix` salts the hash, as postcss-modules'.
    #[test]
    fn hash_prefix_salts_the_default_names() {
        let cfg = with_modules(CssModulesOptions {
            hash_prefix: Some("salt".into()),
            ..Default::default()
        });
        let out = compile_css_with(
            "/src/Counter.module.css",
            ".button { color: red; }\n",
            &cfg.as_ref(),
        )
        .unwrap();
        assert_eq!(
            out.exports.unwrap(),
            vec![("button".to_string(), "_button_8ywyu_1".to_string())]
        );
    }

    /// A pattern's `[hash]` covers the file's path from postcss-modules'
    /// context, `process.cwd()`: Vite 8.3.5 names `.btn` in
    /// `app/src/a.module.css` `btn__vjDgO` run from `app`, `btn__3BinS` run
    /// from its parent. The file still resolves from the app root.
    #[test]
    fn pattern_names_hash_the_path_from_the_working_directory() {
        let name = |context: Option<&str>| {
            let cfg = CssResolveConfig {
                root: "/w/app".into(),
                modules: CssModulesOptions {
                    generate_scoped_name: Some("[local]__[hash:base64:5]".into()),
                    context: context.map(Into::into),
                    ..Default::default()
                },
                ..Default::default()
            };
            compile_css_with("/src/a.module.css", ".btn { color: red; }\n", &cfg.as_ref())
                .unwrap()
                .exports
                .unwrap()
        };
        let btn = |v: &str| vec![("btn".to_string(), v.to_string())];
        assert_eq!(name(Some("/w/app")), btn("btn__vjDgO"));
        assert_eq!(name(None), btn("btn__vjDgO"), "no context: the app root");
        assert_eq!(name(Some("/w")), btn("btn__3BinS"));
    }

    /// A module outside the root (a monorepo's shared package) is named from
    /// its own path in dev, where its url is `/@fs/<file>`, as in the build:
    /// Vite 8.3.5 names `.btn` in `mono/shared/b.module.css`, run from
    /// `mono/app`, `_-shared-b-module__btn--6zfUj` in both.
    #[test]
    fn pattern_names_of_a_module_outside_the_root_follow_its_file() {
        let cfg = CssResolveConfig {
            root: "/x/mono/app".into(),
            modules: CssModulesOptions {
                generate_scoped_name: Some("[path][name]__[local]--[hash:base64:5]".into()),
                context: Some("/x/mono/app".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let name = |url: &str| {
            compile_css_with(url, ".btn { color: red; }\n", &cfg.as_ref())
                .unwrap()
                .exports
                .unwrap()
        };
        let btn = vec![(
            "btn".to_string(),
            "_-shared-b-module__btn--6zfUj".to_string(),
        )];
        assert_eq!(name("/@fs/x/mono/shared/b.module.css"), btn, "dev");
    }

    /// postcss-modules scopes classes, ids, `@keyframes` and animation
    /// references, and leaves grid lines, `view-transition-name`,
    /// `@counter-style` and container names global (a grid line name used to
    /// fail the compile). The sheet and the map are what Vite 8.3.5 builds.
    #[test]
    fn only_what_postcss_modules_scopes_is_scoped() {
        let src = ".grid { display: grid; grid-template-columns: [a] 1fr [b]; grid-template-areas: \"head\"; }\n\
.y { grid-area: head; grid-column: a / b; }\n\
.hero { view-transition-name: hero; }\n\
@counter-style thumbs { system: cyclic; symbols: \"👍\"; suffix: \" \"; }\n\
.list { list-style: thumbs; }\n\
.card { container-name: card; container-type: inline-size; }\n\
@container card (min-width: 1px) { .y { color: red; } }\n\
@keyframes spin { to { opacity: 1; } }\n\
.s { animation: spin 1s; }\n";
        let cfg = CssResolveConfig {
            minify: true,
            ..Default::default()
        };
        let out = compile_css_with("/src/g.module.css", src, &cfg.as_ref()).unwrap();
        assert_eq!(
            out.css.trim_end(),
            "._grid_1skpg_1{grid-template-columns:[a]1fr[b];grid-template-areas:\"head\";display:grid}._y_1skpg_2{grid-area:head/a/head/b}._hero_1skpg_3{view-transition-name:hero}@counter-style thumbs{system:cyclic;symbols:\"👍\";suffix:\" \"}._list_1skpg_5{list-style:thumbs}._card_1skpg_6{container:card/inline-size}@container card (width>=1px){._y_1skpg_2{color:red}}@keyframes _spin_1skpg_9{to{opacity:1}}._s_1skpg_9{animation:1s _spin_1skpg_9}"
        );
        let mut keys: Vec<String> = out.exports.unwrap().into_iter().map(|(k, _)| k).collect();
        keys.sort();
        assert_eq!(keys, ["card", "grid", "hero", "list", "s", "spin", "y"]);
        // Scoped in two steps (dev and the build's normal slot), the same.
        let scoped = scope_css_module("/src/g.module.css", src, src, &cfg.as_ref()).unwrap();
        assert!(
            scoped.css.contains("view-transition-name: hero"),
            "{}",
            scoped.css
        );
        assert!(
            scoped.css.contains("animation: _spin_1skpg_9 1s;"),
            "{}",
            scoped.css
        );
    }

    // string-hash 1.1.3, in JS: `(hash * 33) ^ str.charCodeAt(--i)` from
    // 5381, `>>> 0`.
    #[test]
    fn string_hash_matches_the_js_package() {
        assert_eq!(string_hash("", ""), 5381);
        assert_eq!(string_hash("", "a"), 177604);
        // Wraps past 32 bits and reads UTF-16 code units.
        assert_eq!(string_hash("", "hello world"), 2616892229);
        assert_eq!(string_hash("", "\u{1F600}"), 5191800);
        // The prefix hashes as the head of one string, astral pairs included.
        assert_eq!(string_hash("hello ", "world"), 2616892229);
        assert_eq!(string_hash("\u{1F600}", "a"), js_string_hash("\u{1F600}a"));
    }

    /// string-hash as the npm package reads it: the UTF-16 units collected.
    fn js_string_hash(s: &str) -> u32 {
        let units: Vec<u16> = s.encode_utf16().collect();
        let mut hash: i32 = 5381;
        for &unit in units.iter().rev() {
            hash = hash.wrapping_mul(33) ^ i32::from(unit);
        }
        hash as u32
    }

    /// The default names' hash and lines, from a fold over the sheet's
    /// characters and its linebreak offsets, agree with the JS's reading
    /// (`split(/[\r\n]/)` over the prefix of the first `.${name}`, or over
    /// all but the sheet's last unit when there is none) for a `\r\n` sheet,
    /// a non-ASCII class and an escaped one.
    #[test]
    fn default_names_lines_and_hash_match_the_js_reading() {
        let css = ".a\u{e9} { color: red; }\r\n.b { color: blue; }\r\n\n.\\31 0 { color: green; }\n.a\u{e9}.c { x: y }";
        let resolve = CssResolve::default();
        let names = ScopedNames::new(css, "/src/a.module.css", &resolve);
        let ScopedNames::Default { hash, .. } = &names else {
            unreachable!()
        };
        let mut expected = base36(js_string_hash(css));
        expected.truncate(5);
        assert_eq!(*hash, expected);
        let line = |raw: &str| {
            let upto = css.find(&format!(".{raw}")).unwrap_or(css.len() - 1);
            css[..upto]
                .chars()
                .filter(|c| matches!(c, '\r' | '\n'))
                .count()
                + 1
        };
        for raw in ["a\u{e9}", "b", "\\31 0", "c", "missing"] {
            assert_eq!(
                names.sheet_name(raw),
                format!("_{raw}_{hash}_{}", line(raw)),
                "{raw:?}"
            );
        }
        assert_eq!(names.name("10"), format!("_10_{hash}_6"));
        assert_eq!(names.name("a\u{e9}"), format!("_a\u{e9}_{hash}_1"));
        assert_eq!(css_escape_ident("10"), "\\31 0");
        assert!(matches!(css_escape_ident("a-b_c\u{e9}"), Cow::Borrowed(_)));
        assert_eq!(css_escape_ident("-"), "\\-");
        assert_eq!(css_escape_ident("-1x"), "-\\31 x");
        assert_eq!(css_escape_ident("--1"), "--1");
        assert_eq!(css_escape_ident("a:b"), "a\\:b");
        assert!(matches!(css_unescape("plain"), Cow::Borrowed(_)));
        assert_eq!(css_unescape("\\31 0\\:x"), "10:x");
    }

    /// An unminified build's output is the scoped text with no lightningcss
    /// pass after the scoping, so the build compile parses it where the
    /// scoping's own parse used to: a module's invalid rule is reported
    /// (lightningcss recovers from one, as that parse did) and the text is
    /// emitted as scoped, the rule included. The plain compile of a module
    /// with nothing to do after the scoping is the same text.
    #[test]
    fn an_unminified_build_parses_the_scoped_module_and_keeps_its_text() {
        let cfg = CssResolveConfig::default();
        let resolve = cfg.as_ref();
        let url = "/src/a.module.css";
        let fine = ".a { color: red; }\n";
        let broken = ".a { color: red; }\n}\n.b { color: blue; }\n";
        for src in [fine, broken] {
            let scoped = scope_css_module(url, src, src, &resolve).unwrap();
            let out = crate::compile_scoped_css_for_build(url, scoped.css.clone(), &resolve, false)
                .unwrap();
            assert_eq!(out.css, scoped.css, "{src:?}");
            let plain = crate::compile_css(url, src, false).unwrap();
            assert_eq!(plain.css, scoped.css, "{src:?}");
        }
    }

    /// A module without `composes` takes its class map from the scoped
    /// names alone; lightningcss's export map, when parsed all the same,
    /// gives the same map.
    #[test]
    fn a_module_without_composes_skips_lightningcss_for_the_same_map() {
        let src = ".a { color: red; }\n@keyframes spin { to { x: y } }\n.b\\:c { animation: spin 1s; }\n:global(.g) .d, #e { color: blue; }\n";
        let cfg = CssResolveConfig::default();
        let resolve = cfg.as_ref();
        let url = "/src/a.module.css";
        let mode = Mode::default();
        let prepared = prepare_module(src, url, &resolve, 0, mode);
        let names = ScopedNames::new(src, url, &resolve);
        let localized = localize_sheet(&prepared.css, &prepared.globals, &names, false);
        let map = lightning_exports(&localized.lightning, url).unwrap();
        assert!(!map.is_empty());
        let (with_map, _) = module_exports(
            map,
            url,
            &resolve,
            0,
            &localized.order,
            &prepared,
            mode,
            &names,
        );
        let scoped = scope_module(url, src, None, &resolve, 0, mode).unwrap();
        assert_eq!(scoped.exports, with_map);
        assert_eq!(scoped.css, localized.css);
        assert_eq!(
            scoped
                .exports
                .iter()
                .map(|(k, _)| k.as_str())
                .collect::<Vec<_>>(),
            ["a", "b:c", "spin", "d", "e"]
        );
    }

    #[test]
    fn css_modules_esm_names_legal_identifiers_and_keeps_the_whole_map_default() {
        let exports = vec![
            ("button".to_string(), "m_button_h".to_string()),
            ("my-class".to_string(), "m_my-class_h".to_string()),
            ("default".to_string(), "m_default_h".to_string()),
            ("class".to_string(), "m_class_h".to_string()),
            ("Map".to_string(), "m_Map_h".to_string()),
            ("_private".to_string(), "m__private_h".to_string()),
            ("$x".to_string(), "m_x_h".to_string()),
            ("1st".to_string(), "m_1st_h".to_string()),
        ];
        let js = css_modules_esm(&exports);
        // dataToEsm(map, { namedExports: true, preferConst: true }), run
        // on these keys under Vite 8.4.
        assert_eq!(
            js,
            "export const button = \"m_button_h\";\n\
             const __arbitrary0 = \"m_class_h\";\n\
             const __arbitrary1 = \"m_Map_h\";\n\
             export const _private = \"m__private_h\";\n\
             export const $x = \"m_x_h\";\n\
             export {\n\
             \t__arbitrary0 as class,\n\
             \t__arbitrary1 as Map\n\
             };\n\
             export default {\n\
             \tbutton: button,\n\
             \t\"my-class\": \"m_my-class_h\",\n\
             \t\"default\": \"m_default_h\",\n\
             \t\"class\": \"m_class_h\",\n\
             \t\"Map\": \"m_Map_h\",\n\
             \t_private: _private,\n\
             \t$x: $x,\n\
             \t\"1st\": \"m_1st_h\"\n\
             };\n"
        );
        assert_eq!(css_modules_esm(&[]), "export default {\n\t\n};\n");
    }

    #[test]
    fn locals_convention_never_emits_a_key_twice() {
        let pairs = vec![
            ("foo-bar".to_string(), "a".to_string()),
            ("fooBar".to_string(), "b".to_string()),
        ];
        let out = apply_locals_convention(pairs, Some("camelCase"));
        assert_eq!(
            out,
            [
                ("foo-bar".into(), "a".into()),
                ("fooBar".into(), "b".into())
            ]
        );
    }

    /// makeLocalsConventionReducer reduces `Object.entries(exportTokens)` in
    /// order, assigning `tokens[className]` then `tokens[camelCase(className)]`:
    /// `foo-bar`, `baz` export `foo-bar, fooBar, baz`, and a key assigned
    /// again keeps its place with the later value.
    #[test]
    fn locals_convention_keeps_the_export_order() {
        let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let base = pairs(&[("foo-bar", "a"), ("baz", "b")]);
        assert_eq!(
            apply_locals_convention(base.clone(), Some("camelCase")),
            pairs(&[("foo-bar", "a"), ("fooBar", "a"), ("baz", "b")])
        );
        assert_eq!(
            apply_locals_convention(base.clone(), Some("camelCaseOnly")),
            pairs(&[("fooBar", "a"), ("baz", "b")])
        );
        assert_eq!(
            apply_locals_convention(base.clone(), Some("dashes")),
            pairs(&[("foo-bar", "a"), ("fooBar", "a"), ("baz", "b")])
        );
        assert_eq!(
            apply_locals_convention(base, Some("dashesOnly")),
            pairs(&[("fooBar", "a"), ("baz", "b")])
        );
        // `fooBar` is assigned by `foo-bar` first, then by its own entry.
        assert_eq!(
            apply_locals_convention(
                pairs(&[("foo-bar", "a"), ("x", "c"), ("fooBar", "b")]),
                Some("camelCase")
            ),
            pairs(&[("foo-bar", "a"), ("fooBar", "b"), ("x", "c")])
        );
    }

    /// postcss-modules-scope exports in walk order: `root.walkRules` (the
    /// selectors' classes and ids, and an animation's `:local()` reference
    /// at its declaration), then `root.walkAtRules(/keyframes$/)` for the
    /// names not exported yet.
    #[test]
    fn exports_follow_postcss_modules_walk_order() {
        let keys = |src: &str| -> Vec<String> {
            compile_css("/src/o.module.css", src, false)
                .unwrap()
                .exports
                .unwrap()
                .into_iter()
                .map(|(k, _)| k)
                .collect()
        };
        assert_eq!(
            keys("@keyframes spin { to { opacity: 1 } } .a { animation: spin 1s; }"),
            ["a", "spin"],
            "a reference exports the keyframes at its declaration"
        );
        assert_eq!(
            keys(".a { color: red } @keyframes spin { to { opacity: 1 } } .b { color: blue }"),
            ["a", "b", "spin"],
            "unreferenced keyframes come after every rule"
        );
        assert_eq!(
            keys(
                ".a { color: red } .b { animation-name: spin } .c { color: red } @keyframes spin { to { opacity: 1 } }"
            ),
            ["a", "b", "spin", "c"],
        );
        assert_eq!(
            keys(
                ".a { color: red } #m { color: red } .b .c { color: red } @media (width > 1px) { .d { color: red } } .e { color: red }"
            ),
            ["a", "m", "b", "c", "d", "e"],
            "ids and classes interleave in document order, nested rules too"
        );
        assert_eq!(
            keys(".b { color: red } .a { composes: b; color: red } .b:hover { color: blue }"),
            ["b", "a"],
            "a class is exported once, where first met"
        );
        // The same, minified and in two steps (dev and the build's normal
        // slot).
        let src =
            "@keyframes spin { to { opacity: 1 } } .a { animation: spin 1s; } .b { color: red }";
        let cfg = CssResolveConfig {
            minify: true,
            ..Default::default()
        };
        let order = |exports: Option<Vec<(String, String)>>| -> Vec<String> {
            exports.unwrap().into_iter().map(|(k, _)| k).collect()
        };
        assert_eq!(
            order(
                compile_css_with("/src/o.module.css", src, &cfg.as_ref())
                    .unwrap()
                    .exports
            ),
            ["a", "spin", "b"]
        );
        assert_eq!(
            order(
                scope_css_module("/src/o.module.css", src, src, &cfg.as_ref())
                    .unwrap()
                    .exports
            ),
            ["a", "spin", "b"]
        );
    }

    /// local-by-default wraps every animation name in `:local()`, declared
    /// or not, and scope exports it: Vite's map for `.a { animation: fade
    /// 1s }` has `a` and `fade`, and the sheet names `fade` like a declared
    /// keyframes (line 1: no `.fade` in the sheet).
    #[test]
    fn an_animation_reference_without_keyframes_is_exported_too() {
        let out = compile_css("/src/r.module.css", ".a { animation: fade 1s; }\n", false).unwrap();
        let exports = out.exports.unwrap();
        assert_eq!(
            exports.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["a", "fade"]
        );
        let fade = &exports[1].1;
        assert!(fade.starts_with("_fade_") && fade.ends_with("_1"), "{fade}");
        assert!(out.css.contains(fade.as_str()), "{}", out.css);
        assert!(!out.css.contains("fade 1s"), "{}", out.css);
    }

    /// FileSystemLoader.finalSource writes each composed file once, the files
    /// it composes from first: `a` from `b` and `c`, both from `d`, prepends
    /// `d, b, c` to `a`'s sheet, not `d, b, d, c`.
    #[test]
    fn composed_sheets_are_written_once_children_first() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("d.module.css"), ".d { padding: 1px }\n").unwrap();
        std::fs::write(
            src.join("b.module.css"),
            ".b { composes: d from \"./d.module.css\"; color: blue }\n",
        )
        .unwrap();
        std::fs::write(
            src.join("c.module.css"),
            ".c { composes: d from \"./d.module.css\"; color: cyan }\n",
        )
        .unwrap();
        let source = ".a { composes: b from \"./b.module.css\"; composes: c from \"./c.module.css\"; color: red }\n";
        std::fs::write(src.join("a.module.css"), source).unwrap();
        let cfg = CssResolveConfig {
            root: dir.path().to_path_buf(),
            ..Default::default()
        };
        let out = compile_css_with("/src/a.module.css", source, &cfg.as_ref()).unwrap();
        let exports = out.exports.unwrap();
        assert_eq!(exports.len(), 1);
        let parts: Vec<&str> = exports[0].1.split(' ').collect();
        // a, b, d (through b), c, d (through c): the values are joined as
        // postcss-modules joins them, repeats included.
        assert_eq!(parts.len(), 5, "{parts:?}");
        let (a, b, d, c) = (parts[0], parts[1], parts[2], parts[3]);
        assert_eq!(parts[4], d);
        assert!(
            b.starts_with("_b_") && c.starts_with("_c_") && d.starts_with("_d_"),
            "{parts:?}"
        );
        let at = |name: &str| {
            out.css
                .find(&format!(".{name}"))
                .unwrap_or_else(|| panic!("{name} in {}", out.css))
        };
        assert!(
            at(d) < at(b) && at(b) < at(c) && at(c) < at(a),
            "{}",
            out.css
        );
        assert_eq!(out.css.matches(&format!(".{d}")).count(), 1, "{}", out.css);
        // Through the build's two-step path as well.
        let scoped = scope_css_module("/src/a.module.css", source, source, &cfg.as_ref()).unwrap();
        assert_eq!(
            scoped.css.matches(&format!(".{d}")).count(),
            1,
            "{}",
            scoped.css
        );
    }

    /// extract-imports orders the `:import`s topologically: a file named
    /// after another in the same rule follows it, otherwise first named
    /// first.
    #[test]
    fn import_order_follows_extract_imports() {
        let export = |specs: &[&str]| CssModuleExport {
            name: "x".into(),
            composes: specs
                .iter()
                .map(|s| CssModuleReference::Dependency {
                    name: "y".into(),
                    specifier: s.to_string(),
                })
                .collect(),
            is_referenced: false,
        };
        let rules = [export(&["./c.css"]), export(&["./b.css", "./c.css"])];
        assert_eq!(import_order(rules.iter()), ["./b.css", "./c.css"]);
        let rules = [
            export(&["./b.css"]),
            export(&["./a.css"]),
            export(&["./b.css", "./a.css"]),
        ];
        assert_eq!(import_order(rules.iter()), ["./b.css", "./a.css"]);
        let rules = [
            export(&["./a.css", "./b.css"]),
            export(&["./b.css", "./a.css"]),
        ];
        assert_eq!(
            import_order(rules.iter()),
            ["./b.css", "./a.css"],
            "a cycle is not an error"
        );
    }
}
