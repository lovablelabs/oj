// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The route node (`types.ts`) and the route path arithmetic around it
//! (`utils.ts`): bracket escapes, the per-segment escape metadata, pathless
//! segments, the paths inferred for the type declarations.

use std::collections::BTreeSet;

use crate::paths::{clean_path, remove_groups, remove_layout_segments, remove_underscores};
use crate::{Error, Result};

pub const ROOT_PATH_ID: &str = "__root";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsRouteType {
    Root,
    Static,
    Layout,
    PathlessLayout,
    Lazy,
    Loader,
    Component,
    PendingComponent,
    ErrorComponent,
    NotFoundComponent,
}

impl FsRouteType {
    /// A route piece: a file merged into its route, never a parent.
    pub fn is_piece(self) -> bool {
        matches!(
            self,
            FsRouteType::Lazy
                | FsRouteType::Loader
                | FsRouteType::Component
                | FsRouteType::PendingComponent
                | FsRouteType::ErrorComponent
                | FsRouteType::NotFoundComponent
        )
    }
}

/// `RoutePathSegmentMetadata`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SegmentMeta {
    pub literal_leading_underscore: bool,
    pub literal_trailing_underscore: bool,
}

impl SegmentMeta {
    pub fn is_some(self) -> bool {
        self.literal_leading_underscore || self.literal_trailing_underscore
    }
}

/// `Array<RoutePathSegmentMetadata | undefined> | undefined`, indexed by
/// slash-separated part.
pub type SegmentMetas = Option<Vec<Option<SegmentMeta>>>;

pub type NodeId = usize;

#[derive(Clone, Debug)]
pub struct RouteNode {
    pub file_path: String,
    pub full_path: String,
    pub variable_name: String,
    pub fs_route_type: FsRouteType,
    pub route_path: Option<String>,
    pub original_route_path: Option<String>,
    pub cleaned_path: Option<String>,
    pub path: Option<String>,
    pub is_non_path: bool,
    pub is_virtual: bool,
    pub children: Option<Vec<NodeId>>,
    pub parent: Option<NodeId>,
    pub create_file_route_props: Option<BTreeSet<String>>,
    pub virtual_parent_route_path: Option<String>,
    pub segment_metas: SegmentMetas,
}

impl RouteNode {
    pub fn new(file_path: String, full_path: String) -> RouteNode {
        RouteNode {
            file_path,
            full_path,
            variable_name: String::new(),
            fs_route_type: FsRouteType::Static,
            route_path: None,
            original_route_path: None,
            cleaned_path: None,
            path: None,
            is_non_path: false,
            is_virtual: false,
            children: None,
            parent: None,
            create_file_route_props: None,
            virtual_parent_route_path: None,
            segment_metas: None,
        }
    }

    pub fn route_path(&self) -> &str {
        self.route_path.as_deref().unwrap_or("")
    }

    pub fn has_children(&self) -> bool {
        self.children.as_ref().is_some_and(|c| !c.is_empty())
    }
}

/// `getResolvedRouteNodeVariableName`.
pub fn resolved_variable_name(node: &RouteNode) -> String {
    if node.has_children() {
        format!("{}RouteWithChildren", node.variable_name)
    } else {
        format!("{}Route", node.variable_name)
    }
}

const DISALLOWED_ESCAPE_CHARS: [&str; 12] =
    ["/", "\\", "?", "#", ":", "*", "<", ">", "|", "!", "$", "%"];

/// The bracket groups of a segment (`/\[(.*?)\]/g`), as (start, end, content).
fn bracket_groups(part: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let b = part.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'['
            && let Some(close) = part[i + 1..].find(']')
        {
            let end = i + 1 + close + 1;
            out.push((i, end, &part[i + 1..end - 1]));
            i = end;
            continue;
        }
        i += 1;
    }
    out
}

pub struct InitialRoutePath {
    pub route_path: String,
    pub original_route_path: String,
}

fn determine_initial_route_path_from_parts(
    route_path: &str,
    parts: &[&str],
) -> Result<InitialRoutePath> {
    let joined = clean_path(&parts.join("/"));
    let original_route_path = clean_path(&format!("/{joined}"));
    let mut escaped_parts = Vec::with_capacity(parts.len());
    for part in parts {
        let mut out = String::with_capacity(part.len());
        let mut last = 0;
        for (start, end, content) in bracket_groups(part) {
            if DISALLOWED_ESCAPE_CHARS.contains(&content) {
                return Err(Error::Route(format!(
                    "Error: Disallowed character \"{content}\" found in square brackets in route path \"{route_path}\".\nYou cannot use any of the following characters in square brackets: {}\nPlease remove and/or replace them.",
                    DISALLOWED_ESCAPE_CHARS.join(", ")
                )));
            }
            out.push_str(&part[last..start]);
            out.push_str(content);
            last = end;
        }
        out.push_str(&part[last..]);
        escaped_parts.push(out);
    }
    let final_path = clean_path(&format!("/{}", escaped_parts.join("/")));
    Ok(InitialRoutePath {
        route_path: final_path,
        original_route_path,
    })
}

/// `determineInitialRoutePath`: the dot-delimited flat-file convention
/// (`a.b` is `a/b`, `[.]` stays a dot), brackets resolved.
pub fn determine_initial_route_path(route_path: &str) -> Result<InitialRoutePath> {
    // split on /(?<!\[)\.(?!\])/
    let b = route_path.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    for i in 0..b.len() {
        if b[i] == b'.' {
            let prev_bracket = i > 0 && b[i - 1] == b'[';
            let next_bracket = i + 1 < b.len() && b[i + 1] == b']';
            if !prev_bracket && !next_bracket {
                parts.push(&route_path[start..i]);
                start = i + 1;
            }
        }
    }
    parts.push(&route_path[start..]);
    determine_initial_route_path_from_parts(route_path, &parts)
}

/// `determineInitialRoutePathFromExplicitPath`: brackets resolved, dots
/// left alone.
pub fn determine_initial_route_path_from_explicit_path(
    route_path: &str,
) -> Result<InitialRoutePath> {
    determine_initial_route_path_from_parts(route_path, &[route_path])
}

fn is_fully_escaped_segment(seg: &str) -> bool {
    seg.starts_with('[')
        && seg.ends_with(']')
        && seg.len() >= 2
        && !seg[1..seg.len() - 1].contains('[')
        && !seg[1..seg.len() - 1].contains(']')
}

/// `hasEscapedLeadingUnderscore`.
pub fn has_escaped_leading_underscore(seg: &str) -> bool {
    seg.starts_with("[_]") || (seg.starts_with("[_") && is_fully_escaped_segment(seg))
}

/// `hasEscapedTrailingUnderscore`.
pub fn has_escaped_trailing_underscore(seg: &str) -> bool {
    seg.ends_with("[_]") || (seg.ends_with("_]") && is_fully_escaped_segment(seg))
}

/// `isFullyEscapedSegment` as `getRouteMeta` spells it.
pub fn has_fully_escaped_segment(original_route_path: &str) -> bool {
    original_route_path
        .split('/')
        .filter(|s| !s.is_empty())
        .any(is_fully_escaped_segment)
}

/// `unwrapBracketWrappedSegment`.
pub fn unwrap_bracket_wrapped_segment(seg: &str) -> &str {
    if seg.starts_with('[') && seg.ends_with(']') && seg.len() >= 2 {
        &seg[1..seg.len() - 1]
    } else {
        seg
    }
}

/// `isSegmentPathless`: a leading underscore that is not escaped.
pub fn is_segment_pathless(seg: &str, original: &str) -> bool {
    seg.starts_with('_') && !has_escaped_leading_underscore(original)
}

fn merge_meta(current: Option<SegmentMeta>, incoming: Option<SegmentMeta>) -> Option<SegmentMeta> {
    let cur = current.filter(|m| m.is_some());
    let inc = incoming.filter(|m| m.is_some());
    match (cur, inc) {
        (None, None) => None,
        (None, Some(i)) => Some(i),
        (Some(c), None) => Some(c),
        (Some(c), Some(i)) => Some(SegmentMeta {
            literal_leading_underscore: c.literal_leading_underscore
                || i.literal_leading_underscore,
            literal_trailing_underscore: c.literal_trailing_underscore
                || i.literal_trailing_underscore,
        }),
    }
}

fn finish(metas: Vec<Option<SegmentMeta>>, has_any: bool) -> SegmentMetas {
    if has_any { Some(metas) } else { None }
}

/// `createRoutePathSegmentMetadata`.
pub fn create_segment_metas(route_path: &str, original_path: Option<&str>) -> SegmentMetas {
    let original_path = original_path?;
    if original_path.is_empty() {
        return None;
    }
    let route_segments: Vec<&str> = route_path.split('/').collect();
    let original_segments: Vec<&str> = original_path.split('/').collect();
    let mut metas = vec![None; route_segments.len()];
    let mut has_any = false;
    for (i, seg) in route_segments.iter().enumerate() {
        let orig = original_segments.get(i).copied().unwrap_or("");
        let leading = seg.starts_with('_') && has_escaped_leading_underscore(orig);
        let trailing = seg.ends_with('_') && has_escaped_trailing_underscore(orig);
        if !leading && !trailing {
            continue;
        }
        has_any = true;
        metas[i] = Some(SegmentMeta {
            literal_leading_underscore: leading,
            literal_trailing_underscore: trailing,
        });
    }
    finish(metas, has_any)
}

/// `createLiteralRoutePathSegmentMetadata`.
pub fn create_literal_segment_metas(
    route_path: &str,
    parent: Option<&RouteNode>,
    literal_new_segments: bool,
) -> SegmentMetas {
    let route_segments: Vec<&str> = route_path.split('/').collect();
    let mut metas = vec![None; route_segments.len()];
    let parent_depth = crate::paths::count_route_path_segments(
        parent.and_then(|p| p.route_path.as_deref()).unwrap_or(""),
    );
    let mut has_any = false;
    let mut depth = 0;
    for (i, seg) in route_segments.iter().enumerate() {
        metas[i] = parent
            .and_then(|p| p.segment_metas.as_ref())
            .and_then(|m| m.get(i).copied())
            .flatten();
        has_any |= metas[i].is_some_and(|m| m.is_some());
        if seg.is_empty() {
            continue;
        }
        if literal_new_segments && depth >= parent_depth {
            let leading = seg.starts_with('_');
            let trailing = seg.ends_with('_');
            if leading || trailing {
                metas[i] = merge_meta(
                    metas[i],
                    Some(SegmentMeta {
                        literal_leading_underscore: leading,
                        literal_trailing_underscore: trailing,
                    }),
                );
                has_any = true;
            }
        }
        depth += 1;
    }
    finish(metas, has_any)
}

/// `joinRoutePathSegmentMetadata`.
pub fn join_segment_metas(
    route_path: &str,
    prefix_path: &str,
    prefix_metas: Option<&[Option<SegmentMeta>]>,
    child_metas: Option<&[Option<SegmentMeta>]>,
) -> SegmentMetas {
    let len = crate::paths::count_slash_separated_parts(route_path);
    let mut metas = vec![None; len];
    let mut has_any = false;
    if let Some(pm) = prefix_metas {
        for (i, m) in pm.iter().enumerate() {
            if i >= len {
                break;
            }
            metas[i] = *m;
            has_any |= m.is_some_and(|m| m.is_some());
        }
    }
    let offset = crate::paths::count_route_path_segments(prefix_path);
    if let Some(cm) = child_metas {
        for (i, child) in cm.iter().enumerate().skip(1) {
            let target = offset + i;
            if target >= len {
                break;
            }
            metas[target] = merge_meta(metas[target], *child);
            has_any |= metas[target].is_some_and(|m| m.is_some());
        }
    }
    finish(metas, has_any)
}

fn remove_underscores_from_segment(seg: &str, meta: Option<SegmentMeta>) -> String {
    let mut r = seg;
    if r.starts_with('_') && !meta.is_some_and(|m| m.literal_leading_underscore) {
        r = &r[1..];
    }
    if r.ends_with('_') && !meta.is_some_and(|m| m.literal_trailing_underscore) {
        r = &r[..r.len() - 1];
    }
    r.to_string()
}

/// `removeLayoutSegmentsAndUnderscoresWithEscape`.
pub fn remove_layout_segments_and_underscores_with_escape(
    route_path: Option<&str>,
    original_path: Option<&str>,
    metas: Option<&[Option<SegmentMeta>]>,
) -> String {
    let route_path = route_path.unwrap_or("/");
    let Some(original_path) = original_path.filter(|o| !o.is_empty()) else {
        return remove_underscores(&remove_layout_segments(route_path));
    };
    let computed;
    let metas: Option<&[Option<SegmentMeta>]> = match metas {
        Some(m) => Some(m),
        None => {
            computed = create_segment_metas(route_path, Some(original_path));
            computed.as_deref()
        }
    };
    let originals: Vec<&str> = original_path.split('/').collect();
    let mut out: Vec<String> = Vec::new();
    for (i, seg) in route_path.split('/').enumerate() {
        let orig = originals.get(i).copied().unwrap_or("");
        let meta = metas.and_then(|m| m.get(i).copied()).flatten();
        if !meta.is_some_and(|m| m.literal_leading_underscore) && is_segment_pathless(seg, orig) {
            continue;
        }
        out.push(remove_underscores_from_segment(seg, meta));
    }
    out.join("/")
}

/// `inferFullPath`.
pub fn infer_full_path(node: &RouteNode) -> String {
    let full = remove_groups(&remove_layout_segments_and_underscores_with_escape(
        node.route_path.as_deref(),
        node.original_route_path.as_deref(),
        node.segment_metas.as_deref(),
    ));
    if full.is_empty() {
        return "/".to_string();
    }
    if node.route_path.as_deref().is_some_and(|p| p.ends_with('/')) {
        return full;
    }
    full.strip_suffix('/').unwrap_or(&full).to_string()
}

/// `inferPath`.
pub fn infer_path(node: &RouteNode) -> String {
    match node.cleaned_path.as_deref() {
        Some("/") => "/".to_string(),
        Some(p) => p.strip_suffix('/').unwrap_or(p).to_string(),
        None => String::new(),
    }
}

/// `inferTo`.
pub fn infer_to(node: &RouteNode) -> String {
    let full = infer_full_path(node);
    if full == "/" {
        return full;
    }
    full.strip_suffix('/').unwrap_or(&full).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_paths() {
        let r = determine_initial_route_path("posts.$postId").unwrap();
        assert_eq!(r.route_path, "/posts/$postId");
        let r = determine_initial_route_path("files[.]txt").unwrap();
        assert_eq!(r.route_path, "/files.txt");
        assert_eq!(r.original_route_path, "/files[.]txt");
        let r = determine_initial_route_path("[_]auth.login").unwrap();
        assert_eq!(r.route_path, "/_auth/login");
        assert!(determine_initial_route_path("a[/]b").is_err());
    }

    #[test]
    fn escapes() {
        assert!(has_escaped_leading_underscore("[_]auth"));
        assert!(has_escaped_leading_underscore("[_r0ut3_]"));
        assert!(!has_escaped_leading_underscore("_auth"));
        assert!(has_escaped_trailing_underscore("blog[_]"));
        assert_eq!(
            remove_layout_segments_and_underscores_with_escape(
                Some("/_auth/_x/y_"),
                Some("/[_]auth/_x/y_"),
                None
            ),
            "/_auth/y"
        );
    }
}
