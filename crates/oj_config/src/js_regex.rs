//! A RegExp as it crosses the config boundary. JSON has no RegExp, so the
//! config evaluator and the extractors write one as an object holding its
//! source and flags: `{ "__oj_regex__": source, "flags": flags }` (the
//! config loader and vite-extract's option bags), `{ "$regex": source,
//! "flags": flags }` (the plugin host's facts) or `{ "regex": source,
//! "flags": flags }` (vite-extract's `ssr` and `resolve` lists). Older
//! writers left `flags` out; that reads as no flags.

/// The `(source, flags)` of a RegExp marker object, in any of the shapes
/// above; None for anything else. A consumer that compiles it should honour
/// the flags (rolldown's `HybridRegex::with_flags(source, flags)`), or at
/// least [`inline_flags`] for the Rust `regex` crate: `/^@scope\//i` must
/// match case-insensitively.
pub fn js_regex_of(v: &serde_json::Value) -> Option<(String, String)> {
    let o = v.as_object()?;
    let source = ["__oj_regex__", "$regex", "regex"]
        .iter()
        .find_map(|key| o.get(*key))?
        .as_str()?;
    let flags = o.get("flags").and_then(|f| f.as_str()).unwrap_or("");
    Some((source.to_string(), flags.to_string()))
}

/// `source` with the flags the Rust `regex` crate can take spelled inline
/// (`(?i)`, `(?m)`, `(?s)`); `g`, `y`, `d`, `u` and `v` change how a match is
/// searched for or how the source is parsed, not what it matches, and are
/// left out.
pub fn inline_flags(source: &str, flags: &str) -> String {
    let inline: String = flags
        .chars()
        .filter(|c| matches!(c, 'i' | 'm' | 's'))
        .collect();
    if inline.is_empty() {
        source.to_string()
    } else {
        format!("(?{inline}){source}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_marker_shape_reads_with_and_without_flags() {
        let read = |j: serde_json::Value| js_regex_of(&j);
        assert_eq!(
            read(serde_json::json!({ "__oj_regex__": "^@scope\\/", "flags": "i" })),
            Some(("^@scope\\/".to_string(), "i".to_string()))
        );
        assert_eq!(
            read(serde_json::json!({ "__oj_regex__": "^@scope\\/" })),
            Some(("^@scope\\/".to_string(), String::new())),
            "the old shape without flags still reads"
        );
        assert_eq!(
            read(serde_json::json!({ "$regex": "^node:", "flags": "g" })),
            Some(("^node:".to_string(), "g".to_string()))
        );
        assert_eq!(
            read(serde_json::json!({ "regex": "^@tanstack/", "flags": "" })),
            Some(("^@tanstack/".to_string(), String::new()))
        );
        assert_eq!(
            read(serde_json::json!({ "regex": "^@tanstack/" })),
            Some(("^@tanstack/".to_string(), String::new()))
        );
        assert_eq!(read(serde_json::json!("^@scope/")), None);
        assert_eq!(read(serde_json::json!({ "find": "^@" })), None);
        assert_eq!(
            read(serde_json::json!({ "__oj_regex__": 1 })),
            None,
            "a non-string source is no regex"
        );
        assert_eq!(
            read(serde_json::json!({ "__oj_regex__": "a", "flags": 1 })),
            Some(("a".to_string(), String::new())),
            "non-string flags read as none"
        );
    }

    #[test]
    fn inline_flags_keep_only_what_changes_a_match() {
        assert_eq!(inline_flags("^a$", ""), "^a$");
        assert_eq!(inline_flags("^a$", "i"), "(?i)^a$");
        assert_eq!(inline_flags("^a$", "gimsuy"), "(?ims)^a$");
        assert_eq!(inline_flags("^a$", "gu"), "^a$");
        let re = regex::Regex::new(&inline_flags("^@Scope/", "i")).unwrap();
        assert!(re.is_match("@scope/ui"));
    }
}
