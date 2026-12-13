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
            route_file_ignore_pattern: take_str(m, "routeFileIgnorePattern")?,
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

fn compile(pattern: &str, flags: &str, what: &str) -> Result<regex::Regex> {
    let p = format!("{}{}", rust_flags(flags)?, pattern);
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
