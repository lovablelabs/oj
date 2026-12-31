//! `.env` files, read the way Vite 8's loadEnv does (env.ts): each file is
//! tokenized by `node:util`'s parseEnv (not the dotenv package), which
//! answers its assignments sorted by key; every file's assignments merge
//! into one JS object (a later file's value replaces an earlier one's in
//! place, a new key joins at the end), and dotenv-expand (v13, as Vite
//! inlines it) expands the merged object in its key order against
//! `{ ...parsed, ...processEnv }`, the process winning. The quotes a value
//! had are gone by then, so a single-quoted `'$X'` expands like any other
//! value, and the order decides what a reference to another key sees.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use crate::Env;

/// ASCII whitespace as C's `isspace`, which node's tokenizer trims with.
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r')
}

/// The rest after the current line's newline (or nothing at the end).
fn after_line(s: &str) -> &str {
    match s.find('\n') {
        Some(nl) => &s[nl + 1..],
        None => "",
    }
}

/// `parsed[key] = value` as a JS object takes it: a key assigned before keeps
/// its position and takes the new value.
fn upsert(parsed: &mut Vec<(String, String)>, key: String, value: String) {
    match parsed.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = value,
        None => parsed.push((key, value)),
    }
}

/// A JS array index as a property key: the canonical decimal form of an
/// integer below 2^32 - 1 ("0", "42"; not "01", "+1" or "4294967295").
fn array_index(key: &str) -> Option<u64> {
    if key.is_empty() || key.len() > 10 || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if key.len() > 1 && key.starts_with('0') {
        return None;
    }
    let n: u64 = key.parse().ok()?;
    (n < u32::MAX as u64).then_some(n)
}

/// JS `Object.entries` order for properties set in `entries` order:
/// array-index keys first, ascending, then the rest as inserted.
fn js_object_order(entries: Vec<(String, String)>) -> Vec<(String, String)> {
    let (mut indexed, rest): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|(k, _)| array_index(k).is_some());
    indexed.sort_by_key(|(k, _)| array_index(k));
    indexed.extend(rest);
    indexed
}

/// `node:util`'s parseEnv (node 24): the assignments of one file as written
/// (no expansion), sorted by key as node's `std::map` store answers them
/// (array-index keys first, as the JS object orders them). A CR is dropped
/// wherever it is; a line is
/// skipped when blank, a `#` comment, without `=`, or with an empty key; the
/// key is trimmed and loses an `export ` prefix; a value is trimmed of its
/// leading spaces, then: between double quotes (across lines; `\n` the two
/// characters becomes a newline, nothing else is unescaped, the first `"`
/// closes, and the rest of its line is dropped), between single quotes or
/// backticks (across lines, verbatim, the rest of the line dropped), or
/// unquoted to the end of the line, cut at the first `#` and trimmed. A
/// quote that never closes is an unquoted value, quote included, kept whole.
pub fn parse_env(contents: &str) -> Vec<(String, String)> {
    let text: String = contents.chars().filter(|&c| c != '\r').collect();
    let mut s: &str = &text;
    let mut parsed: BTreeMap<String, String> = BTreeMap::new();
    loop {
        s = s.trim_start_matches(is_space);
        if s.is_empty() {
            break;
        }
        if s.starts_with('#') {
            s = after_line(s);
            continue;
        }
        let Some(stop) = s.find(['=', '\n']) else {
            break;
        };
        if s.as_bytes()[stop] == b'\n' {
            s = &s[stop + 1..];
            continue;
        }
        let mut key = s[..stop].trim_matches(is_space);
        s = &s[stop + 1..];
        if let Some(rest) = key.strip_prefix("export ") {
            key = rest.trim_matches(is_space);
        }
        if key.is_empty() {
            s = after_line(s);
            continue;
        }
        s = s.trim_start_matches([' ', '\t']);
        let quote = s.chars().next().filter(|c| matches!(c, '"' | '\'' | '`'));
        if let Some(quote) = quote {
            if let Some(close) = s[1..].find(quote) {
                let inner = &s[1..1 + close];
                let value = if quote == '"' {
                    inner.replace("\\n", "\n")
                } else {
                    inner.to_string()
                };
                parsed.insert(key.to_string(), value);
                s = after_line(&s[1 + close + 1..]);
                continue;
            }
            // Never closed: the line as written, trimmed.
            let (line, rest) = match s.find('\n') {
                Some(nl) => (&s[..nl], &s[nl + 1..]),
                None => (s, ""),
            };
            parsed.insert(key.to_string(), line.trim_matches(is_space).to_string());
            s = rest;
            continue;
        }
        let (line, rest) = match s.find('\n') {
            Some(nl) => (&s[..nl], &s[nl + 1..]),
            None => (s, ""),
        };
        let line = match line.find('#') {
            Some(hash) => &line[..hash],
            None => line,
        };
        parsed.insert(key.to_string(), line.trim_matches(is_space).to_string());
        s = rest;
    }
    js_object_order(parsed.into_iter().collect())
}

/// [`parse_env`] expanded against `base` as the process environment (see
/// [`expand`]): one file on its own.
pub fn parse(contents: &str, base: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut parsed = parse_env(contents);
    expand(&mut parsed, base);
    parsed
}

/// Hard bound on the bytes a value gains through `$` references. A literal
/// value is linear in the file, but expansion sees every other value, so a
/// doubling chain (`B=$A$A`, `C=$B$B`, ...) grows exponentially and a 1KB
/// file can demand gigabytes; dotenv-expand has the same hole and takes the
/// node process down with it. Real referenced values sit far below an OS
/// environment string (~128KB), so the cap only ever cuts a bomb.
const EXPANSION_CAP: usize = 128 * 1024;

/// Replacements one value gets before expansion stops. dotenv-expand loops
/// forever on a reference whose replacement reproduces it (a process value
/// of `$&`, a `$B` whose B is `$B` inside other text); the cap ends what
/// Vite would hang on.
const REPLACEMENT_CAP: usize = 10_000;

/// dotenv-expand's `expand` (v13, as Vite 8 inlines it) over `parsed`, the
/// merged assignments in their object's key order, against `process`: each
/// value in turn
/// is the process's own when the process sets the key to something else
/// (non-empty), else its references expanded by [`expand_value`]; then `\$`
/// becomes `$`. Every value sees the whole map as it stands: the ones before
/// it expanded, the ones after it as written.
pub fn expand(parsed: &mut [(String, String)], process: &BTreeMap<String, String>) {
    for i in 0..parsed.len() {
        let (key, value) = parsed[i].clone();
        let expanded = match process.get(&key) {
            Some(p) if !p.is_empty() && *p != value => p.clone(),
            _ => expand_value(&value, process, parsed),
        };
        parsed[i].1 = expanded.replace("\\$", "$");
    }
}

/// One `$` reference in `text`: `${expression}` (anything but braces inside)
/// or `$name` (`[A-Za-z_][A-Za-z0-9_]*`), its `$` not right after a
/// backslash, as dotenv-expand's regex finds the first one.
fn find_reference(text: &str) -> Option<(usize, usize, &str)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' || (i > 0 && bytes[i - 1] == b'\\') {
            i += 1;
            continue;
        }
        if bytes.get(i + 1) == Some(&b'{') {
            let body = &text[i + 2..];
            if let Some(end) = body.find(['{', '}']) {
                if end > 0 && body.as_bytes()[end] == b'}' {
                    return Some((i, i + 2 + end + 1, &body[..end]));
                }
            }
        }
        let start = i + 1;
        let mut end = start;
        if end < bytes.len() && (bytes[end].is_ascii_alphabetic() || bytes[end] == b'_') {
            end += 1;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            return Some((i, end, &text[start..end]));
        }
        i += 1;
    }
    None
}

/// The first of `:+`, `+`, `:-`, `-` in `expression`, as the regex
/// `/(:\+|\+|:-|-)/` matches it: leftmost, the two-character form first.
fn operator(expression: &str) -> Option<&'static str> {
    let bytes = expression.as_bytes();
    for i in 0..bytes.len() {
        for op in [":+", "+", ":-", "-"] {
            if bytes[i..].starts_with(op.as_bytes()) {
                return Some(op);
            }
        }
    }
    None
}

/// JS `String.prototype.replace(string, string)`: the first occurrence of
/// `pattern` in `text` replaced, the replacement's `$$`, `$&`, `` $` `` and
/// `$'` meaning a dollar, the match, the text before it and after it (a `$1`
/// or `$<name>` stays as written: a string pattern has no groups).
fn js_replace_first(text: &str, pattern: &str, replacement: &str) -> String {
    let Some(at) = text.find(pattern) else {
        return text.to_string();
    };
    let (before, after) = (&text[..at], &text[at + pattern.len()..]);
    let mut out = String::with_capacity(text.len() + replacement.len());
    out.push_str(before);
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('$') => {
                chars.next();
                out.push('$');
            }
            Some('&') => {
                chars.next();
                out.push_str(pattern);
            }
            Some('`') => {
                chars.next();
                out.push_str(before);
            }
            Some('\'') => {
                chars.next();
                out.push_str(after);
            }
            _ => out.push('$'),
        }
    }
    out.push_str(after);
    out
}

/// dotenv-expand's `expandValue`: the references of `value`, each replaced
/// in turn (the first occurrence of its text, as JS `replace` does) and the
/// result searched again from its start, until none is left. A reference
/// names a key, with an optional operator: `${K:-d}` and `${K-d}` take `d`
/// when K is unset or empty, `${K:+y}` and `${K+y}` take `y` when K is set
/// and empty otherwise (the operator is the first of the four in the
/// expression, so `${K:-a-b}` defaults to `a-b`). The value of a key is the
/// process's, else the merged map's; an empty one counts as unset. A value
/// the expansion has already produced is not inserted again (the
/// self-reference check): the default stands in. Expansion stops early when
/// the result equals the map's value of the key just replaced (a reference
/// to a later, not yet expanded key stays as that key was written). Without
/// an operator the expression is split on the text `null` (JS `split(null)`),
/// so `${nullable}` reads the key `` with the default `able`.
fn expand_value(
    value: &str,
    process: &BTreeMap<String, String>,
    running: &[(String, String)],
) -> String {
    let lookup = |key: &str| -> Option<&str> {
        process.get(key).map(String::as_str).or_else(|| {
            running
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        })
    };
    let is_set = |key: &str| lookup(key).is_some_and(|v| !v.is_empty());
    let mut result = value.to_string();
    let mut seen: HashSet<String> = HashSet::new();
    let mut replacements = 0;
    while let Some((start, end, expression)) = find_reference(&result) {
        replacements += 1;
        if replacements > REPLACEMENT_CAP {
            break;
        }
        seen.insert(result.clone());
        let template = result[start..end].to_string();
        let expression = expression.to_string();
        let (key, default, candidate): (String, String, Option<String>) =
            match operator(&expression) {
                None => {
                    let mut parts = expression.split("null");
                    let key = parts.next().unwrap_or("").to_string();
                    let default = parts.collect::<Vec<_>>().join("null");
                    let candidate = lookup(&key).map(str::to_string);
                    (key, default, candidate)
                }
                Some(op) => {
                    let mut parts = expression.split(op);
                    let key = parts.next().unwrap_or("").to_string();
                    let rest = parts.collect::<Vec<_>>().join(op);
                    if op == ":+" || op == "+" {
                        let default = if is_set(&key) { rest } else { String::new() };
                        (key, default, None)
                    } else {
                        let candidate = lookup(&key).map(str::to_string);
                        (key, rest, candidate)
                    }
                }
            };
        let replacement = match candidate {
            Some(v) if !v.is_empty() && !seen.contains(&v) => v,
            _ => default,
        };
        if result.len() + replacement.len() > EXPANSION_CAP {
            crate::log_warn!(
                "env",
                "a .env value grew past {}KB through $ references and was truncated",
                EXPANSION_CAP / 1024
            );
            break;
        }
        result = js_replace_first(&result, &template, &replacement);
        if running.iter().any(|(k, v)| *k == key && *v == result) {
            break;
        }
    }
    result
}

/// The env files a mode loads from `dir`, in load order: Vite's
/// getEnvFilesForMode (`.env`, `.env.local`, `.env.[mode]`, `.env.[mode].local`).
pub fn env_files(dir: &Path, mode: &str) -> [std::path::PathBuf; 4] {
    [
        dir.join(".env"),
        dir.join(".env.local"),
        dir.join(format!(".env.{mode}")),
        dir.join(format!(".env.{mode}.local")),
    ]
}

/// Vite's loadEnv refusal of `--mode local` (env.ts): the mode names the
/// `.env.local` files, so it cannot be a mode. Err carries Vite's message.
pub fn check_mode(mode: &str) -> Result<(), String> {
    if mode == "local" {
        return Err(
            "\"local\" cannot be used as a mode name because it conflicts with \
             the .local postfix for .env files."
                .to_string(),
        );
    }
    Ok(())
}

/// What one root's `.env` files hold for a mode, as Vite's loadEnv reads
/// them: the variables after expansion, and the NODE_ENV they assign as
/// written, which Vite reads before expanding (env.ts sets
/// `VITE_USER_NODE_ENV` from `parsed.NODE_ENV` first, so `NODE_ENV=${A}` is
/// the literal `${A}` to it).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedEnv {
    /// The expanded variables, sorted by key.
    pub vars: Vec<(String, String)>,
    /// The files' `NODE_ENV` before expansion, if any assigns it.
    pub node_env: Option<String>,
}

/// [`env_files`] in order, tokenized and merged into one object (a later
/// file's value replaces an earlier one's in place, a new key joins at the
/// end), then expanded together against `env` (see [`expand`]); the
/// result sorted by key.
pub fn load_with(env: &Env, dir: &Path, mode: &str) -> Vec<(String, String)> {
    load_parsed_with(env, dir, mode).vars
}

/// [`load_with`] keeping the pre-expansion NODE_ENV alongside the expanded
/// variables (see [`LoadedEnv`]).
pub fn load_parsed_with(env: &Env, dir: &Path, mode: &str) -> LoadedEnv {
    let process: BTreeMap<String, String> = env
        .vars()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let mut parsed = merge_files(
        env_files(dir, mode)
            .iter()
            .filter_map(|file| std::fs::read_to_string(file).ok()),
    );
    let node_env = parsed
        .iter()
        .find(|(k, _)| k == "NODE_ENV")
        .map(|(_, v)| v.clone());
    expand(&mut parsed, &process);
    parsed.sort();
    LoadedEnv {
        vars: parsed,
        node_env,
    }
}

/// The files' assignments as one JS object (`Object.fromEntries` over every
/// file's entries in load order).
fn merge_files(files: impl Iterator<Item = String>) -> Vec<(String, String)> {
    let mut parsed: Vec<(String, String)> = Vec::new();
    for contents in files {
        for (k, v) in parse_env(&contents) {
            upsert(&mut parsed, k, v);
        }
    }
    js_object_order(parsed)
}

/// [`load_with`] against the process snapshot.
pub fn load(dir: &Path, mode: &str) -> Vec<(String, String)> {
    load_with(crate::get(), dir, mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn process(list: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs(list).into_iter().collect()
    }

    /// `parse_env` over `src` equals what `node:util.parseEnv` answered for it
    /// (node 24.21), as `[(key, value)]`.
    fn tokenizes(src: &str, expected: &[(&str, &str)]) {
        assert_eq!(parse_env(src), pairs(expected), "{src:?}");
    }

    // Every vector here is node 24's `util.parseEnv(src)` output.
    #[test]
    fn the_tokenizer_is_nodes_parse_env() {
        tokenizes("A=1#c", &[("A", "1")]);
        tokenizes("A=1 #c", &[("A", "1")]);
        tokenizes("A=b#c d#e", &[("A", "b")]);
        tokenizes("A=  spaced  ", &[("A", "spaced")]);
        tokenizes("export A=1", &[("A", "1")]);
        tokenizes("export A = 1 \n  B=  2  # c\n", &[("A", "1"), ("B", "2")]);
        tokenizes("export =1\nB=2", &[("B", "2"), ("export", "1")]);
        tokenizes("export\nB=2", &[("B", "2")]);
        tokenizes("A", &[]);
        tokenizes("A=", &[("A", "")]);
        tokenizes("A==b", &[("A", "=b")]);
        tokenizes("A=#comment\nB=1", &[("A", ""), ("B", "1")]);
        tokenizes("A= #c\nB=1", &[("A", ""), ("B", "1")]);
        tokenizes("=1\nB=2", &[("B", "2")]);
        tokenizes("A=1\nB\nC=3", &[("A", "1"), ("C", "3")]);
        tokenizes("A=1\n  \n\t#x\nC=3", &[("A", "1"), ("C", "3")]);
        tokenizes("#c\n\n A=1", &[("A", "1")]);
        tokenizes("  A = 1 \r\nB=2\r\n", &[("A", "1"), ("B", "2")]);
        tokenizes("A=1 \t\nB=2", &[("A", "1"), ("B", "2")]);
        tokenizes("K E Y=1", &[("K E Y", "1")]);
        tokenizes("A=1\nA=2", &[("A", "2")]);
        tokenizes("A=1\nB=2\nA=3", &[("A", "3"), ("B", "2")]);
        // Sorted by key, as node's map store answers them; array-index keys
        // first, as the JS object orders its properties.
        tokenizes(
            "B=1\nA=2\n10=x\n2=y\n_=4\na=5\n01=z\nZ=6\nb=7",
            &[
                ("2", "y"),
                ("10", "x"),
                ("01", "z"),
                ("A", "2"),
                ("B", "1"),
                ("Z", "6"),
                ("_", "4"),
                ("a", "5"),
                ("b", "7"),
            ],
        );
        tokenizes(
            "X=1\nS=x$X\nA=${S}\n",
            &[("A", "${S}"), ("S", "x$X"), ("X", "1")],
        );
        // Double quotes: the first `"` closes, `\n` (two characters) is a
        // newline and nothing else is unescaped, the rest of the line goes.
        tokenizes("A=\"l1\\nl2\"", &[("A", "l1\nl2")]);
        tokenizes("A=\"a\\\\nb\"", &[("A", "a\\\nb")]);
        tokenizes("A=\"tab\\tx\"", &[("A", "tab\\tx")]);
        tokenizes("A=\"multi\nline\"", &[("A", "multi\nline")]);
        tokenizes("A=\"a\n#not comment\nb\"", &[("A", "a\n#not comment\nb")]);
        tokenizes("A=\"\n\"", &[("A", "\n")]);
        tokenizes("A=\"\\n\"", &[("A", "\n")]);
        tokenizes("A=\"\"\nB=''", &[("A", ""), ("B", "")]);
        tokenizes("A=\"a\\\"b\"\nB=1", &[("A", "a\\"), ("B", "1")]);
        tokenizes("A=\"x\\\\\"", &[("A", "x\\\\")]);
        tokenizes("A=\"a\" trailing #x\nB=2", &[("A", "a"), ("B", "2")]);
        tokenizes("A=\"a\"b\nC=1", &[("A", "a"), ("C", "1")]);
        tokenizes("A=\"a\"\"b\"", &[("A", "a")]);
        tokenizes("A=\"a\"#c", &[("A", "a")]);
        tokenizes(
            "A=\"a # b\"\nB='c # d'\nC=e # f\n",
            &[("A", "a # b"), ("B", "c # d"), ("C", "e")],
        );
        tokenizes("A=  \"q\"  \nB=1", &[("A", "q"), ("B", "1")]);
        tokenizes("A=\"\"x\nB=1", &[("A", ""), ("B", "1")]);
        // Single quotes and backticks: verbatim, across lines.
        tokenizes("A='it's'\nB=2", &[("A", "it"), ("B", "2")]);
        tokenizes("A='a\\nb'", &[("A", "a\\nb")]);
        tokenizes("A='a\n#x\nb'", &[("A", "a\n#x\nb")]);
        tokenizes("A=`t\nq`\nB=2", &[("A", "t\nq"), ("B", "2")]);
        tokenizes("A=`a\\nb`", &[("A", "a\\nb")]);
        tokenizes("A=''x\nB=1", &[("A", ""), ("B", "1")]);
        // A quote that never closes: the line as written.
        tokenizes(
            "A=\"unterminated\nB=2",
            &[("A", "\"unterminated"), ("B", "2")],
        );
        tokenizes("A=\"unterminated at eof", &[("A", "\"unterminated at eof")]);
        tokenizes("A=\"a #c\nB=1", &[("A", "\"a #c"), ("B", "1")]);
        tokenizes("A='a #c\nB=1", &[("A", "'a #c"), ("B", "1")]);
        // No expansion and no `\$` unescaping in the tokenizer.
        tokenizes("A=$B\nB=2", &[("A", "$B"), ("B", "2")]);
        tokenizes("A=a\\$b", &[("A", "a\\$b")]);
        tokenizes("A=b\\$c", &[("A", "b\\$c")]);
    }

    /// `expand` over the files' merged assignments equals what Vite 8.4's
    /// `loadEnv(mode, dir, "")` answered (dotenv-expand v13 inlined), before
    /// its final process-environment override, which `with_process_env`
    /// layers on in oj. `files` are the `.env*` files' bodies in load order.
    fn expands(files: &[&str], process_vars: &[(&str, &str)], expected: &[(&str, &str)]) {
        let mut parsed = merge_files(files.iter().map(|f| f.to_string()));
        expand(&mut parsed, &process(process_vars));
        let mut expected = pairs(expected);
        expected.sort();
        parsed.sort();
        assert_eq!(parsed, expected, "{files:?} with {process_vars:?}");
    }

    // Every vector here is Vite 8.4.0-beta.1's loadEnv output.
    #[test]
    fn expansion_is_dotenv_expands() {
        expands(
            &["A=1\nB=${A}x\nC=${MISSING:-def}\nD=${MISSING-def2}\nE=${A:+yes}\nF=${MISSING:+yes}\nG=${A+plus}\nH=$A$A\nI=${EMPTY:-e}\nEMPTY=\nJ=${EMPTY:-e2}\nK=${EMPTY-e3}\n"],
            &[],
            &[
                ("A", "1"),
                ("B", "1x"),
                ("C", "def"),
                ("D", "def2"),
                ("E", "yes"),
                ("F", ""),
                ("G", "plus"),
                ("H", "11"),
                ("I", "e"),
                ("EMPTY", ""),
                ("J", "e2"),
                ("K", "e3"),
            ],
        );
        expands(
            &["A=${E:-d}\nB=${E-d}\nC=${E:+y}\nD=${E+y}\n"],
            &[("E", "")],
            &[("A", "d"), ("B", "d"), ("C", ""), ("D", "")],
        );
        expands(
            &["A=1\nB=${A:+}\nC=${A+}\nD=${A:+x+y}\nE=${A-x-y}\n"],
            &[],
            &[("A", "1"), ("B", ""), ("C", ""), ("D", "x+y"), ("E", "1")],
        );
        expands(
            &["A=${M:-http://x:1}\nB=${M-a-b}\nC=${M:+a:b}\n"],
            &[],
            &[("A", "http://x:1"), ("B", "a-b"), ("C", "")],
        );
        expands(
            &["A=${M+p:-d}\nB=${M:-d+p}\n"],
            &[],
            &[("A", ""), ("B", "d+p")],
        );
        expands(&["A=${:-d}\nB=${-d}\n"], &[], &[("A", "d"), ("B", "d")]);
        expands(
            &["A=1\nB=${M:-$A}\nC=${M:-${A}}\n"],
            &[],
            &[("A", "1"), ("B", "1"), ("C", "1")],
        );
        expands(
            &["A=${M:-}\nB=${M-}\nC=${A:-fallback}\n"],
            &[],
            &[("A", ""), ("B", ""), ("C", "fallback")],
        );
        expands(&["A=\"${M:-l1\\nl2}\"\n"], &[], &[("A", "l1\nl2")]);
        // Unbraced references: an identifier, nothing else.
        expands(
            &["A=1\nB=$A.$A-$A_x $A9\nC=$1\nD=$\nE=$$A\n"],
            &[],
            &[
                ("A", "1"),
                ("B", "1.1- "),
                ("C", "$1"),
                ("D", "$"),
                ("E", "$1"),
            ],
        );
        expands(
            &["A=1\nB=$A{x}\nC=$A}\n"],
            &[],
            &[("A", "1"), ("B", "1{x}"), ("C", "1}")],
        );
        expands(&["A=1\nB=${${A}}\n"], &[], &[("A", "1"), ("B", "")]);
        expands(
            &["A=1\nB=$A:-x\nC=$A-x\n"],
            &[],
            &[("A", "1"), ("B", "1:-x"), ("C", "1-x")],
        );
        // Quotes are gone by the time expansion runs: single quotes expand.
        expands(
            &["A=1\nB='$A'\nC='${A}'\n"],
            &[],
            &[("A", "1"), ("B", "1"), ("C", "1")],
        );
        expands(
            &["A=1\nB=\"l1\\nl2 ${A}\"\nC=\"m1\nm2 $A\"\n"],
            &[],
            &[("A", "1"), ("B", "l1\nl2 1"), ("C", "m1\nm2 1")],
        );
        expands(
            &["A=1\nB=`v ${A} #x`\n"],
            &[],
            &[("A", "1"), ("B", "v 1 #x")],
        );
        // Escapes: `\$` holds a reference back, then becomes `$`.
        expands(
            &["A=a\\$b\nB=\\${A}\nC=\"\\$lit\"\n"],
            &[],
            &[("A", "a$b"), ("B", "${A}"), ("C", "$lit")],
        );
        // JS `replace` takes the FIRST occurrence of the matched text, an
        // escaped one included.
        expands(
            &["A=\\${X} ${X}\nB=\\$X $X\n"],
            &[("X", "1")],
            &[("A", "\\1 1"), ("B", "\\1 1")],
        );
        // Every value sees the whole map: later keys as written, and the
        // expansion stops once the result is the referenced key's value.
        expands(&["A=${B}\nB=2\n"], &[], &[("A", "2"), ("B", "2")]);
        expands(
            &["A=${B}\nB=${C}\nC=end\nD=${A}\n"],
            &[],
            &[("A", "${C}"), ("B", "end"), ("C", "end"), ("D", "${C}")],
        );
        // Keys expand in the object's order (sorted per file): A goes
        // before S, sees S as written, and stops there.
        expands(
            &["X=1\nS=$X\nA=${S}\n"],
            &[],
            &[("X", "1"), ("S", "1"), ("A", "$X")],
        );
        expands(
            &["X=1\nS=x$X\nA=${S}\nB=${A}\n"],
            &[],
            &[("X", "1"), ("S", "x1"), ("A", "x$X"), ("B", "x$X")],
        );
        expands(
            &["X=1\nS=1\nA=${S}\n"],
            &[],
            &[("X", "1"), ("S", "1"), ("A", "1")],
        );
        expands(
            &["A=1\nB=${A}x\nC=${B}\n"],
            &[],
            &[("A", "1"), ("B", "1x"), ("C", "1x")],
        );
        // Self references: the default stands in.
        expands(&["A=${A}\nB=x${B}y\n"], &[], &[("A", ""), ("B", "xy")]);
        expands(
            &["A=${A:-d}\nB=x${B:-d}\n"],
            &[],
            &[("A", "d"), ("B", "xd")],
        );
        // The process environment wins in a lookup, and a key the process
        // sets to something else is the process's value outright.
        expands(
            &["P=file\nQ=${P}\n"],
            &[("P", "shell")],
            &[("P", "shell"), ("Q", "shell")],
        );
        expands(&["R=${SHELLV}-x\n"], &[("SHELLV", "s")], &[("R", "s-x")]);
        expands(
            &["A=same\nB=${A}\n"],
            &[("A", "same")],
            &[("A", "same"), ("B", "same")],
        );
        expands(
            &["PATHX=${PATHX}:more\n"],
            &[("PATHX", "/bin")],
            &[("PATHX", "/bin")],
        );
        // An empty process value neither overrides the file's (loadEnv's own
        // final pass does that, oj's with_process_env) nor counts as set.
        expands(
            &["A=file\nB=${A}\n"],
            &[("A", "")],
            &[("A", "file"), ("B", "")],
        );
        expands(&["A=${X}\n"], &[("A", "${X}"), ("X", "1")], &[("A", "1")]);
        expands(&["A=${S}\n"], &[("S", "$X")], &[("A", "")]);
        // JS replacement patterns in the inserted value.
        expands(
            &["A=$$\nC=${T}x\nE=${V}\n"],
            &[("T", "a$$b"), ("V", "$1$$")],
            &[("A", "$$"), ("C", "a"), ("E", "$1$")],
        );
        expands(&["D=${U}\n"], &[("U", "$`$'")], &[("D", "")]);
        // `split(null)` splits on the text "null".
        expands(
            &["nullable=1\nA=${nullable}\nB=$nullable\nC=${annulled:-d}\n"],
            &[],
            &[("nullable", "1"), ("A", "able"), ("B", "able"), ("C", "d")],
        );
        // Files merge before expansion: a later file's value replaces an
        // earlier one's in place, and every value expands against the merge.
        expands(
            &["A=base\nB=${A}\n", "A=local\nC=${A}\nD=${B}\n", "E=${C}\n"],
            &[],
            &[
                ("A", "local"),
                ("B", "local"),
                ("C", "local"),
                ("D", "local"),
                ("E", "local"),
            ],
        );
        expands(
            &["A=${B}\nB=first\n", "B=second\n"],
            &[],
            &[("A", "second"), ("B", "second")],
        );
        expands(
            &["A=1\nB=2\n", "B=${A}3\nA=${B}\n"],
            &[],
            &[("A", "${A}3"), ("B", "3")],
        );
        expands(&["A=1", "A=2", "A=3", "A=4"], &[], &[("A", "4")]);
        expands(
            &["A=aa\nB=$A$A$A\nC=${B}${B}\n"],
            &[],
            &[("A", "aa"), ("B", "aaaaaa"), ("C", "aaaaaaaaaaaa")],
        );
        expands(&["A=1\r\nB=${A}\r\n"], &[], &[("A", "1"), ("B", "1")]);
    }

    // dotenv-expand never returns on these; oj stops.
    #[test]
    fn what_hangs_dotenv_expand_ends_here() {
        let mut parsed = pairs(&[("A", "x$B"), ("S", "${T}")]);
        expand(&mut parsed, &process(&[("B", "$B"), ("T", "$&")]));
        assert_eq!(parsed[0].1, "x$B");
        assert_eq!(parsed[1].1, "${T}");
        let mut bomb = pairs(&[("A", &"a".repeat(1000))]);
        let mut value = String::new();
        for _ in 0..200 {
            value.push_str("$A");
        }
        bomb.push(("B".to_string(), value));
        bomb.push((
            "C".to_string(),
            "${B}${B}${B}${B}${B}${B}${B}${B}".to_string(),
        ));
        expand(&mut bomb, &BTreeMap::new());
        assert!(bomb[2].1.len() <= EXPANSION_CAP + 8 * 200_000);
    }

    #[test]
    fn js_replace_first_follows_the_spec() {
        assert_eq!(js_replace_first("a${X}b${X}", "${X}", "1"), "a1b${X}");
        assert_eq!(js_replace_first("a${X}b", "${X}", "$$"), "a$b");
        assert_eq!(js_replace_first("a${X}b", "${X}", "<$&>"), "a<${X}>b");
        assert_eq!(js_replace_first("a${X}b", "${X}", "$`"), "aab");
        assert_eq!(js_replace_first("a${X}b", "${X}", "$'"), "abb");
        assert_eq!(js_replace_first("a${X}b", "${X}", "$1$<n>$"), "a$1$<n>$b");
        assert_eq!(js_replace_first("abc", "zz", "1"), "abc");
    }

    #[test]
    fn env_files_follow_vites_order() {
        let files = env_files(Path::new("/app"), "production");
        assert_eq!(
            files
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            [
                "/app/.env",
                "/app/.env.local",
                "/app/.env.production",
                "/app/.env.production.local"
            ]
        );
    }
}
