// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Node's `path` module, the POSIX half, on strings: the generator computes
//! every path as a string, and its results (import specifiers, variable
//! names) depend on exactly how `path.relative`, `path.join` and friends
//! spell theirs.

/// `path.normalize` for a POSIX path: `.` and `..` segments resolved, repeated
/// slashes collapsed, a trailing slash kept, `""` becoming `"."`.
pub fn normalize(p: &str) -> String {
    if p.is_empty() {
        return ".".to_string();
    }
    let absolute = p.starts_with('/');
    let trailing = p.ends_with('/');
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if matches!(out.last(), Some(&s) if s != "..") {
                    out.pop();
                } else if !absolute {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    let mut s = out.join("/");
    if s.is_empty() {
        return if absolute {
            "/".to_string()
        } else if trailing {
            "./".to_string()
        } else {
            ".".to_string()
        };
    }
    if trailing {
        s.push('/');
    }
    if absolute { format!("/{s}") } else { s }
}

/// `path.join(...)`: the non-empty parts joined and normalized.
pub fn join(parts: &[&str]) -> String {
    let joined: Vec<&str> = parts.iter().copied().filter(|p| !p.is_empty()).collect();
    if joined.is_empty() {
        return ".".to_string();
    }
    normalize(&joined.join("/"))
}

/// `path.resolve(base, p)` with `base` absolute: `p` as given when absolute,
/// else under `base`; normalized, without a trailing slash.
pub fn resolve(base: &str, p: &str) -> String {
    let joined = if p.starts_with('/') {
        p.to_string()
    } else {
        format!("{base}/{p}")
    };
    let n = normalize(&joined);
    if n.len() > 1 && n.ends_with('/') {
        n[..n.len() - 1].to_string()
    } else {
        n
    }
}

/// `path.relative(from, to)` for two absolute paths.
pub fn relative(from: &str, to: &str) -> String {
    let from = resolve("/", from);
    let to = resolve("/", to);
    if from == to {
        return String::new();
    }
    let f: Vec<&str> = from.split('/').filter(|s| !s.is_empty()).collect();
    let t: Vec<&str> = to.split('/').filter(|s| !s.is_empty()).collect();
    let common = f.iter().zip(t.iter()).take_while(|(a, b)| a == b).count();
    let mut out: Vec<&str> = vec![".."; f.len() - common];
    out.extend_from_slice(&t[common..]);
    out.join("/")
}

/// `path.dirname`.
pub fn dirname(p: &str) -> String {
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() {
        return if p.starts_with('/') { "/" } else { "." }.to_string();
    }
    match trimmed.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(i) => trimmed[..i].trim_end_matches('/').to_string(),
    }
}

/// `path.basename`.
pub fn basename(p: &str) -> &str {
    let trimmed = p.trim_end_matches('/');
    match trimmed.rfind('/') {
        None => trimmed,
        Some(i) => &trimmed[i + 1..],
    }
}

/// `path.parse(p).name`: the base name without its extension; a leading dot
/// alone is no extension.
pub fn stem(p: &str) -> &str {
    let base = basename(p);
    match base.rfind('.') {
        Some(i) if i > 0 => &base[..i],
        _ => base,
    }
}

/// The generator's `removeExt`: the text up to the last dot anywhere in the
/// path (the whole path when there is none), or that text with
/// `add_extensions` in place of the extension.
pub fn remove_ext(d: &str, add_extensions: &AddExtensions) -> String {
    match add_extensions {
        AddExtensions::Ext(ext) => match d.rfind('.') {
            None => d.to_string(),
            Some(i) => format!("{}{}", &d[..i], ext),
        },
        AddExtensions::Keep => d.to_string(),
        AddExtensions::Strip => match d.rfind('.') {
            Some(i) if i > 0 => d[..i].to_string(),
            _ => d.to_string(),
        },
    }
}

/// `addExtensions`: `false` strips, `true` keeps, a string replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddExtensions {
    Strip,
    Keep,
    Ext(String),
}

/// `cleanPath`: runs of slashes collapsed.
pub fn clean_path(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    let mut prev_slash = false;
    for c in p.chars() {
        if c == '/' {
            if !prev_slash {
                out.push(c);
            }
            prev_slash = true;
        } else {
            out.push(c);
            prev_slash = false;
        }
    }
    out
}

/// `trimPathLeft`: leading slashes removed, `/` kept.
pub fn trim_path_left(p: &str) -> &str {
    if p == "/" {
        p
    } else {
        p.trim_start_matches('/')
    }
}

pub fn remove_leading_slash(p: &str) -> &str {
    p.strip_prefix('/').unwrap_or(p)
}

pub fn remove_trailing_slash(p: &str) -> &str {
    p.strip_suffix('/').unwrap_or(p)
}

/// `removeGroups`: `(group)` segments, with the slash after them, removed.
pub fn remove_groups(s: &str) -> String {
    // /\([^/]+\)\/?/g
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'('
            && let Some(close) = b[i + 1..].iter().position(|&c| c == b')' || c == b'/')
        {
            let j = i + 1 + close;
            if b[j] == b')' && close > 0 {
                i = j + 1;
                if i < b.len() && b[i] == b'/' {
                    i += 1;
                }
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// `removeLayoutSegments`: segments starting with `_` dropped.
pub fn remove_layout_segments(route_path: &str) -> String {
    route_path
        .split('/')
        .filter(|s| !s.starts_with('_'))
        .collect::<Vec<_>>()
        .join("/")
}

/// `removeUnderscores`: `_` at either end of the path or of a segment
/// removed (`(^_|_$)` then `(\/_|_\/)` to `/`).
pub fn remove_underscores(s: &str) -> String {
    let mut r = s.to_string();
    // /(^_|_$)/gi : both ends, each once.
    if let Some(x) = r.strip_prefix('_') {
        r = x.to_string();
    }
    if let Some(x) = r.strip_suffix('_') {
        r = x.to_string();
    }
    // /(\/_|_\/)/gi : left to right, non-overlapping.
    let mut out = String::with_capacity(r.len());
    let b = r.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if i + 1 < b.len()
            && ((b[i] == b'/' && b[i + 1] == b'_') || (b[i] == b'_' && b[i + 1] == b'/'))
        {
            out.push('/');
            i += 2;
        } else {
            let ch = r[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

pub fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
    }
}

/// `toVariableSafeChar` for one UTF-16 code unit: the package walks a
/// segment by `segment[j]`, so a character outside the BMP is two units,
/// each its own `Char<unit>`.
fn to_variable_safe_unit(unit: u16, out: &mut String) {
    match char::from_u32(u32::from(unit)) {
        Some(ch) if ch.is_ascii_alphanumeric() || ch == '_' => out.push(ch),
        Some('.') => out.push_str("Dot"),
        Some('-') => out.push_str("Dash"),
        Some('@') => out.push_str("At"),
        Some('(' | ')' | ' ') => {}
        _ => out.push_str(&format!("Char{unit}")),
    }
}

/// `routePathToVariable`.
pub fn route_path_to_variable(route_path: &str) -> String {
    let cleaned = remove_underscores(route_path);
    if cleaned.is_empty() {
        return String::new();
    }
    let s = cleaned
        .replace("/$/", "/splat/")
        .replace_trailing_splat()
        .replace("${$}", "splat")
        .replace('$', "");
    let parts: Vec<&str> = s.split(['/', '-']).collect();
    let mut result = String::new();
    for (i, part) in parts.iter().enumerate() {
        let segment = if i > 0 {
            capitalize(part)
        } else {
            part.to_string()
        };
        for unit in segment.encode_utf16() {
            to_variable_safe_unit(unit, &mut result);
        }
    }
    if result.starts_with(|c: char| c.is_ascii_digit()) {
        format!("R{result}")
    } else {
        result
    }
}

trait TrailingSplat {
    fn replace_trailing_splat(self) -> String;
}

impl TrailingSplat for String {
    /// `/\$$/g`: one `$` at the very end.
    fn replace_trailing_splat(self) -> String {
        match self.strip_suffix('$') {
            Some(s) => format!("{s}splat"),
            None => self,
        }
    }
}

/// `countRoutePathSegments`: non-empty segments.
pub fn count_route_path_segments(route_path: &str) -> usize {
    route_path.split('/').filter(|s| !s.is_empty()).count()
}

/// `countSlashSeparatedParts`: slashes plus one.
pub fn count_slash_separated_parts(path: &str) -> usize {
    path.matches('/').count() + 1
}

/// `removeLastSegmentFromPath`.
pub fn remove_last_segment_from_path(route_path: &str) -> String {
    let mut segs: Vec<&str> = route_path.split('/').collect();
    segs.pop();
    segs.join("/")
}

/// JS `String.prototype.replace(string, '')`: the first occurrence removed.
pub fn replace_first(s: &str, pat: &str, with: &str) -> String {
    if pat.is_empty() {
        return format!("{with}{s}");
    }
    match s.find(pat) {
        Some(i) => format!("{}{}{}", &s[..i], with, &s[i + pat.len()..]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_paths() {
        assert_eq!(relative("/a/b", "/a/b/c/d.ts"), "c/d.ts");
        assert_eq!(
            relative("/a/b/src", "/a/b/src/routes/x.tsx"),
            "routes/x.tsx"
        );
        assert_eq!(relative("/a/b/src", "/a/c.ts"), "../../c.ts");
        assert_eq!(join(&["./", "foo.tsx"]), "foo.tsx");
        assert_eq!(join(&["sub", "foo.tsx"]), "sub/foo.tsx");
        assert_eq!(join(&["", "x"]), "x");
        assert_eq!(dirname("/a/b/c.ts"), "/a/b");
        assert_eq!(dirname("c.ts"), ".");
        assert_eq!(stem("a.b.tsx"), "a.b");
        assert_eq!(stem(".foo"), ".foo");
        assert_eq!(resolve("/r", "../x"), "/x");
        assert_eq!(resolve("/r", "./routes"), "/r/routes");
        assert_eq!(normalize("a/./b/../c/"), "a/c/");
    }

    #[test]
    fn variables() {
        assert_eq!(route_path_to_variable("/index"), "Index");
        assert_eq!(route_path_to_variable("/posts/$postId"), "PostsPostId");
        assert_eq!(route_path_to_variable("/_layout/a-b"), "LayoutAB");
        assert_eq!(route_path_to_variable("/a.b"), "ADotb");
        assert_eq!(route_path_to_variable("/files/$"), "FilesSplat");
        assert_eq!(route_path_to_variable("/123"), "R123");
        assert_eq!(route_path_to_variable("/(group)/x.y"), "groupXDoty");
        assert_eq!(route_path_to_variable("index.tsx"), "indexDottsx");
        // A character outside the BMP is two UTF-16 units, one `Char` each.
        assert_eq!(route_path_to_variable("/\u{1F600}"), "Char55357Char56832");
        assert_eq!(route_path_to_variable("/caf\u{E9}"), "CafChar233");
        assert_eq!(remove_groups("/(a)/b/(c)"), "/b/");
        assert_eq!(remove_underscores("/_a/b_/c"), "/a/b/c");
    }
}
