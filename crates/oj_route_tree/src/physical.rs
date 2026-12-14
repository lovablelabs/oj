// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The physical crawl (`filesystem/physical/getRouteNodes.ts`): the routes
//! directory walked, each file's route path, type and variable name read
//! off its name.

use crate::config::{Config, TokenRegexes, ignore_pattern};
use crate::node::{
    FsRouteType, ROOT_PATH_ID, RouteNode, create_segment_metas, determine_initial_route_path,
    has_escaped_leading_underscore, has_fully_escaped_segment, join_segment_metas,
    unwrap_bracket_wrapped_segment,
};
use crate::paths::{self, AddExtensions, clean_path};
use crate::virtual_routes::{Crawl, VirtualExport, evaluate_module};
use crate::{Error, Result};

/// `isVirtualConfigFile`: `__virtual.ts`, `.js`, `.mts`, `.cts`, `.mjs`, `.cjs`.
pub fn is_virtual_config_file(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("__virtual.") else {
        return false;
    };
    matches!(rest, "ts" | "js" | "mts" | "cts" | "mjs" | "cjs")
}

const ROUTE_FILE_EXTS: [&str; 5] = [".tsx", ".ts", ".jsx", ".js", ".vue"];

/// `/\(([^)]+)\).(ts|js|tsx|jsx|vue)/` on the file name.
fn is_route_group_configuration(name: &str) -> bool {
    let b = name.as_bytes();
    let mut i = 0;
    while let Some(open) = name[i..].find('(') {
        let start = i + open;
        if let Some(close) = name[start + 1..].find(')') {
            let end = start + 1 + close;
            if close > 0 && end + 1 < b.len() {
                let rest = &name[end + 1..];
                // `.` in the pattern is any character.
                let mut chars = rest.chars();
                chars.next();
                let after = chars.as_str();
                if ["ts", "js", "tsx", "jsx", "vue"]
                    .iter()
                    .any(|ext| after.starts_with(ext))
                {
                    return true;
                }
            }
        }
        i = start + 1;
    }
    false
}

struct Walker<'a> {
    config: &'a Config,
    root: &'a str,
    tokens: &'a TokenRegexes,
    ignore: Option<regex::Regex>,
    nodes: Vec<RouteNode>,
    warnings: Vec<String>,
}

/// The physical crawl of `config.routes_directory`.
pub fn get_route_nodes(config: &Config, root: &str, tokens: &TokenRegexes) -> Result<Crawl> {
    let mut w = Walker {
        config,
        root,
        tokens,
        ignore: ignore_pattern(config)?,
        nodes: Vec::new(),
        warnings: Vec::new(),
    };
    w.recurse("./")?;
    let mut nodes = w.nodes;
    let root_rp = format!("/{ROOT_PATH_ID}");
    let root_idx = nodes
        .iter()
        .position(|n| n.route_path() == root_rp && !n.fs_route_type.is_piece())
        .or_else(|| nodes.iter().position(|n| n.route_path() == root_rp));
    let root_node = root_idx.map(|i| {
        let n = &mut nodes[i];
        n.fs_route_type = FsRouteType::Root;
        n.variable_name = "root".into();
        n.clone()
    });
    Ok(Crawl {
        root: root_node,
        nodes,
        warnings: w.warnings,
    })
}

impl Walker<'_> {
    fn keep(&self, name: &str) -> bool {
        let c = self.config;
        if name.starts_with('.')
            || (!c.route_file_ignore_prefix.is_empty()
                && name.starts_with(&c.route_file_ignore_prefix))
        {
            return false;
        }
        let ignored = |name: &str| self.ignore.as_ref().is_some_and(|re| re.is_match(name));
        if let Some(prefix) = &c.route_file_prefix {
            if c.route_file_ignore_pattern.is_some() {
                return name.starts_with(prefix.as_str()) && !ignored(name);
            }
            return name.starts_with(prefix.as_str());
        }
        if c.route_file_ignore_pattern.is_some() {
            return !ignored(name);
        }
        true
    }

    fn recurse(&mut self, dir: &str) -> Result<()> {
        let full_dir = paths::resolve(&self.config.routes_directory, dir);
        let entries = std::fs::read_dir(&full_dir).map_err(|e| {
            // Node's message for the common failure; others keep the OS's.
            Error::Route(if e.kind() == std::io::ErrorKind::NotFound {
                format!("ENOENT: no such file or directory, scandir '{full_dir}'")
            } else {
                format!("{e}, scandir '{full_dir}'")
            })
        })?;
        // (name, whether a regular file). A symlink is neither a directory
        // nor a file to Node's `readdir` with file types (`isDirectory()`
        // and `isFile()` are both false for one): a symlinked directory is
        // not entered (without a route extension it is skipped below), and
        // a symlinked `__virtual.ts` is no virtual config, `isFile()` being
        // what the find below asks; a symlinked route file is read like
        // any other, its extension being all the file loop asks.
        let mut files: Vec<(String, bool)> = Vec::new();
        let mut dirs: Vec<String> = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| Error::Route(e.to_string()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !self.keep(&name) {
                continue;
            }
            let ty = entry.file_type().map_err(|e| Error::Route(e.to_string()))?;
            if ty.is_dir() {
                dirs.push(name);
            } else {
                files.push((name, ty.is_file()));
            }
        }
        // Node's `readdir` lists entries sorted by bytes, and every later
        // sort breaks its ties by this order (`multiSortBy`): which piece
        // anchors a route with no route file, and the order of a conflict's
        // file list, follow from it.
        files.sort();
        dirs.sort();
        if let Some((vf, _)) = files
            .iter()
            .find(|(f, regular)| *regular && is_virtual_config_file(f))
        {
            let path = paths::resolve(&full_dir, vf);
            let source = std::fs::read_to_string(&path)
                .map_err(|e| Error::Route(format!("cannot read {path}: {e}")))?;
            let subtree = match evaluate_module(&source, &path)? {
                VirtualExport::Subtree(s) => s,
                VirtualExport::Root(_) => {
                    return Err(Error::Unsupported(format!("{path}: exports a root route")));
                }
            };
            let mut sub = self.config.clone();
            sub.routes_directory = full_dir.clone();
            let trees = crate::virtual_routes::recurse(
                &sub,
                self.root,
                &full_dir,
                Some(&subtree),
                self.tokens,
                None,
                &mut self.warnings,
            )?;
            let mut virtual_nodes = Vec::new();
            crate::virtual_routes::flatten_pub(trees, &mut virtual_nodes);
            let normalized_dir = if dir == "./" { "" } else { dir };
            let (prefix_path, original_prefix_path) = if normalized_dir.is_empty() {
                (String::new(), String::new())
            } else {
                let r = determine_initial_route_path(normalized_dir)?;
                (r.route_path, r.original_route_path)
            };
            for mut node in virtual_nodes {
                let file_path = paths::join(&[normalized_dir, &node.file_path]);
                let route_path = clean_path(&format!("{prefix_path}{}", node.route_path()));
                node.variable_name = paths::route_path_to_variable(&clean_path(&format!(
                    "{prefix_path}/{}",
                    paths::remove_ext(&node.file_path, &AddExtensions::Strip)
                )));
                node.segment_metas = join_segment_metas(
                    &route_path,
                    &prefix_path,
                    create_segment_metas(&prefix_path, Some(&original_prefix_path)).as_deref(),
                    node.segment_metas.as_deref(),
                );
                node.route_path = Some(route_path);
                if let Some(orp) = node
                    .original_route_path
                    .as_deref()
                    .filter(|o| !o.is_empty())
                {
                    node.original_route_path =
                        Some(clean_path(&format!("{original_prefix_path}{orp}")));
                }
                node.file_path = file_path;
                node.virtual_parent_route_path = None;
                self.nodes.push(node);
            }
            return Ok(());
        }
        for (name, _) in &files {
            let full_path = paths::join(&[&full_dir, name]);
            if !ROUTE_FILE_EXTS.iter().any(|e| full_path.ends_with(e)) {
                continue;
            }
            let file_path = paths::join(&[dir, name]);
            self.file(&file_path, &full_path, name)?;
        }
        for name in &dirs {
            let relative = paths::join(&[dir, name]);
            self.recurse(&relative)?;
        }
        Ok(())
    }

    fn file(&mut self, file_path: &str, full_path: &str, name: &str) -> Result<()> {
        let tokens = self.tokens;
        let initial =
            determine_initial_route_path(&paths::remove_ext(file_path, &AddExtensions::Strip))?;
        let mut route_path = initial.route_path;
        let mut original_route_path = initial.original_route_path;
        if let Some(prefix) = &self.config.route_file_prefix {
            route_path = route_path.replace(prefix.as_str(), "");
            original_route_path = original_route_path.replace(prefix.as_str(), "");
        }
        if is_route_group_configuration(name) {
            return Err(Error::Route(format!(
                "A route configuration for a route group was found at `{file_path}`. This is not supported. Did you mean to use a layout/pathless route instead?"
            )));
        }
        let (mut route_type, variable_name) = route_meta(&route_path, &original_route_path, tokens);
        if route_type == FsRouteType::Lazy {
            route_path = strip_suffix_once(&route_path, "/lazy");
            original_route_path = strip_suffix_once(&original_route_path, "/lazy");
        }
        if is_valid_pathless_layout_route(&route_path, &original_route_path, route_type, tokens) {
            route_type = FsRouteType::PathlessLayout;
        }
        if !file_path.ends_with(".vue") {
            let deprecated = match route_type {
                FsRouteType::Component => Some("component"),
                FsRouteType::ErrorComponent => Some("errorComponent"),
                FsRouteType::NotFoundComponent => Some("notFoundComponent"),
                FsRouteType::PendingComponent => Some("pendingComponent"),
                FsRouteType::Loader => Some("loader"),
                _ => None,
            };
            if let Some(ty) = deprecated {
                self.warnings.push(format!(
                    "WARNING: The `.{ty}.tsx` suffix used for the {file_path} file is deprecated. Use the new `.lazy.tsx` suffix instead."
                ));
            }
        }
        let last_original_for_suffix = last_segment(&original_route_path).to_string();
        let route_path_segment_count = route_path.split('/').filter(|s| !s.is_empty()).count();
        let last_route_segment = route_path
            .split('/')
            .rfind(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        const SPECIAL_SUFFIXES: [&str; 6] = [
            "component",
            "errorComponent",
            "notFoundComponent",
            "pendingComponent",
            "loader",
            "lazy",
        ];
        let suffix_to_strip = SPECIAL_SUFFIXES.iter().copied().find(|suffix| {
            let ends = route_path.ends_with(&format!("/{suffix}"));
            let escaped = last_original_for_suffix.starts_with('[')
                && last_original_for_suffix.ends_with(']')
                && unwrap_bracket_wrapped_segment(&last_original_for_suffix) == *suffix;
            ends && !escaped
        });
        let route_token_candidate = unwrap_bracket_wrapped_segment(&last_original_for_suffix);
        let is_route_token_escaped = last_original_for_suffix != route_token_candidate
            && tokens.route.segment.is_match(route_token_candidate);
        let should_strip_route_token =
            tokens.route.segment.is_match(&last_route_segment) && !is_route_token_escaped;
        if suffix_to_strip.is_some() || should_strip_route_token {
            let strip = suffix_to_strip.unwrap_or(&last_route_segment);
            route_path = strip_suffix_once(&route_path, &format!("/{strip}"));
            original_route_path = strip_suffix_once(&original_route_path, &format!("/{strip}"));
        }
        let last_original = last_segment(&original_route_path).to_string();
        let index_candidate = unwrap_bracket_wrapped_segment(&last_original).to_string();
        let is_index_escaped =
            last_original != index_candidate && tokens.index.segment.is_match(&index_candidate);
        if !is_index_escaped {
            let updated_last = last_segment(&route_path).to_string();
            if tokens.index.segment.is_match(&updated_last) {
                if route_path_segment_count == 1 {
                    route_path = "/".to_string();
                }
                let is_layout = route_type == FsRouteType::Layout;
                let fallback = if is_layout { "" } else { "/" };
                route_path = {
                    let r = replace_suffix_once(&route_path, &format!("/{updated_last}"), "/");
                    if r.is_empty() {
                        fallback.to_string()
                    } else {
                        r
                    }
                };
                original_route_path = {
                    let r = replace_suffix_once(
                        &original_route_path,
                        &format!("/{index_candidate}"),
                        "/",
                    );
                    if r.is_empty() {
                        fallback.to_string()
                    } else {
                        r
                    }
                };
            }
        }
        let mut node = RouteNode::new(file_path.to_string(), full_path.to_string());
        node.variable_name = variable_name;
        node.fs_route_type = route_type;
        node.segment_metas = create_segment_metas(&route_path, Some(&original_route_path));
        node.route_path = Some(route_path);
        node.original_route_path = Some(original_route_path);
        self.nodes.push(node);
        Ok(())
    }
}

fn last_segment(path: &str) -> &str {
    path.split('/').rfind(|s| !s.is_empty()).unwrap_or("")
}

/// `s.replace(/\/suffix$/, '')`.
fn strip_suffix_once(s: &str, suffix: &str) -> String {
    s.strip_suffix(suffix).unwrap_or(s).to_string()
}

fn replace_suffix_once(s: &str, suffix: &str, with: &str) -> String {
    match s.strip_suffix(suffix) {
        Some(head) => format!("{head}{with}"),
        None => s.to_string(),
    }
}

/// `getRouteMeta`.
pub fn route_meta(
    route_path: &str,
    original_route_path: &str,
    tokens: &TokenRegexes,
) -> (FsRouteType, String) {
    let last_original = last_segment(original_route_path);
    let is_suffix_escaped = |suffix: &str| {
        last_original.starts_with('[')
            && last_original.ends_with(']')
            && unwrap_bracket_wrapped_segment(last_original) == suffix
    };
    let last_route = last_segment(route_path);
    let route_token_candidate = unwrap_bracket_wrapped_segment(last_original);
    let is_route_token_escaped = last_original != route_token_candidate
        && tokens.route.segment.is_match(route_token_candidate);
    let ty = if tokens.route.segment.is_match(last_route) && !is_route_token_escaped {
        FsRouteType::Layout
    } else if route_path.ends_with("/lazy") && !is_suffix_escaped("lazy") {
        FsRouteType::Lazy
    } else if route_path.ends_with("/loader") && !is_suffix_escaped("loader") {
        FsRouteType::Loader
    } else if route_path.ends_with("/component") && !is_suffix_escaped("component") {
        FsRouteType::Component
    } else if route_path.ends_with("/pendingComponent") && !is_suffix_escaped("pendingComponent") {
        FsRouteType::PendingComponent
    } else if route_path.ends_with("/errorComponent") && !is_suffix_escaped("errorComponent") {
        FsRouteType::ErrorComponent
    } else if route_path.ends_with("/notFoundComponent") && !is_suffix_escaped("notFoundComponent")
    {
        FsRouteType::NotFoundComponent
    } else {
        FsRouteType::Static
    };
    let variable_name =
        paths::route_path_to_variable(if has_fully_escaped_segment(original_route_path) {
            original_route_path
        } else {
            route_path
        });
    (ty, variable_name)
}

/// `isValidPathlessLayoutRoute`.
fn is_valid_pathless_layout_route(
    route_path: &str,
    original_route_path: &str,
    route_type: FsRouteType,
    tokens: &TokenRegexes,
) -> bool {
    if route_type == FsRouteType::Lazy {
        return false;
    }
    let segments: Vec<&str> = route_path.split('/').filter(|s| !s.is_empty()).collect();
    let originals: Vec<&str> = original_route_path
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        return false;
    }
    let last = segments[segments.len() - 1];
    let last_original = originals.last().copied().unwrap_or("");
    let second_last = segments.len().checked_sub(2).map(|i| segments[i]);
    let second_last_original = originals.len().checked_sub(2).map(|i| originals[i]);
    if last == ROOT_PATH_ID {
        return false;
    }
    if tokens.route.segment.is_match(last)
        && let (Some(s), Some(o)) = (second_last, second_last_original)
    {
        if has_escaped_leading_underscore(o) {
            return false;
        }
        return s.starts_with('_');
    }
    if has_escaped_leading_underscore(last_original) {
        return false;
    }
    !tokens.index.segment.is_match(last)
        && !tokens.route.segment.is_match(last)
        && last.starts_with('_')
}
