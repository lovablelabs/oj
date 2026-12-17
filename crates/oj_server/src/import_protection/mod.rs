// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! TanStack Start's import protection for the dev server, in Rust.
//!
//! Start's Vite plugin (`tanstack-start-core:import-protection`) keeps every
//! module's transformed code and Babel AST, per environment, for the
//! diagnostics of a violation that rarely comes. This keeps the import graph
//! and the marker each file set, and reads the offending file again when a
//! violation is reported.
//!
//! It stands in for the plugin only where [`ImportProtection::native`] says
//! so: a dev server, under either dev behavior (`"error"` fails the import
//! with the violation; `"mock"`, Start's default, warns once and resolves
//! the import to a mock), with no `onViolation` callback and only patterns
//! Rust reads the way picomatch and JS regular expressions do. Anywhere else
//! (a build, a plugin core it was not checked against) the plugin runs in
//! the plugin host as before.
//!
//! Start defers a `"mock"` violation until the importer is reachable from
//! an entry through imports its compiler kept, because Vite resolves
//! imports ahead of that compile (its dependency scan, the server-function
//! lookups). oj's bundle and server render resolve the imports of the
//! compiled modules they load, so a violation they see is one Start would
//! confirm, and it is reported where it is seen.

pub(crate) mod hosted;
mod mock;
mod report;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use oj_compiler::glob::GlobMatcher;
use serde_json::Value;

pub use mock::{load_virtual, resolve_virtual};

/// What every module id of import protection's own starts with, after the
/// `\0`: the marker modules, the mocks and their runtimes.
pub const VIRTUAL_PREFIX: &str = "tanstack-start-import-protection:";
const MARKER_PREFIX: &str = "tanstack-start-import-protection:marker:";
const FRAMEWORKS: [&str; 3] = ["react", "solid", "vue"];

/// The boundary an environment is on: Vite's `client` environment, or a
/// server one (`ssr`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    Client,
    Server,
}

impl Side {
    fn name(self) -> &'static str {
        match self {
            Side::Client => "client",
            Side::Server => "server",
        }
    }

    fn index(self) -> usize {
        match self {
            Side::Client => 0,
            Side::Server => 1,
        }
    }

    fn other(self) -> Side {
        match self {
            Side::Client => Side::Server,
            Side::Server => Side::Client,
        }
    }
}

/// One deny pattern, matched as Start's `compileMatcher` matches it.
#[derive(Debug)]
enum Pattern {
    /// A string with no glob syntax: equality.
    Literal(String),
    /// picomatch with `dot: true`.
    Glob {
        text: String,
        glob: GlobMatcher,
        /// For `x/**`, `x` itself, which picomatch matches too.
        prefix: Option<GlobMatcher>,
    },
    Regex {
        text: String,
        regex: regex::Regex,
    },
}

impl Pattern {
    fn from_json(v: &Value) -> Option<Pattern> {
        if let Some(text) = v.get("text").and_then(Value::as_str) {
            return Pattern::from_text(text);
        }
        let source = v.get("source")?.as_str()?;
        let flags = v.get("flags").and_then(Value::as_str).unwrap_or("");
        // A sticky pattern matches at the string's start only.
        if flags.contains('y') {
            return None;
        }
        let rust = crate::plugins::rust_regex_from_js(source, flags)?;
        Some(Pattern::Regex {
            text: format!("/{source}/{flags}"),
            regex: regex::Regex::new(&rust).ok()?,
        })
    }

    fn from_text(text: &str) -> Option<Pattern> {
        if !text.contains(['*', '?', '!', '[', ']', '{', '}', '(', ')']) {
            return Some(Pattern::Literal(text.to_string()));
        }
        if !reads_as_picomatch(text) {
            return None;
        }
        let glob = GlobMatcher::plugin_id_filter(text)?;
        // A matcher of a glob that did not build matches everything.
        glob.bases().next()?;
        let prefix = match text.strip_suffix("/**") {
            Some(prefix) if !prefix.is_empty() => {
                let glob = GlobMatcher::plugin_id_filter(prefix)?;
                glob.bases().next()?;
                Some(glob)
            }
            _ => None,
        };
        Some(Pattern::Glob {
            text: text.to_string(),
            glob,
            prefix,
        })
    }

    fn is_match(&self, value: &str) -> bool {
        match self {
            Pattern::Literal(text) => text == value,
            Pattern::Glob { glob, prefix, .. } => {
                glob.is_match(value) || prefix.as_ref().is_some_and(|p| p.is_match(value))
            }
            Pattern::Regex { regex, .. } => regex.is_match(value),
        }
    }

    /// The pattern as Start's messages print it (`String(pattern)`).
    fn text(&self) -> &str {
        match self {
            Pattern::Literal(text) | Pattern::Glob { text, .. } | Pattern::Regex { text, .. } => {
                text
            }
        }
    }
}

/// Whether oj's glob matcher reads `glob` as picomatch does. It does not
/// for a leading `./` (picomatch strips it), parentheses (a regex group to
/// picomatch), brackets and escapes (a literal to picomatch where they do
/// not parse), and braces without a comma (a literal to picomatch).
fn reads_as_picomatch(glob: &str) -> bool {
    if glob.starts_with("./") || glob.contains(['(', ')', '[', ']', '\\']) {
        return false;
    }
    let mut rest = glob;
    while let Some(open) = rest.find(['{', '}']) {
        if rest.as_bytes()[open] == b'}' {
            return false;
        }
        let Some(len) = rest[open..].find('}') else {
            return false;
        };
        let body = &rest[open + 1..open + len];
        if body.contains('{') || !body.contains(',') {
            return false;
        }
        rest = &rest[open + len + 1..];
    }
    true
}

/// A JSON list of patterns, or None when one of them cannot be carried.
fn patterns(v: Option<&Value>) -> Option<Vec<Pattern>> {
    let mut out: Vec<Pattern> = Vec::new();
    for item in v.and_then(Value::as_array).into_iter().flatten() {
        let pattern = Pattern::from_json(item)?;
        // Start's dedupePatterns.
        if !out.iter().any(|p| p.text() == pattern.text()) {
            out.push(pattern);
        }
    }
    Some(out)
}

fn texts(list: &[&str]) -> Vec<Pattern> {
    list.iter().filter_map(|t| Pattern::from_text(t)).collect()
}

#[derive(Debug)]
struct Rules {
    specifiers: Vec<Pattern>,
    files: Vec<Pattern>,
    exclude_files: Vec<Pattern>,
}

impl Rules {
    fn denied_file(&self, relative: &str) -> Option<&Pattern> {
        if self.exclude_files.iter().any(|p| p.is_match(relative)) {
            return None;
        }
        self.files.iter().find(|p| p.is_match(relative))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MockAccess {
    Error,
    Warn,
    Off,
}

/// Start's dev `behavior`: what a violation does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behavior {
    /// The import fails with the violation.
    Error,
    /// The import is warned about once and resolves to a mock.
    Mock,
}

/// A violation under `behavior: "mock"`: the import resolves to `id` (a
/// marker module or a mock edge; None keeps its own resolution, a denied
/// file the importer loads with `import()`, whose own transform is the
/// mock), and `warnings` are the messages Start's plugin warns with, those
/// seen for the first time (a violation is reported once for its importer,
/// specifier and resolution). The warnings count as reported from here on:
/// a caller that drops them unprinted hands the answer back to
/// [`ImportProtection::withdraw`].
#[derive(Debug, PartialEq, Eq)]
pub struct Mocked {
    pub id: Option<String>,
    pub warnings: Vec<String>,
    /// The dedupe keys `warnings` were recorded under.
    reported: Vec<String>,
}

/// What [`ImportProtection::before_resolve`] says about an import.
#[derive(Debug, PartialEq, Eq)]
pub enum Before {
    /// Outside import protection: resolve as usual.
    Pass,
    /// Resolve as usual, then hand the answer to
    /// [`ImportProtection::after_resolve`].
    Check,
    /// A marker import: this module id, which [`load_virtual`] serves.
    Virtual(String),
    /// A violation, as the message Start's plugin throws.
    Denied(String),
    /// A marker import on the other side under `behavior: "mock"`: the
    /// marker module, warned about.
    Mocked(Mocked),
}

/// What [`ImportProtection::marker_self_denial`] replaces a module with:
/// its mock, and the warnings of the violations seen for the first time
/// (the file's own marker import, and the importers that reached the file
/// ahead of its marker).
#[derive(Debug, PartialEq, Eq)]
pub struct SelfDenial {
    pub code: String,
    pub warnings: Vec<String>,
}

/// What [`ImportProtection::after_resolve`] says about a resolved import.
#[derive(Debug, PartialEq, Eq)]
pub enum After {
    /// No violation: the resolution stands.
    Keep,
    /// A violation under `behavior: "mock"`.
    Mocked(Mocked),
}

#[derive(Debug, Default)]
struct Graph {
    /// Resolved module to its importers, each with the specifier it wrote,
    /// in the order the edges were first seen.
    reverse: HashMap<String, Vec<(String, String)>>,
    forward: HashMap<String, HashSet<String>>,
    entries: HashSet<String>,
}

impl Graph {
    /// Records that `importer` imports `resolved` as `specifier`. An edge
    /// seen before (a re-resolve after an edit) costs lookups alone: the
    /// keys are copied for a new module or a new edge only.
    fn add_edge(&mut self, resolved: &str, importer: &str, specifier: &str) {
        match self.reverse.get_mut(resolved) {
            Some(importers) => match importers.iter_mut().find(|(file, _)| file == importer) {
                Some(edge) => {
                    if edge.1 != specifier {
                        edge.1 = specifier.to_string();
                    }
                }
                None => importers.push((importer.to_string(), specifier.to_string())),
            },
            None => {
                self.reverse.insert(
                    resolved.to_string(),
                    vec![(importer.to_string(), specifier.to_string())],
                );
            }
        }
        match self.forward.get_mut(importer) {
            Some(imports) => {
                if !imports.contains(resolved) {
                    imports.insert(resolved.to_string());
                }
            }
            None => {
                self.forward
                    .insert(importer.to_string(), HashSet::from([resolved.to_string()]));
            }
        }
    }

    /// Drops the imports `file` made. Its importers did not change, and
    /// stay.
    fn invalidate(&mut self, file: &str) {
        for resolved in self.forward.remove(file).into_iter().flatten() {
            if let Some(importers) = self.reverse.get_mut(&resolved) {
                importers.retain(|(importer, _)| importer != file);
            }
        }
    }
}

/// The marker a file imported, with a hash of the file's text as the side
/// that resolved the marker read it (see [`ImportProtection::read`]): a
/// change notification for the file clears the marker unless the file still
/// reads the same, so the two sides' notifications for one edit (the client
/// bundle's `watch_change`, the server render's reload, at different times)
/// cannot drop what the other side re-read from the edited file in between,
/// while an edit that lands after a side read the file and before it
/// resolved the marker (or one that keeps the modification time: a copy
/// with `cp -p`, two writes in one clock tick) still clears it. Start clears
/// its `fileMarkerKind` once per `hotUpdate`, ahead of either environment's
/// re-transform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Marker {
    side: Side,
    content: Option<u64>,
}

#[derive(Debug, Default)]
struct State {
    /// The marker each file imported, shared by both sides.
    markers: HashMap<String, Marker>,
    /// A hash of each file's text as each side last read it.
    read: [HashMap<String, u64>; 2],
    graphs: [Graph; 2],
    /// The violations reported, by Start's dedupe key under the side (its
    /// `seenViolations` is per environment), and the marked files whose
    /// earlier importers were checked, by Start's `retro-marker` key under
    /// the side. A key leaves with the `"mock"` answer it was recorded for
    /// when a caller withdraws the answer.
    seen: HashSet<String>,
}

/// A violation noted under the state's lock, for the message built once the
/// lock is released: the dedupe key it was recorded under (None under
/// `log: "always"`) and the chain of imports to its importer as the graph
/// had it.
struct Noted {
    key: Option<String>,
    trace: report::Trace,
}

#[derive(Debug)]
pub struct ImportProtection {
    root: String,
    src_dir: String,
    rules: [Rules; 2],
    include: Vec<Pattern>,
    exclude: Vec<Pattern>,
    ignore_importers: Vec<Pattern>,
    max_trace_depth: usize,
    mock_access: MockAccess,
    behavior: Behavior,
    /// `log: "always"`: every resolve of a violation warns, where `"once"`
    /// (Start's default) warns once per importer, specifier and resolution.
    log_always: bool,
    /// The config's `resolve.alias`, in its order: what an importer wrote
    /// for the specifier a bundle hands in after the aliases (the report
    /// finds the import in the importer's code by its written form, and a
    /// mock edge the names the importer takes from it).
    aliases: Vec<(String, String)>,
    state: Mutex<State>,
}

impl ImportProtection {
    /// Import protection for the app at `root`, from the options extraction
    /// recorded (`vite_start_import_protection`), when this module can stand
    /// in for Start's plugin. None leaves the plugin in the plugin host.
    pub fn native(root: &Path, options: Option<&Value>) -> Option<Arc<ImportProtection>> {
        Self::from_options(root, options?).map(Arc::new)
    }

    /// [`native`](Self::native) for a dev server over `config`, whose own
    /// bundle and render check through it. A server whose documents a
    /// custom dev environment renders (a worker runtime) is
    /// [`for_runner_environments`](Self::for_runner_environments)'s.
    pub fn for_dev(root: &Path, config: &oj_config::OjConfig) -> Option<Arc<ImportProtection>> {
        if oj_config::ssr_runner_backed(config) {
            return None;
        }
        Self::configured(root, config)
    }

    /// [`native`](Self::native) for a dev server whose documents a custom
    /// dev environment renders (a worker runtime): the environments the
    /// plugin host creates from the app's Vite check through this, over the
    /// host's `importProtection` RPC ([`hosted`]), in place of Start's
    /// plugins in their lists. None for a server [`for_dev`](Self::for_dev)
    /// covers, and where the plugins would stay anyway.
    pub fn for_runner_environments(
        root: &Path,
        config: &oj_config::OjConfig,
    ) -> Option<Arc<ImportProtection>> {
        if !oj_config::ssr_runner_backed(config) {
            return None;
        }
        Self::configured(root, config)
    }

    fn configured(root: &Path, config: &oj_config::OjConfig) -> Option<Arc<ImportProtection>> {
        let mut ip = Self::from_options(root, config.vite_start_import_protection.as_ref()?)?;
        ip.aliases = oj_config::resolve_alias(config, "client");
        Some(Arc::new(ip))
    }

    /// The directory [`in_scope`](Self::in_scope) comes down to when the
    /// options add no `include`, `exclude` or `ignoreImporters`: Start's
    /// `srcDirectory`. None when they do, or for an empty one.
    pub fn scope_dir(&self) -> Option<&str> {
        (self.include.is_empty()
            && self.exclude.is_empty()
            && self.ignore_importers.is_empty()
            && !self.src_dir.is_empty())
        .then_some(self.src_dir.as_str())
    }

    fn from_options(root: &Path, o: &Value) -> Option<ImportProtection> {
        if !o
            .get("version")
            .and_then(Value::as_str)
            .is_some_and(supported_version)
        {
            return None;
        }
        let flag = |key: &str| o.get(key).and_then(Value::as_bool);
        if flag("enabled") != Some(true) || flag("onViolation") != Some(false) {
            return None;
        }
        // `rsc: { enabled: true }` has the framework's plugin list a third
        // environment, another provider and other plugins (react-start's
        // plugin/vite.ts): neither this check nor the stand-in's list
        // describes that app, so the package runs it.
        if flag("rsc") == Some(true) {
            return None;
        }
        let behavior = match o.get("devBehavior").and_then(Value::as_str)? {
            "error" => Behavior::Error,
            "mock" => Behavior::Mock,
            _ => return None,
        };
        let mock_access = match o.get("mockAccess").and_then(Value::as_str)? {
            "error" => MockAccess::Error,
            "warn" => MockAccess::Warn,
            "off" => MockAccess::Off,
            _ => return None,
        };
        // An extraction from before `log` was recorded left it out: Start's
        // default.
        let log_always = match o.get("log") {
            None | Some(Value::Null) => false,
            Some(Value::String(mode)) if mode == "once" => false,
            Some(Value::String(mode)) if mode == "always" => true,
            Some(_) => return None,
        };
        let root = normalize(&root.to_string_lossy());
        let src_dir = normalize(&format!(
            "{root}/{}",
            o.get("srcDirectory").and_then(Value::as_str)?
        ));
        // A list the app set replaces the default one, except the client's
        // denied specifiers, which add to Start's own.
        let list = |side: &str, key: &str, default: &[&str]| -> Option<Vec<Pattern>> {
            match o.get(side).and_then(|rules| rules.get(key)) {
                Some(Value::Null) | None => Some(texts(default)),
                set => patterns(set),
            }
        };
        let mut client_specifiers: Vec<Pattern> = FRAMEWORKS
            .iter()
            .filter_map(|fw| Pattern::from_text(&format!("@tanstack/{fw}-start/server")))
            .collect();
        for pattern in list("client", "specifiers", &[])? {
            if !client_specifiers.iter().any(|p| p.text() == pattern.text()) {
                client_specifiers.push(pattern);
            }
        }
        let client = Rules {
            specifiers: client_specifiers,
            files: list("client", "files", &["**/*.server.*"])?,
            exclude_files: list("client", "excludeFiles", &["**/node_modules/**"])?,
        };
        let server = Rules {
            specifiers: list("server", "specifiers", &[])?,
            files: list("server", "files", &["**/*.client.*"])?,
            exclude_files: list("server", "excludeFiles", &["**/node_modules/**"])?,
        };
        // Start's registerEntries: the router and the start file root a
        // trace on both sides, whatever imports them.
        let mut state = State::default();
        for (key, default) in [("routerEntry", "router"), ("startEntry", "start")] {
            let name = o.get(key).and_then(Value::as_str).unwrap_or(default);
            if let Some(file) = entry_file(&src_dir, name) {
                for graph in &mut state.graphs {
                    graph.entries.insert(file.clone());
                }
            }
        }
        Some(ImportProtection {
            root,
            src_dir,
            rules: [client, server],
            include: patterns(o.get("include"))?,
            exclude: patterns(o.get("exclude"))?,
            ignore_importers: patterns(o.get("ignoreImporters"))?,
            max_trace_depth: o
                .get("maxTraceDepth")
                .and_then(Value::as_u64)
                .map_or(20, |n| n as usize),
            mock_access,
            behavior,
            log_always,
            aliases: Vec::new(),
            state: Mutex::new(state),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn relative<'a>(&self, path: &'a str) -> &'a str {
        relativize(path, &self.root)
    }

    /// Start's `shouldCheckImporter`.
    fn in_scope(&self, file: &str) -> bool {
        let relative = self.relative(file);
        let any = |list: &[Pattern]| list.iter().any(|p| p.is_match(relative));
        if any(&self.exclude) || any(&self.ignore_importers) {
            return false;
        }
        if !self.include.is_empty() {
            return any(&self.include);
        }
        self.src_dir.is_empty() || is_inside(file, &self.src_dir)
    }

    /// A module a bundle or a render starts from: where a trace ends.
    pub fn add_entry(&self, side: Side, id: &str) {
        self.state().graphs[side.index()]
            .entries
            .insert(id.to_string());
    }

    /// Records that `file` imports the marker of `marker` (Start's
    /// `fileMarkerKind`), stamped with the file's text as `side` read it.
    fn set_marker(state: &mut State, side: Side, file: &str, marker: Side) {
        let content = state.read[side.index()].get(file).copied();
        state.markers.insert(
            file.to_string(),
            Marker {
                side: marker,
                content,
            },
        );
    }

    /// A marker of the other side in `file`, under `"mock"`: the marker is
    /// recorded, the file's own import of it (`source`) is the violation,
    /// and the import resolves to `id`. Start's retro-marker pass follows,
    /// once per side for the file: the importers that reached this file
    /// before its marker was read are violations too, with the file as they
    /// resolved it (an importer outside the rules' scope is not checked).
    /// Its key is recorded with the answer's: a caller that withdraws the
    /// answer hands the pass back too.
    fn mark(
        &self,
        mut state: std::sync::MutexGuard<'_, State>,
        side: Side,
        file: &str,
        source: &str,
        id: Option<String>,
    ) -> Mocked {
        Self::set_marker(&mut state, side, file, side.other());
        let violation = report::Violation {
            side,
            kind: report::Kind::Marker,
            importer: file,
            specifier: source,
            resolved: None,
        };
        let own = self.note(&mut state, &violation);
        let retro_key = format!("retro-marker:{}:{file}", side.name());
        let mut retro: Vec<(String, String, Noted)> = Vec::new();
        let retro_key = state.seen.insert(retro_key.clone()).then(|| {
            let importers = state.graphs[side.index()]
                .reverse
                .get(file)
                .cloned()
                .unwrap_or_default();
            for (importer, specifier) in importers {
                if specifier.is_empty() || !self.in_scope(&importer) {
                    continue;
                }
                let violation = report::Violation {
                    side,
                    kind: report::Kind::Marker,
                    importer: &importer,
                    specifier: &specifier,
                    resolved: Some(file),
                };
                if let Some(noted) = self.note(&mut state, &violation) {
                    retro.push((importer, specifier, noted));
                }
            }
            retro_key
        });
        drop(state);
        let mut mocked = Mocked {
            id,
            warnings: Vec::new(),
            reported: Vec::new(),
        };
        if let Some(noted) = own {
            self.report(noted, &violation, &mut mocked);
        }
        for (importer, specifier, noted) in retro {
            let violation = report::Violation {
                side,
                kind: report::Kind::Marker,
                importer: &importer,
                specifier: &specifier,
                resolved: Some(file),
            };
            self.report(noted, &violation, &mut mocked);
        }
        mocked.reported.extend(retro_key);
        mocked
    }

    /// Start's resolveId up to its own `this.resolve`: marker imports and
    /// denied specifiers, for `source` as `importer` wrote it.
    pub fn before_resolve(&self, side: Side, importer: &str, source: &str) -> Before {
        if source.starts_with('\0') || source.starts_with("virtual:") {
            return Before::Pass;
        }
        let importer = normalize_id(importer);
        if let Some(marker) = marker_kind(source) {
            let mut state = self.state();
            if state
                .markers
                .get(importer.as_ref())
                .is_some_and(|m| m.side != marker)
            {
                return Before::Denied(format!(
                    "[import-protection] File \"{}\" has both server-only and client-only markers. This is not allowed.",
                    self.relative(&importer)
                ));
            }
            let id = format!("\0{MARKER_PREFIX}{}-only", marker.name());
            if marker != side {
                if self.behavior == Behavior::Error {
                    Self::set_marker(&mut state, side, &importer, marker);
                    let violation = report::Violation {
                        side,
                        kind: report::Kind::Marker,
                        importer: &importer,
                        specifier: source,
                        resolved: None,
                    };
                    let trace = self.trace(&state, &violation);
                    drop(state);
                    return Before::Denied(report::message(self, trace, &violation));
                }
                return Before::Mocked(self.mark(state, side, &importer, source, Some(id)));
            }
            Self::set_marker(&mut state, side, &importer, marker);
            return Before::Virtual(id);
        }
        if !self.in_scope(&importer) {
            return Before::Pass;
        }
        if let Some(pattern) = self.rules[side.index()]
            .specifiers
            .iter()
            .find(|p| p.is_match(source))
        {
            let mut state = self.state();
            state.graphs[side.index()].add_edge(source, &importer, source);
            if self.behavior == Behavior::Mock {
                // The mock's warning names what the specifier resolves to:
                // after_resolve, with the resolution.
                return Before::Check;
            }
            let violation = report::Violation {
                side,
                kind: report::Kind::Specifier(pattern.text()),
                importer: &importer,
                specifier: source,
                resolved: None,
            };
            let trace = self.trace(&state, &violation);
            drop(state);
            return Before::Denied(report::message(self, trace, &violation));
        }
        Before::Check
    }

    /// The rest of Start's resolveId, for an import [`Before::Check`] was
    /// answered for and `resolved` is the module of (None when nothing
    /// resolves it): denied specifiers under `"mock"`, denied files, and
    /// modules a marker restricts to the other side. Under `"error"` the
    /// violation is the message Start's plugin throws. Under `"mock"` the
    /// import resolves to a mock-edge module: the mock, exporting the names
    /// the importer takes from the source (see [`edge`](Self::edge)); a
    /// denied file loaded with `import()` alone keeps its resolution, its
    /// own transform being the mock ([`self_denial`](Self::self_denial)).
    pub fn after_resolve(
        &self,
        side: Side,
        importer: &str,
        source: &str,
        resolved: Option<&str>,
    ) -> Result<After, String> {
        let importer = normalize_id(importer);
        let rules = &self.rules[side.index()];
        if self.behavior == Behavior::Mock {
            if let Some(pattern) = rules.specifiers.iter().find(|p| p.is_match(source)) {
                let resolved = resolved.map(|r| self.canonical(r));
                let violation = report::Violation {
                    side,
                    kind: report::Kind::Specifier(pattern.text()),
                    importer: &importer,
                    specifier: source,
                    resolved: resolved.as_deref(),
                };
                let noted = self.note(&mut self.state(), &violation);
                let mut mocked = Mocked {
                    id: self.edge(&violation),
                    warnings: Vec::new(),
                    reported: Vec::new(),
                };
                if let Some(noted) = noted {
                    self.report(noted, &violation, &mut mocked);
                }
                return Ok(After::Mocked(mocked));
            }
        }
        let Some(resolved) = resolved else {
            return Ok(After::Keep);
        };
        let resolved = self.canonical(resolved);
        let relative = self.relative(&resolved);
        // The rules are matched ahead of the lock, which both sides' resolves
        // share: it is held for the edge and the marker lookup alone.
        let excluded = rules.exclude_files.iter().any(|p| p.is_match(relative));
        let denied = if excluded {
            None
        } else {
            rules.files.iter().find(|p| p.is_match(relative))
        };
        let mut state = self.state();
        state.graphs[side.index()].add_edge(&resolved, &importer, source);
        if excluded {
            return Ok(After::Keep);
        }
        let kind = match denied {
            Some(pattern) => report::Kind::File(pattern.text()),
            None if state.markers.get(&resolved).is_some_and(|m| m.side != side) => {
                report::Kind::Marker
            }
            None => return Ok(After::Keep),
        };
        let violation = report::Violation {
            side,
            kind,
            importer: &importer,
            specifier: source,
            resolved: Some(&resolved),
        };
        if self.behavior == Behavior::Error {
            let trace = self.trace(&state, &violation);
            drop(state);
            return Err(report::message(self, trace, &violation));
        }
        let noted = self.note(&mut state, &violation);
        drop(state);
        let mut mocked = Mocked {
            id: self.edge(&violation),
            warnings: Vec::new(),
            reported: Vec::new(),
        };
        if let Some(noted) = noted {
            self.report(noted, &violation, &mut mocked);
        }
        Ok(After::Mocked(mocked))
    }

    /// The chain of imports to a violation's importer, off the side's graph.
    fn trace(&self, state: &State, violation: &report::Violation<'_>) -> report::Trace {
        report::trace(
            &state.graphs[violation.side.index()],
            violation.importer,
            self.max_trace_depth,
        )
    }

    /// Notes a violation the first time the side sees it: Start reports a
    /// violation once per environment for its importer, specifier and
    /// resolution (its `log: "once"` default), and on every resolve under
    /// `log: "always"`. What the message needs from the state goes out with
    /// the note; the message itself is built once the lock is released
    /// ([`report`](Self::report)), as it reads the importer's file and the
    /// chain's. None for a violation reported already.
    fn note(&self, state: &mut State, violation: &report::Violation<'_>) -> Option<Noted> {
        let key = format!(
            "{}:{}:{}:{}:{}",
            violation.side.name(),
            violation.kind.name(),
            violation.importer,
            violation.specifier,
            violation.resolved.unwrap_or("")
        );
        let key = if self.log_always {
            None
        } else if state.seen.insert(key.clone()) {
            Some(key)
        } else {
            return None;
        };
        Some(Noted {
            key,
            trace: self.trace(state, violation),
        })
    }

    /// Adds a noted violation's message to `mocked`, with the key it was
    /// recorded under.
    fn report(&self, noted: Noted, violation: &report::Violation<'_>, mocked: &mut Mocked) {
        mocked
            .warnings
            .push(report::message(self, noted.trace, violation));
        mocked.reported.extend(noted.key);
    }

    /// Takes back a `"mock"` answer a caller dropped unprinted: its warnings
    /// are not reported, so the next check of the same violations warns, and
    /// a marker import's retro-marker pass (see [`before_resolve`](Self::before_resolve))
    /// runs again with it.
    pub fn withdraw(&self, mocked: Mocked) {
        if mocked.reported.is_empty() {
            return;
        }
        let mut state = self.state();
        for key in &mocked.reported {
            state.seen.remove(key);
        }
    }

    /// The mock-edge module a denied import resolves to under `"mock"`: the
    /// mock, exporting the names the importer takes from the source (read
    /// off the importer's file), so the importer links. Start's
    /// `resolveExportsForDeniedSpecifier` and `makeMockEdgeModuleId`.
    ///
    /// For a denied file, Start keeps the resolution and rewrites the
    /// importer's import and re-export statements of it in its transform
    /// (`rewriteDeniedImports`): each name becomes a member read off the
    /// default export of the file's self-denial module
    /// ([`self_denial`](Self::self_denial)), the mock of the file's own
    /// runtime id. The file's own exports never come into it, so a name only
    /// an `export *` of the file provides links the same. The edge here is
    /// that rewrite in one module: the importer's names, off the file's
    /// runtime. None where the rewrite touches nothing, a file the importer
    /// loads with `import()` alone: the resolution stands, and the file's
    /// own transform is the mock.
    fn edge(&self, violation: &report::Violation<'_>) -> Option<String> {
        let names = report::mock_exports(self, violation);
        let runtime = match (&violation.kind, violation.resolved) {
            (report::Kind::File(_), Some(file)) => {
                names.as_ref()?;
                mock::runtime_id(violation.side, file, self.relative(file), self.mock_access)
            }
            _ => mock::runtime_id(
                violation.side,
                violation.importer,
                violation.specifier,
                self.mock_access,
            ),
        };
        Some(format!(
            "\0{}",
            mock::edge_id(&names.unwrap_or_default(), &runtime)
        ))
    }

    /// Whether `id` is a file the rules deny to `side` and import
    /// protection covers, so [`self_denial`](Self::self_denial) mocks it.
    pub fn denies(&self, side: Side, id: &str) -> bool {
        if id.starts_with('\0') {
            return false;
        }
        let file = normalize_id(id);
        is_script(&file)
            && self.in_scope(&file)
            && self.rules[side.index()]
                .denied_file(self.relative(&file))
                .is_some()
    }

    /// Start's self-denial: the mock module that stands in for a file denied
    /// on `side`, whatever imported it (an importer outside import
    /// protection's scope reaches it with no violation). `code` is the file's
    /// own, read for the names it exports.
    pub fn self_denial(&self, side: Side, id: &str, code: &str) -> Option<String> {
        if !self.denies(side, id) {
            return None;
        }
        let file = normalize_id(id);
        let names = report::named_exports(code, Path::new(file.as_ref()));
        let runtime = mock::runtime_id(side, &file, self.relative(&file), self.mock_access);
        Some(mock::self_denial_module(&names, &runtime))
    }

    /// The self-denial of a module `side` reads whose own text imports the
    /// other side's marker, under `"mock"`: the same mock a denied file
    /// becomes, with the marker recorded and the violations warned about as
    /// the marker import's own resolve would have them
    /// ([`before_resolve`](Self::before_resolve)).
    ///
    /// Start learns a marker when the marked file's marker import resolves,
    /// after the file's importers were bound to the real file; its client
    /// environment gets away with it because the server one has read the
    /// file first. oj's client bundle runs ahead of any render (the boot's,
    /// and every rebundle on a change), so the module is mocked where its
    /// text is read, whatever the order of the resolves: an importer bound
    /// to the file gets the mock, and one checked later gets the mock edge.
    /// `code` is the module's own text, read for its marker import and the
    /// names it exports; a file read already, a marker of `side`'s own or
    /// a module not a script is None, left as it is. So is a module
    /// importing both markers, whichever is first: its mock would carry no
    /// import for the second marker's resolve to refuse (the denial Start
    /// gives it on either side), so the module stays as written and that
    /// resolve refuses it.
    pub fn marker_self_denial(&self, side: Side, id: &str, code: &str) -> Option<SelfDenial> {
        if self.behavior != Behavior::Mock || id.starts_with('\0') || !names_a_marker(code) {
            return None;
        }
        let file = normalize_id(id);
        if !is_script(&file) {
            return None;
        }
        let path = Path::new(file.as_ref());
        let Some(report::Markers::One(marker, source)) = report::marker_import(code, path) else {
            return None;
        };
        if marker == side {
            return None;
        }
        let state = self.state();
        if state
            .markers
            .get(file.as_ref())
            .is_some_and(|m| m.side != marker)
        {
            return None;
        }
        let mocked = self.mark(state, side, &file, &source, None);
        let names = report::named_exports(code, path);
        let runtime = mock::runtime_id(side, &file, self.relative(&file), self.mock_access);
        Some(SelfDenial {
            code: mock::self_denial_module(&names, &runtime),
            warnings: mocked.warnings,
        })
    }

    /// `side` read `file` as `code`, ahead of resolving its imports: what a
    /// marker import of the file is then stamped with (see [`Marker`]).
    ///
    /// The stamp is read back for a marker import alone, so only a file
    /// whose text names a marker is hashed and kept: the rest of a bundle's
    /// modules (the packages above all) cost a scan for the name.
    pub fn read(&self, side: Side, file: &str, code: &str) {
        if !names_a_marker(code) {
            return;
        }
        self.state().read[side.index()].insert(
            normalize_id(file).into_owned(),
            content_hash(code.as_bytes()),
        );
    }

    /// Forgets what `side` learned about `file`, which changed and `side`
    /// reads again. The file's marker goes unless the file still reads as
    /// it did when the marker was resolved (see [`Marker`]).
    pub fn changed(&self, side: Side, file: &str) {
        let file = normalize_id(file);
        let mut state = self.state();
        state.read[side.index()].remove(file.as_ref());
        state.graphs[side.index()].invalidate(&file);
        // Only a marked file is read: the comparison is with its marker.
        if !state.markers.contains_key(file.as_ref()) {
            return;
        }
        drop(state);
        // The file is read ahead of the lock. A marker the other side stamps
        // in between, from the same text, still matches; one from a later
        // edit goes with that edit's own notification.
        let now = std::fs::read(file.as_ref())
            .ok()
            .map(|bytes| content_hash(&bytes));
        let mut state = self.state();
        let kept = now.is_some()
            && state
                .markers
                .get(file.as_ref())
                .is_some_and(|m| m.content == now);
        if !kept {
            state.markers.remove(file.as_ref());
        }
    }

    /// Start's `canonicalizeResolvedId`.
    fn canonical(&self, id: &str) -> String {
        let id = normalize_id(id);
        let has_scheme = id.split_once(':').is_some_and(|(scheme, _)| {
            !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphabetic())
        });
        if Path::new(id.as_ref()).is_absolute()
            || id.starts_with('.')
            || id.starts_with('\0')
            || has_scheme
        {
            return id.into_owned();
        }
        normalize(&format!("{}/{id}", self.root))
    }
}

/// Prints a violation's warning as Vite logs a plugin's `this.warn`: the
/// message, then the plugin's name.
pub fn print_warning(message: &str) {
    eprintln!(
        "{} warning: {message}\n  Plugin: tanstack-start-core:import-protection",
        crate::ui::oj_brand()
    );
}

/// A hash of a file's text, what a [`Marker`] is stamped with and a change
/// notification compares the file against.
fn content_hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Start's `resolveEntry`: the file `name` is in `src_dir`, as written or
/// with one of the extensions Start tries.
fn entry_file(src_dir: &str, name: &str) -> Option<String> {
    let base = normalize(&Path::new(src_dir).join(name).to_string_lossy());
    std::iter::once(base.clone())
        .chain(
            [".ts", ".js", ".mts", ".mjs", ".tsx", ".jsx"]
                .iter()
                .map(|ext| format!("{base}{ext}")),
        )
        .find(|file| Path::new(file).is_file())
}

/// Whether `file` is JavaScript or TypeScript: what Start's self-denial
/// transform runs on, and the only kind of file that imports a marker (what
/// [`ImportProtection::read`] is worth calling for).
pub fn is_script(file: &str) -> bool {
    Path::new(file)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            matches!(
                e,
                "js" | "jsx"
                    | "ts"
                    | "tsx"
                    | "mjs"
                    | "mjsx"
                    | "mts"
                    | "mtsx"
                    | "cjs"
                    | "cjsx"
                    | "cts"
                    | "ctsx"
            )
        })
}

/// Whether `version` is a `@tanstack/start-plugin-core` whose import
/// protection this module was checked against: the plugin's rules and
/// messages are its own to change, so any other version runs the plugin.
fn supported_version(version: &str) -> bool {
    let mut parts = version.split(['.', '-']).map(|p| p.parse::<u32>().ok());
    let (Some(Some(major)), Some(Some(minor)), Some(Some(patch))) =
        (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    (1, 171, 34) <= (major, minor, patch) && (major, minor) <= (1, 172)
}

fn marker_kind(source: &str) -> Option<Side> {
    let rest = source.strip_prefix("@tanstack/")?;
    let (framework, marker) = rest.split_once("-start/")?;
    if !FRAMEWORKS.contains(&framework) {
        return None;
    }
    match marker {
        "server-only" => Some(Side::Server),
        "client-only" => Some(Side::Client),
        _ => None,
    }
}

/// Start's `normalizeFilePath`: the id without its query and hash, as a
/// `/`-separated path with no `.` or `..` parts. Borrowed where the id
/// is one already (the absolute ids a bundle and a render write): the
/// check runs per import, the copy for the rare id that needs it.
fn normalize_id(id: &str) -> Cow<'_, str> {
    let path = id.split(['?', '#']).next().unwrap_or(id);
    if is_normal(path) {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(normalize(path))
    }
}

/// Whether [`normalize`] hands `path` back as it is: `/`-separated, no
/// empty, `.` or `..` part, no trailing separator.
fn is_normal(path: &str) -> bool {
    if path.is_empty() {
        return true;
    }
    if path.contains('\\') || path.ends_with('/') {
        return false;
    }
    path.split('/')
        .enumerate()
        .all(|(i, part)| !matches!(part, "." | "..") && (i == 0 || !part.is_empty()))
}

/// Whether `code` names one of Start's marker modules
/// (`@tanstack/<framework>-start/server-only` or `client-only`): what
/// [`marker_kind`] matches contains one of these.
fn names_a_marker(code: &str) -> bool {
    code.contains("-start/server-only") || code.contains("-start/client-only")
}

fn normalize(path: &str) -> String {
    let path = path.replace('\\', "/");
    let mut out = PathBuf::new();
    for part in Path::new(&path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out.to_string_lossy().replace('\\', "/")
}

/// Start's `relativizePath`: `path` under `root` without it, else as it is.
fn relativize<'a>(path: &'a str, root: &str) -> &'a str {
    match path.strip_prefix(root) {
        Some("") => "",
        Some(rest) => rest.strip_prefix('/').unwrap_or(path),
        None => path,
    }
}

fn is_inside(file: &str, directory: &str) -> bool {
    file.strip_prefix(directory)
        .is_some_and(|rest| rest.len() > 1 && rest.starts_with('/'))
}

#[cfg(test)]
mod tests;
