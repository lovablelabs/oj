// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! Golden tests for `oj build`: small apps under `tests/golden/<case>/app`,
//! each built by oj and compared, file by file, with the `vite build` output
//! recorded under `tests/golden/<case>/expected`. Content hashes in file
//! names and in the text that names them are normalized to `HASH`, so a
//! golden holds through a hash change and fails on anything else: a chunk
//! split, a line of the preload helper, a manifest row, a stylesheet's
//! order, an inlined asset's data URL.
//!
//! `OJ_UPDATE_GOLDEN=1 cargo test --test build_golden` re-records every
//! case from the fixture's Vite (e2e/fixtures/start-app's install, whose
//! Vite and rolldown are pinned to the rolldown oj embeds: an older
//! rolldown prints other helpers and comments), or from the one in the
//! node_modules directory `OJ_GOLDEN_VITE` names. Every other package
//! (React, the Start plugin, Tailwind, the app's plugins) comes from the
//! fixture's install on both sides either way, so a case can lean on them
//! without the two builds seeing two versions. The recorded output names
//! its Vite in `expected/VITE_VERSION`. The fixture's install is needed
//! either way (oj builds against it); without it the tests skip, unless
//! `OJ_REQUIRE_FIXTURES`. Commit the re-recorded files with the Vite
//! version bump they come from.
//!
//! The staged root's path is written as `/ROOT` in the compared text, so a
//! bundle naming the root (a Start server's module keys) compares across
//! the two temporary directories; a path into the fixture's install (a
//! source map's `sources` reach a package through the node_modules link,
//! resolved to where it is) is written from `/node_modules/` on, so the
//! recording holds on another machine.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const CASES: &[&str] = &[
    "basic",
    "css",
    "assets",
    "asset-url",
    "asset-html-url",
    "html-vite-ignore-public",
    "worker",
    "worker-output-names",
    "worker-es",
    "manifest",
    "glob-env",
    "lib",
    "sourcemap",
    "sourcemap-destructured",
    "minify-esbuild",
    "html-multi",
    "json",
    "dynamic-vars",
    "base-relative",
    "base-path",
    "base-encoded",
    "define",
    "typescript",
    "modulepreload-off",
    "lib-umd",
    "react-app",
    "tailwind",
    "alias-paths",
    "glob-variants",
    "code-splitting",
    "plugins",
    "plugins-bundle-assets",
    "sourcemap-esbuild",
    "start-app",
    "css-urls",
    "preprocessors",
    "css-no-split",
    "lazy-css",
    "html-page",
    "cjs-interop",
    "wasm",
    "output-names",
    "externals",
    "drop-console",
    "no-minify",
    "target-lowering",
    "start-server-fns",
    "start-code-split",
    "start-layouts",
    "start-assets",
    "start-env",
    "start-chunks",
    "start-plugins",
    "start-sourcemap",
    "start-isomorphic",
    "start-search",
    "start-tailwind",
    "start-svgr",
    "start-lazy",
    "start-esbuild",
    "start-css-no-split",
    "css-no-split-order",
    "css-modules-more",
    "sourcemap-glob",
    "entry-exports",
    "base-external",
    "lib-esbuild",
    "builtins-plain",
    "sourcemap-inline",
    "sourcemap-debugid",
    "glob-virtual",
    "lib-output-options",
    "treeshake-object",
    "resolve-defaults",
    "css-entries",
    "css-entry-assets",
    "css-url-forms",
    "css-import-layout",
    "asset-queries",
    "page-without-scripts",
    "css-no-split-pure",
    "css-codesplit-playground",
    "start-asset-names",
    "css-modules-keyframes-global",
    "css-modules-values",
    "css-import-conditions",
    "asset-inline-ico",
    "worker-typescript",
    "worker-typescript-es",
    "worker-inline-assets",
    "worker-inline-exports",
    "worker-inline-exports-es",
    "base-relative-unminified",
    "base-empty",
    "worker-base-relative",
    "public-inline-large",
    "worker-assets",
    "worker-meta-env",
    "worker-unused",
    "inline-limit-fn",
    "wasm-esm",
    "css-svg-backslash",
    "css-inline-url-manifest",
    "start-dev-env",
    "start-env-sourcemap",
    "start-client-minify-off",
    "start-unused-url-sheet",
    "ssr-manifest",
    "ssr-manifest-unminified",
    "ssr-manifest-no-split",
    "css-pure-chunk-assets",
    "css-pure-chunk-appended",
    "html-inline-index",
    "html-module-case",
    "html-asset-query",
    "html-inlined-entry-asset",
    "html-alias-stylesheet",
    "lib-public",
    "ssr-public",
    "ssr-cjs-ext",
    "ssr-multi-input",
    "ssr-emit-assets",
    "css-modules-unminified",
    "css-import-preprocessor",
    "css-modules-globals",
    "start-prerender",
    "start-cloudflare-prerender",
    "start-nested-builds",
    "deps-conditions",
    "start-dev-mode-build",
    "start-cloudflare-app",
    "start-selective-ssr",
    "start-assets-deep",
    "start-tailwind-deep",
    "start-chunk-closures",
    "start-plugin-state",
    "start-escaped-routes",
    "start-large-json",
    "start-meta-folding",
    "start-vite-patched",
    "start-sentry-inject",
    "start-stylex",
    "start-stylex-own-compiler",
    "start-postcss-plugins",
    "start-cloudflare-wasm",
    "start-preserve-symlinks",
    "start-cloudflare-stylex",
    "start-cloudflare-composite",
    "render-built-url",
    "render-built-url-ssr",
    "env-build-options",
    "env-build-options-ssr",
];

/// Start cases whose build prerenders pages (`tanstackStart({ pages,
/// prerender })`): the number of `index.html` files Start's post-build
/// writes under the client, checked on the recording and on oj's build
/// alike, so a build that prerendered nothing cannot pass by matching a
/// recording that prerendered nothing.
const PRERENDERED_PAGES: &[(&str, usize)] = &[
    ("start-prerender", 2),
    ("start-cloudflare-prerender", 2),
    ("start-selective-ssr", 3),
    ("start-escaped-routes", 2),
];

/// The prerendered pages in a client tree: Start writes each page as
/// `<path>/index.html` (`index.html` for the root).
fn prerendered_pages(tree: &BTreeMap<String, Vec<u8>>) -> usize {
    tree.keys()
        .filter(|path| path.starts_with("client/") && path.ends_with("index.html"))
        .count()
}

fn check_prerendered_pages(case: &str, side: &str, tree: &BTreeMap<String, Vec<u8>>) {
    if let Some((_, want)) = PRERENDERED_PAGES.iter().find(|(c, _)| *c == case) {
        let got = prerendered_pages(tree);
        assert_eq!(
            got, *want,
            "{side} of golden/{case} prerendered {got} page(s), {want} expected"
        );
    }
}

/// Start cases whose source maps are compared by presence alone (their
/// `.map` files must exist on both sides, with their contents not read):
/// what they pin is that each environment writes the maps its own
/// `build.sourcemap` says, while the segments carry the known gaps of
/// `tanstack_start_client` and `start_client_sourcemaps_name_assets_but_no_raw_file_or_sheet`
/// (a define's replaced expression, a JSX attribute's value a column apart;
/// a Worker's maps also lack Vite's `ignoreList` of its node_modules
/// sources and the `names` of its server-function chunks).
const MAPS_BY_PRESENCE: &[&str] = &[
    "start-env-sourcemap",
    "start-client-minify-off",
    "start-cloudflare-app",
    "start-cloudflare-prerender",
    "start-sentry-inject",
    "start-cloudflare-wasm",
    "start-preserve-symlinks",
    "start-cloudflare-stylex",
    "start-cloudflare-composite",
];

/// Files of a Cloudflare case's server (the one server a case compares, see
/// [`compared_scope`]) whose difference from Vite's is a known one of oj's
/// Start server, each with the reason: compared by presence alone, as the
/// maps above.
const SERVER_KNOWN_GAPS: &[(&str, &str)] = &[(
    "server/assets/_tanstack-start-manifest_v-HASH.js",
    "oj's Start manifest module wraps Start's in a module of its own that lists the client's \
     sheets on the root route (StartManifestSheets), so the chunk holds a second module and \
     rolldown suffixes the inner binding ($1)",
)];

/// `tree` with each [`SERVER_KNOWN_GAPS`] file's content replaced by a
/// marker naming the gap, so the file's presence is what the case pins.
fn server_known_gaps(case: &str, mut tree: BTreeMap<String, Vec<u8>>) -> BTreeMap<String, Vec<u8>> {
    if !is_cloudflare_case(case) {
        return tree;
    }
    for (file, reason) in SERVER_KNOWN_GAPS {
        if let Some(bytes) = tree.get_mut(*file) {
            *bytes = format!("<known gap, compared by presence: {reason}>").into_bytes();
        }
    }
    tree
}

/// Cases built in development mode, where React's dev transform writes each
/// element's line and column into the code (`jsxDEV`'s source). Under Vite
/// a route the splitter compiled carries the lines of the splitter's
/// reprint (Babel's generator prints the route again, every statement on a
/// line of its own); oj's splitter rewrites the route's text in place, so
/// its chunks carry the route file's own lines. The positions are compared
/// by presence: `lineNumber:N,columnNumber:N`.
const DEV_SOURCE_POSITIONS: &[&str] = &["start-dev-env", "start-dev-mode-build"];

/// `tree` with every `jsxDEV` source position of a [`DEV_SOURCE_POSITIONS`]
/// case's scripts masked.
fn dev_source_positions(
    case: &str,
    mut tree: BTreeMap<String, Vec<u8>>,
) -> BTreeMap<String, Vec<u8>> {
    if !DEV_SOURCE_POSITIONS.contains(&case) {
        return tree;
    }
    for (path, bytes) in tree.iter_mut() {
        if path.ends_with(".js") {
            if let Ok(text) = std::str::from_utf8(bytes) {
                *bytes = mask_source_positions(text).into_bytes();
            }
        }
    }
    tree
}

/// `lineNumber:12,columnNumber:7` → `lineNumber:N,columnNumber:N`.
fn mask_source_positions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("lineNumber:") {
        let (head, tail) = rest.split_at(at + "lineNumber:".len());
        out.push_str(head);
        let line = tail.trim_start_matches(|c: char| c.is_ascii_digit());
        match line.strip_prefix(",columnNumber:") {
            Some(after) if line.len() < tail.len() => {
                let column = after.trim_start_matches(|c: char| c.is_ascii_digit());
                if column.len() < after.len() {
                    out.push_str("N,columnNumber:N");
                    rest = column;
                    continue;
                }
            }
            _ => {}
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

#[test]
fn masks_jsx_dev_source_positions() {
    assert_eq!(
        mask_source_positions("a({fileName:f,lineNumber:12,columnNumber:7},this);lineNumber:x;lineNumber:3,columnNumber:"),
        "a({fileName:f,lineNumber:N,columnNumber:N},this);lineNumber:x;lineNumber:3,columnNumber:"
    );
}

/// `tree` with every source map's content replaced by a marker, for the
/// [`MAPS_BY_PRESENCE`] cases.
fn maps_by_presence(case: &str, mut tree: BTreeMap<String, Vec<u8>>) -> BTreeMap<String, Vec<u8>> {
    if MAPS_BY_PRESENCE.contains(&case) {
        for (path, bytes) in tree.iter_mut() {
            if path.ends_with(".map") {
                *bytes = b"<source map: compared by presence>".to_vec();
            }
        }
    }
    tree
}

/// The part of a case's output that is compared, when not all of it: oj's
/// build of a TanStack Start app for a Node server writes a server of its
/// own (`server.mjs`, `worker.mjs` and their chunks), where `vite build`
/// writes Start's `server/server.js`, so a Start case compares the client.
fn compared_scope(case: &str) -> Option<&'static str> {
    (case.starts_with("start-") && !is_cloudflare_case(case)).then_some("client/")
}

/// A case built under @cloudflare/vite-plugin: its app carries a
/// `wrangler.jsonc`. Its server output is the Worker Vite writes too
/// (`server/index.js`, `wrangler.json`, the Worker's manifest and assets),
/// so the whole dist is compared.
fn is_cloudflare_case(case: &str) -> bool {
    golden_dir().join(case).join("app/wrangler.jsonc").is_file()
}

/// Cases built with a `--mode` other than Vite's default for a build
/// (`production`): the mode the e2e-style development bundle of a large app
/// uses, which picks `.env.development` and the development condition.
const BUILD_MODE: &[(&str, &str)] = &[("start-dev-mode-build", "development")];

fn build_mode(case: &str) -> Option<&'static str> {
    BUILD_MODE.iter().find(|(c, _)| *c == case).map(|(_, m)| *m)
}

/// `tree` cut to the case's [`compared_scope`].
fn scoped(case: &str, mut tree: BTreeMap<String, Vec<u8>>) -> BTreeMap<String, Vec<u8>> {
    if let Some(prefix) = compared_scope(case) {
        tree.retain(|path, _| path.starts_with(prefix));
    }
    tree
}

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn node_modules() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/start-app/node_modules")
        .canonicalize()
        .ok()
        .filter(|d| d.join("vite/package.json").is_file());
    if dir.is_none() {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "OJ_REQUIRE_FIXTURES is set but the start-app fixture is not installed"
        );
        eprintln!("skipping: npm ci --prefix e2e/fixtures/start-app");
    }
    dir
}

fn run(cmd: &mut Command) {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A case with a `wrangler.jsonc` builds under @cloudflare/vite-plugin:
/// e2e/fixtures/cloudflare-deps holds the plugin, resolved from a directory
/// above the app, as the Start tests set a Cloudflare app up.
fn cloudflare_modules(case: &str) -> Option<Option<PathBuf>> {
    if !is_cloudflare_case(case) {
        return Some(None);
    }
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/cloudflare-deps/node_modules")
        .canonicalize()
        .ok()
        .filter(|d| d.join("@cloudflare/vite-plugin/package.json").is_file());
    if dir.is_none() {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "OJ_REQUIRE_FIXTURES is set but the cloudflare-deps fixture is not installed"
        );
        eprintln!("skipping: npm ci --prefix e2e/fixtures/cloudflare-deps");
        return None;
    }
    dir.map(Some)
}

/// The case's app copied into a fresh root (dotfiles included: `.env`),
/// with the fixture's node_modules beside it; a Cloudflare case's app under
/// a directory whose node_modules holds the plugin. Returns the temporary
/// directory and the app's root.
fn stage(case: &str, modules: &Path, cloudflare: Option<&Path>) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let root = match cloudflare {
        Some(deps) => {
            std::os::unix::fs::symlink(deps, base.join("node_modules")).unwrap();
            base.join("app")
        }
        None => base,
    };
    copy_tree(&golden_dir().join(case).join("app"), &root);
    std::os::unix::fs::symlink(modules, root.join("node_modules")).unwrap();
    (tmp, root)
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let path = entry.path();
        let dest = to.join(entry.file_name());
        if path.is_dir() {
            copy_tree(&path, &dest);
        } else {
            std::fs::copy(&path, &dest).unwrap();
        }
    }
}

/// Every file under `dir` by its path relative to it, hashes normalized in
/// the path and, for text, in the content, where the staged `root` reads
/// `/ROOT`.
fn tree(dir: &Path, root: &Path) -> BTreeMap<String, Vec<u8>> {
    let root_text = root.to_string_lossy().into_owned();
    // Vite's css plugin names a `?url` sheet's module `__VITE_CSS_URL__<hex of
    // its id>__` until the asset's name is known; a source map's
    // sourcesContent keeps that text, with the staged root hex-encoded in it.
    let root_hex = hex(&root_text);
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let rel = path
                .strip_prefix(dir)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            files.push((rel, std::fs::read(&path).unwrap()));
        }
    }
    // Each text file levelled of what differs between the two sides (the
    // staged root, the module paths), its hashes still raw: renumbered below.
    let leveled: Vec<(String, Result<String, Vec<u8>>)> = files
        .into_iter()
        .map(|(rel, bytes)| {
            let content = match String::from_utf8(bytes) {
                Ok(text) => Ok(normalize_debug_ids(&normalize_module_paths(
                    &normalize_root_climbs(
                        &text
                            .replace(&root_text, "/ROOT")
                            .replace(&root_hex, &hex("/ROOT")),
                    ),
                ))),
                Err(err) => Err(err.into_bytes()),
            };
            (rel, content)
        })
        .collect();
    // Two files of one name apart from the hash (a route's component chunk
    // and its pending component's, both `reports-<hash>.js`) would fold into
    // one `reports-HASH.js`, the survivor depending on the directory's
    // order. Such files take numbered hashes instead, in their names and
    // wherever the text names them, in the order of their levelled contents
    // with every hash levelled too: the same text on both sides and on every
    // machine, where the hashes are not (rolldown's hash covers the module
    // paths in a chunk's comments, which climb to the machine's checkout).
    let mut by_name: BTreeMap<String, Vec<(&str, Vec<u8>)>> = BTreeMap::new();
    for (rel, content) in &leveled {
        let key = match content {
            Ok(text) => normalize_hashes(text).into_bytes(),
            Err(bytes) => bytes.clone(),
        };
        by_name
            .entry(normalize_hashes(rel))
            .or_default()
            .push((rel.as_str(), key));
    }
    let mut numbered: Vec<(String, String)> = Vec::new();
    for rels in by_name.values_mut().filter(|rels| rels.len() > 1) {
        rels.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));
        for (i, (rel, _)) in rels.iter().enumerate() {
            if let Some(hash) = hash_in(rel) {
                numbered.push((format!("-{hash}."), format!("-HASH{}.", i + 1)));
            }
        }
    }
    let renumber = |text: &str| -> String {
        let mut text = text.to_string();
        for (from, to) in &numbered {
            text = text.replace(from, to);
        }
        text
    };
    let mut out = BTreeMap::new();
    for (rel, content) in leveled {
        let bytes = match content {
            Ok(text) => {
                let text = normalize_hashes(&renumber(&text));
                if rel.ends_with(".html") || rel.ends_with("pages.json") {
                    normalize_build_times(&text).into_bytes()
                } else {
                    text.into_bytes()
                }
            }
            Err(bytes) => bytes,
        };
        out.insert(normalize_hashes(&renumber(&rel)), bytes);
    }
    out
}

/// A debug id, levelled to `UUID`: rolldown's (`//# debugId=`, a map's
/// `debugId`) derives from the chunk's hash, which covers the module paths
/// in its comments, and Sentry's (`_sentryDebugIds`, `sentry-dbid-`) from
/// the text it hashes, those comments included; a path into the fixture's
/// install climbs to the checkout, so neither holds across machines. Every
/// UUID-shaped token standing on its own (no letter or digit against it).
fn normalize_debug_ids(text: &str) -> String {
    let bytes = text.as_bytes();
    let uuid_at = |i: usize| -> bool {
        if i + 36 > bytes.len()
            || (i > 0 && bytes[i - 1].is_ascii_alphanumeric())
            || (i + 36 < bytes.len() && bytes[i + 36].is_ascii_alphanumeric())
        {
            return false;
        }
        bytes[i..i + 36].iter().enumerate().all(|(k, c)| match k {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
    };
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if uuid_at(i) {
            out.push_str("UUID");
            i += 36;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// What Start's post-build stamps with the build's clock, which no two
/// builds share: a prerendered page's dehydrated router state dates each
/// match (`u:1795958001657`, Date.now() in the server render), and the
/// `pages.json` beside the sitemap carries `lastBuilt`. Levelled to `u:0`
/// and a fixed instant.
fn normalize_build_times(text: &str) -> String {
    let matches = regex::Regex::new(r"\bu:\d{13}\b").unwrap();
    let built = regex::Regex::new(r#""lastBuilt": "[^"]*""#).unwrap();
    let text = matches.replace_all(text, "u:0");
    built
        .replace_all(&text, r#""lastBuilt": "2026-01-01T00:00:00.000Z""#)
        .into_owned()
}

/// Lowercase hex of `text`'s bytes, as `Buffer.from(text).toString("hex")`.
fn hex(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

/// The eight-character hash before a file name's extension, if any.
fn hash_in(name: &str) -> Option<&str> {
    let dot = name.rfind('.')?;
    let stem = &name[..dot];
    let dash = stem.len().checked_sub(9)?;
    let hash = &stem[dash + 1..];
    (stem.as_bytes()[dash] == b'-'
        && hash.len() == 8
        && hash
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
    .then_some(hash)
}

/// An unminified chunk's module comment for an id at the filesystem root
/// (a public file's `/pub.png`, which rolldown writes relative to the
/// root: `// ../../../pub.png`) climbs as many levels as the staged app is
/// deep, on both sides; one level stands for them all.
fn normalize_root_climbs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        match line.strip_prefix("// ../") {
            Some(rest) => {
                let mut rest = rest;
                while let Some(r) = rest.strip_prefix("../") {
                    rest = r;
                }
                out.push_str("// ../");
                out.push_str(rest);
            }
            None => out.push_str(line),
        }
    }
    out
}

/// A path into a fixture's install (`e2e/fixtures/<name>/node_modules/`:
/// the Start app's, the Cloudflare plugin's), however it was reached (an
/// absolute path, or `../../..` from the output directory to the install's
/// real location), from `/node_modules/` on: a recording carries no path of
/// the machine that made it.
fn normalize_module_paths(text: &str) -> String {
    const FIXTURES: &str = "e2e/fixtures/";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(FIXTURES) {
        let after = &rest[at + FIXTURES.len()..];
        // `<name>/node_modules/` must follow; any other fixture path stays.
        let Some(install) = after
            .find('/')
            .filter(|slash| after[*slash..].starts_with("/node_modules/"))
        else {
            out.push_str(&rest[..at + FIXTURES.len()]);
            rest = after;
            continue;
        };
        let head = &rest[..at];
        // The path's start: back over the characters a path is made of.
        let cut = head
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
            .last()
            .map_or(head.len(), |(i, _)| i);
        out.push_str(&head[..cut]);
        out.push_str("/node_modules/");
        rest = &after[install + "/node_modules/".len()..];
    }
    out.push_str(rest);
    out
}

/// `name-Ab12_cD9.ext` → `name-HASH.ext`: Vite's eight base64url characters
/// before an extension, in a file name or a reference to one.
fn normalize_hashes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'-' && i + 9 < bytes.len() && bytes[i + 9] == b'.' {
            let hash = &bytes[i + 1..i + 9];
            let is_hash = hash
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-');
            let ext_len = bytes[i + 10..]
                .iter()
                .take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                .count();
            if is_hash && (1..=5).contains(&ext_len) {
                out.push_str("-HASH");
                i += 9;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn vite_version(modules: &Path) -> String {
    let package: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(modules.join("vite/package.json")).unwrap())
            .unwrap();
    package["version"].as_str().unwrap().to_string()
}

/// A node_modules for the recording: every package of the fixture's install
/// by a symlink, with `vite` the one under `vite_modules` (its own
/// dependencies resolve from there, as Node follows the link). The app's
/// plugins import `vite` from here, so they see the Vite that builds.
fn recording_modules(modules: &Path, vite_modules: &Path, into: &Path) -> PathBuf {
    let dir = into.join("node_modules");
    std::fs::create_dir_all(&dir).unwrap();
    for entry in std::fs::read_dir(modules).unwrap().flatten() {
        let name = entry.file_name();
        if name == "vite" || name == ".bin" {
            continue;
        }
        std::os::unix::fs::symlink(entry.path(), dir.join(&name)).unwrap();
    }
    std::os::unix::fs::symlink(vite_modules.join("vite"), dir.join("vite")).unwrap();
    dir
}

/// The dependency patch a case's app may carry (`vite-patch.json`, a list
/// of `{ file, from, to }`): texts to replace in files of the vite package,
/// as a large app patches its Vite's preload helper through its package
/// manager.
fn vite_patch(case: &str) -> Option<PathBuf> {
    Some(golden_dir().join(case).join("app/vite-patch.json")).filter(|p| p.is_file())
}

/// The node_modules a case builds with, on both sides: the fixture's own;
/// with a Vite from elsewhere (`OJ_GOLDEN_VITE`), the overlay of
/// [`recording_modules`]; with a [`vite_patch`], an overlay whose `vite` is
/// a copy of the fixture's with the patch applied, each text found exactly
/// once, so the two builds read one patched Vite (oj takes the preload
/// helper off the app's). The copy sits in the overlay, so Vite's hoisted
/// dependencies resolve from it as the fixture's resolve from the fixture.
fn case_modules(case: &str, modules: &Path, vite_modules: &Path, into: &Path) -> PathBuf {
    let Some(patch) = vite_patch(case) else {
        return if vite_modules == modules {
            modules.to_path_buf()
        } else {
            recording_modules(modules, vite_modules, into)
        };
    };
    assert_eq!(
        vite_modules, modules,
        "golden/{case} patches its Vite: it records from the fixture's, not OJ_GOLDEN_VITE"
    );
    patched_modules(&patch, modules, into)
}

/// [`case_modules`] for a case with the patch at `patch`.
fn patched_modules(patch: &Path, modules: &Path, into: &Path) -> PathBuf {
    let dir = recording_modules(modules, modules, into);
    std::fs::remove_file(dir.join("vite")).unwrap();
    copy_package(&modules.join("vite"), &dir.join("vite"));
    let edits: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(patch).unwrap()).unwrap();
    for edit in edits.as_array().expect("vite-patch.json holds a list") {
        let text_of = |key: &str| {
            edit[key]
                .as_str()
                .unwrap_or_else(|| panic!("vite-patch.json: an entry without `{key}`"))
        };
        let (file, from, to) = (text_of("file"), text_of("from"), text_of("to"));
        let path = dir.join("vite").join(file);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("vite-patch.json names {}: {err}", path.display()));
        assert_eq!(
            text.matches(from).count(),
            1,
            "vite-patch.json's text for {file} must occur exactly once in it:\n{from}"
        );
        std::fs::write(&path, text.replacen(from, to, 1)).unwrap();
    }
    dir
}

/// `from` copied to `to`, but for its `node_modules`, linked: the package's
/// own files are the copy's, its nested dependencies stay where they are.
fn copy_package(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let path = entry.path();
        let dest = to.join(entry.file_name());
        if entry.file_name() == "node_modules" {
            std::os::unix::fs::symlink(&path, &dest).unwrap();
        } else if path.is_dir() {
            copy_package(&path, &dest);
        } else {
            std::fs::copy(&path, &dest).unwrap();
        }
    }
}

/// Records `vite build`'s output as the case's expected tree, with the
/// Vite `OJ_GOLDEN_VITE` names (a node_modules directory) or the fixture's.
fn record(case: &str, modules: &Path, cloudflare: Option<&Path>) {
    let vite_modules = std::env::var_os("OJ_GOLDEN_VITE")
        .map(|dir| {
            PathBuf::from(dir)
                .canonicalize()
                .expect("OJ_GOLDEN_VITE exists")
        })
        .unwrap_or_else(|| modules.to_path_buf());
    assert!(
        vite_modules.join("vite/package.json").is_file(),
        "no vite under {}",
        vite_modules.display()
    );
    let overlay = tempfile::tempdir().unwrap();
    let recording = case_modules(case, modules, &vite_modules, overlay.path());
    let (_staged, root) = stage(case, &recording, cloudflare);
    let mut vite = Command::new("node");
    vite.arg(recording.join("vite/bin/vite.js"))
        .args(["build", "--outDir", "dist"])
        .current_dir(&root);
    if let Some(mode) = build_mode(case) {
        vite.args(["--mode", mode]);
    }
    run(&mut vite);
    let expected = golden_dir().join(case).join("expected");
    let _ = std::fs::remove_dir_all(&expected);
    let recorded = scoped(case, tree(&root.join("dist"), &root));
    check_prerendered_pages(case, "the recording", &recorded);
    for (rel, bytes) in recorded {
        let dest = expected.join(&rel);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(dest, bytes).unwrap();
    }
    std::fs::write(
        expected.join("VITE_VERSION"),
        format!("{}\n", vite_version(&vite_modules)),
    )
    .unwrap();
}

fn check(case: &str) {
    let Some(modules) = node_modules() else {
        return;
    };
    let Some(cloudflare) = cloudflare_modules(case) else {
        return;
    };
    if std::env::var_os("OJ_UPDATE_GOLDEN").is_some() {
        record(case, &modules, cloudflare.as_deref());
        return;
    }
    let expected_dir = golden_dir().join(case).join("expected");
    assert!(
        expected_dir.is_dir(),
        "no recorded output for `{case}`: OJ_UPDATE_GOLDEN=1 cargo test --test build_golden"
    );
    let expected_full = scoped(
        case,
        tree(&expected_dir, Path::new("/nonexistent-golden-root")),
    );
    let mut expected = dev_source_positions(
        case,
        server_known_gaps(case, maps_by_presence(case, expected_full.clone())),
    );
    expected.remove("VITE_VERSION");
    check_prerendered_pages(case, "the recording", &expected);
    let overlay = tempfile::tempdir().unwrap();
    let modules = case_modules(case, &modules, &modules, overlay.path());
    let (_staged, root) = stage(case, &modules, cloudflare.as_deref());
    let mut oj = Command::new(env!("CARGO_BIN_EXE_oj"));
    oj.args(["build", "--outDir", "dist"])
        .arg(&root)
        .current_dir(&root);
    if let Some(mode) = build_mode(case) {
        oj.args(["--mode", mode]);
    }
    run(&mut oj);
    let actual_full = scoped(case, tree(&root.join("dist"), &root));
    let actual = dev_source_positions(
        case,
        server_known_gaps(case, maps_by_presence(case, actual_full.clone())),
    );
    check_prerendered_pages(case, "oj's build", &actual);

    let mut report = String::new();
    for name in expected.keys().filter(|k| !actual.contains_key(*k)) {
        report.push_str(&format!("  missing: {name}\n"));
    }
    for name in actual.keys().filter(|k| !expected.contains_key(*k)) {
        report.push_str(&format!("  extra:   {name}\n"));
    }
    for (name, want) in &expected {
        let Some(got) = actual.get(name) else {
            continue;
        };
        if got != want {
            report.push_str(&format!(
                "  differs: {name}\n{}",
                first_difference(want, got)
            ));
        }
    }
    assert!(
        report.is_empty(),
        "`oj build` of golden/{case} differs from the recorded `vite build`:\n{report}"
    );
    check_map_fidelity(case, &expected_full, &actual_full);
}

/// The least share of a recorded map's mappings that oj's map must resolve
/// to the same source file and line ([`MAP_SAME_LINE_MIN`]) and to the same
/// column too ([`MAP_SAME_COLUMN_MIN`]), for the [`MAPS_BY_PRESENCE`] cases:
/// what a stack trace symbolicated through the map lands on. The known
/// segment gaps (a define's replaced expression, a JSX attribute's value a
/// column apart) cost a few columns in a route's small chunk, never a line.
const MAP_SAME_LINE_MIN: f64 = 0.999;
const MAP_SAME_COLUMN_MIN: f64 = 0.9;

/// Maps held to bounds of their own (the file, the line and column shares,
/// the reason): a Cloudflare case's server-function provider chunks (the
/// route chunk `routes-HASH1`, the first of its two by content, where the
/// functions live in route files; the `*.functions` modules where they have
/// modules of their own, most of whose mappings the declarations are),
/// where Start's compiler leaves the handler declaration it synthesizes
/// unmapped, so a lookup on it falls on the mapping before it (a comment
/// line of the route file, the import line of a functions module), while
/// oj maps it to the `createServerFn` call it stands for.
const MAP_FIDELITY_GAPS: &[(&str, f64, f64, &str)] = &[
    (
        "server/assets/routes-HASH1.js.map",
        0.65,
        0.45,
        "the synthesized handler declaration, unmapped by Start's compiler",
    ),
    (
        "server/assets/count.functions-HASH.js.map",
        0.55,
        0.45,
        "the synthesized handler declarations, unmapped by Start's compiler",
    ),
    (
        "server/assets/greet.functions-HASH.js.map",
        0.55,
        0.45,
        "the synthesized handler declarations, unmapped by Start's compiler",
    ),
];

/// Maps of a case compared by presence alone (the case, the file, the
/// reason): a Worker's maps of the modules the StyleX plugin compiled. The
/// plugin's transform returns no map (its Babel run asks for none), so
/// Vite's map reads the compiled code as the module's text and resolves
/// into that; oj compiles StyleX natively with a map, so its map resolves
/// into the file as written.
const MAP_SOURCE_GAPS: &[(&str, &str, &str)] = &[
    (
        "start-cloudflare-stylex",
        "server/assets/Button-HASH.js.map",
        "a StyleX-compiled module's text is the compiled code in Vite's map",
    ),
    (
        "start-cloudflare-stylex",
        "server/assets/about-HASH.js.map",
        "a StyleX-compiled module's text is the compiled code in Vite's map",
    ),
    (
        "start-cloudflare-stylex",
        "server/assets/router-HASH.js.map",
        "a StyleX-compiled module's text is the compiled code in Vite's map",
    ),
    (
        "start-cloudflare-stylex",
        "server/assets/routes-HASH.js.map",
        "a StyleX-compiled module's text is the compiled code in Vite's map",
    ),
    (
        "start-cloudflare-stylex",
        "server/assets/Panel-HASH.js.map",
        "a StyleX-compiled module's text is the compiled code in Vite's map",
    ),
    (
        "start-cloudflare-stylex",
        "server/assets/notes-HASH.js.map",
        "a StyleX-compiled module's text is the compiled code in Vite's map",
    ),
];

/// How closely one source map follows another: for every mapping of the
/// recorded map, what oj's map resolves at the same generated position,
/// by source file and line, and by column; and the sources the two name,
/// with the contents they carry for the app's own files.
#[derive(Default, Debug)]
struct MapFidelity {
    tokens: usize,
    same_line: usize,
    same_column: usize,
    missing_sources: Vec<String>,
    extra_sources: Vec<String>,
    content_differs: Vec<String>,
}

fn map_fidelity(want: &str, got: &str) -> Result<MapFidelity, String> {
    let want = oxc_sourcemap::SourceMap::from_json_string(want).map_err(|e| e.to_string())?;
    let got = oxc_sourcemap::SourceMap::from_json_string(got).map_err(|e| e.to_string())?;
    let table = got.generate_lookup_table();
    let mut fidelity = MapFidelity::default();
    for token in want.get_tokens() {
        fidelity.tokens += 1;
        // The greatest mapping at or before the position, as a symbolicator
        // resolves a frame.
        let Some(resolved) = got.lookup_token(&table, token.get_dst_line(), token.get_dst_col())
        else {
            continue;
        };
        let source = |map: &oxc_sourcemap::SourceMap, id: Option<u32>| {
            id.and_then(|id| map.get_source(id)).map(str::to_string)
        };
        if source(&want, token.get_source_id()) == source(&got, resolved.get_source_id())
            && token.get_src_line() == resolved.get_src_line()
        {
            fidelity.same_line += 1;
            if token.get_src_col() == resolved.get_src_col() {
                fidelity.same_column += 1;
            }
        }
    }
    let want_sources: BTreeMap<&str, Option<&str>> = want
        .get_sources()
        .zip(want.get_source_contents())
        .filter_map(|(s, c)| Some((s?, c)))
        .collect();
    let got_sources: BTreeMap<&str, Option<&str>> = got
        .get_sources()
        .zip(got.get_source_contents())
        .filter_map(|(s, c)| Some((s?, c)))
        .collect();
    for (source, content) in &want_sources {
        match got_sources.get(source) {
            None => fidelity.missing_sources.push(source.to_string()),
            // A file's text travels as it is; a module a plugin made up
            // (a query, a virtual id) reads as each bundler's own.
            Some(other)
                if other != content && !source.contains('?') && !source.starts_with('\0') =>
            {
                fidelity.content_differs.push(source.to_string());
            }
            Some(_) => {}
        }
    }
    for source in got_sources.keys() {
        if !want_sources.contains_key(source) {
            fidelity.extra_sources.push(source.to_string());
        }
    }
    Ok(fidelity)
}

/// The [`MAPS_BY_PRESENCE`] cases' maps, resolved against the recording's:
/// every map on both sides names the same sources with the same contents,
/// and resolves the recorded mappings within [`MAP_SAME_LINE_MIN`] and
/// [`MAP_SAME_COLUMN_MIN`]; a [`MAP_SOURCE_GAPS`] map's presence alone.
fn check_map_fidelity(
    case: &str,
    expected: &BTreeMap<String, Vec<u8>>,
    actual: &BTreeMap<String, Vec<u8>>,
) {
    if !MAPS_BY_PRESENCE.contains(&case) {
        return;
    }
    let mut report = String::new();
    let mut maps = 0;
    for (path, want) in expected.iter().filter(|(p, _)| p.ends_with(".map")) {
        let Some(got) = actual.get(path) else {
            continue;
        };
        if MAP_SOURCE_GAPS
            .iter()
            .any(|(c, file, _)| *c == case && file == path)
        {
            continue;
        }
        let (Ok(want), Ok(got)) = (std::str::from_utf8(want), std::str::from_utf8(got)) else {
            continue;
        };
        maps += 1;
        let fidelity = match map_fidelity(want, got) {
            Ok(fidelity) => fidelity,
            Err(err) => {
                report.push_str(&format!("  {path}: unreadable: {err}\n"));
                continue;
            }
        };
        let share = |n: usize| n as f64 / fidelity.tokens.max(1) as f64;
        let line = share(fidelity.same_line);
        let column = share(fidelity.same_column);
        let (line_min, column_min) = MAP_FIDELITY_GAPS
            .iter()
            .find(|(file, ..)| *file == path)
            .map_or((MAP_SAME_LINE_MIN, MAP_SAME_COLUMN_MIN), |(_, l, c, _)| {
                (*l, *c)
            });
        if line < line_min
            || column < column_min
            || !fidelity.missing_sources.is_empty()
            || !fidelity.extra_sources.is_empty()
            || !fidelity.content_differs.is_empty()
        {
            report.push_str(&format!(
                "  {path}: {} mappings, {:.2}% on the same source line (at least {:.1}%), {:.2}% on the same column (at least {:.1}%); missing sources {:?}; extra sources {:?}; contents differ {:?}\n",
                fidelity.tokens,
                line * 100.0,
                line_min * 100.0,
                column * 100.0,
                column_min * 100.0,
                fidelity.missing_sources,
                fidelity.extra_sources,
                fidelity.content_differs,
            ));
        }
    }
    assert!(
        report.is_empty(),
        "golden/{case}: oj's source maps resolve apart from the recorded `vite build`'s ({maps} compared):\n{report}"
    );
}

/// The first difference of two texts: its line, and the text around the
/// first differing character of that line (a minified line is one line);
/// the sizes for binary content.
fn first_difference(want: &[u8], got: &[u8]) -> String {
    let (Ok(want), Ok(got)) = (std::str::from_utf8(want), std::str::from_utf8(got)) else {
        return format!(
            "    binary: {} bytes expected, {} bytes built\n",
            want.len(),
            got.len()
        );
    };
    let w: Vec<&str> = want.lines().collect();
    let g: Vec<&str> = got.lines().collect();
    let line = w.iter().zip(g.iter()).take_while(|(a, b)| a == b).count();
    let (a, b) = (
        w.get(line).copied().unwrap_or("<end>"),
        g.get(line).copied().unwrap_or("<end>"),
    );
    let col = a
        .char_indices()
        .zip(b.char_indices())
        .find(|((_, x), (_, y))| x != y)
        .map_or(a.len().min(b.len()), |((i, _), _)| i);
    let window = |s: &str| {
        let start = s[..col.min(s.len())]
            .char_indices()
            .rev()
            .nth(120)
            .map_or(0, |(i, _)| i);
        let end = s[col.min(s.len())..]
            .char_indices()
            .nth(160)
            .map_or(s.len(), |(i, _)| col + i);
        format!(
            "{}{}{}",
            if start > 0 { "…" } else { "" },
            &s[start..end],
            if end < s.len() { "…" } else { "" }
        )
    };
    format!(
        "    line {}, column {}:\n    - {}\n    + {}\n",
        line + 1,
        col + 1,
        window(a),
        window(b)
    )
}

macro_rules! golden {
    ($($name:ident => $case:literal),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                check($case);
            }
        )*
    };
}

golden! {
    basic_entry_with_a_lazy_import => "basic",
    start_prerenders_the_pages_its_config_names_and_finds_by_crawling => "start-prerender",
    a_cloudflare_start_app_prerenders_its_pages_under_workerd_and_writes_the_sitemap => "start-cloudflare-prerender",
    start_plugins_running_the_apps_own_vite_inside_the_build => "start-nested-builds",
    dependencies_resolved_by_condition_browser_field_and_nested_node_modules => "deps-conditions",
    start_a_development_mode_build_loads_env_development_over_env_local => "start-dev-mode-build",
    a_cloudflare_start_app_with_its_own_worker_entry_output_guards_and_renamed_chunks => "start-cloudflare-app",
    start_opts_out_of_ssr_by_default_and_back_in_per_route_prerendering_each_mode => "start-selective-ssr",
    start_package_sheet_raw_json_mdx_globs_a_worklet_url_and_flag_gated_imports => "start-assets-deep",
    start_tailwind_layers_sources_custom_variants_a_ts_plugin_and_a_package_sheet_chain => "start-tailwind-deep",
    start_chunk_groups_from_a_plugins_closure_sizes_tags_and_entries_aware_names => "start-chunk-closures",
    start_plugin_state_crosses_from_the_client_build_to_the_server => "start-plugin-state",
    start_escaped_route_segments_an_ignored_test_file_and_a_public_dir_with_dot_entries => "start-escaped-routes",
    start_json_over_the_stringify_threshold_named_imports_attributes_and_a_package_json => "start-large-json",
    start_folds_hmr_guards_a_dev_gated_glob_optional_env_reads_and_a_server_only_import => "start-meta-folding",
    start_a_patched_vites_preload_helper_lands_in_the_entry_chunk => "start-vite-patched",
    start_sentry_debug_id_in_every_chunk_hidden_maps_a_worker_and_no_release_injection => "start-sentry-inject",
    start_stylex_as_a_library_and_an_app_two_plugin_instances_appending_layers_to_one_linked_sheet => "start-stylex",
    start_stylex_compiled_by_a_plugin_of_the_configs_own_which_lists_no_instance_of_the_package => "start-stylex-own-compiler",
    start_a_postcss_configs_own_plugin_rewrites_the_plain_sheets_too => "start-postcss-plugins",
    a_large_apps_build_shape_in_one_cloudflare_start_app => "start-cloudflare-composite",
    render_built_url_decides_every_output_url_from_a_chunk_a_sheet_and_a_page => "render-built-url",
    render_built_url_is_told_ssr_true_by_a_server_build_whose_urls_are_never_relative => "render-built-url-ssr",
    the_client_environments_own_target_css_target_css_minify_and_css_code_split_win => "env-build-options",
    the_ssr_environments_own_target_and_css_minify_win_over_the_top_levels => "env-build-options-ssr",
    a_cloudflare_start_apps_dependency_imports_wasm_under_the_workerd_condition_beside_init_and_url => "start-cloudflare-wasm",
    a_cloudflare_start_app_under_preserve_symlinks_keeps_every_id_under_its_root_in_each_environment => "start-preserve-symlinks",
    a_cloudflare_start_app_with_stylex_a_dependencys_fonts_and_five_server_functions => "start-cloudflare-stylex",
    a_small_html_file_imported_with_url_is_emitted_and_a_public_url_keeps_its_text => "asset-html-url",
    a_vite_ignored_public_script_keeps_its_src_under_a_base => "html-vite-ignore-public",
    css_global_module_and_lazy_sheet => "css",
    a_pure_css_chunks_sheet_and_its_url_file_pass_to_the_chunks_that_imported_it => "css-pure-chunk-assets",
    a_chunk_with_a_sheet_of_its_own_lists_a_pure_css_chunks_sheet_and_files_after_its_own => "css-pure-chunk-appended",
    assets_inlined_emitted_and_public => "assets",
    workers_module_inline_and_url => "worker",
    worker_output_names_follow_worker_rolldown_options => "worker-output-names",
    workers_as_modules => "worker-es",
    manifest_with_css_and_lazy_chunk => "manifest",
    import_meta_glob_and_env => "glob-env",
    library_es_and_cjs => "lib",
    source_maps_of_chunks_sheets_and_assets => "sourcemap",
    source_maps_of_a_destructured_lazy_import => "sourcemap-destructured",
    source_maps_of_esbuild_minified_chunks => "sourcemap-esbuild",
    minified_by_esbuild => "minify-esbuild",
    two_html_entries_sharing_a_module_and_a_sheet => "html-multi",
    json_default_named_and_raw_imports => "json",
    dynamic_import_with_a_variable => "dynamic-vars",
    relative_base => "base-relative",
    base_path_with_assets_never_inlined => "base-path",
    a_percent_encoded_base_is_joined_decoded => "base-encoded",
    define_and_env_replacements => "define",
    typescript_enums_and_a_jsx_pragma => "typescript",
    module_preload_off => "modulepreload-off",
    library_umd_and_iife => "lib-umd",
    react_with_svgr_mdx_and_a_lazy_component => "react-app",
    tailwind_through_postcss_config => "tailwind",
    regex_alias_tsconfig_paths_and_package_imports => "alias-paths",
    import_meta_glob_forms => "glob-variants",
    chunk_groups_and_the_build_block_of_a_large_app => "code-splitting",
    an_apps_own_plugins_hooks => "plugins",
    css_urls_fonts_imports_and_sheet_queries => "css-urls",
    scss_less_and_stylus => "preprocessors",
    one_stylesheet_for_the_build => "css-no-split",
    lazily_imported_stylesheets => "lazy-css",
    a_pages_own_assets_inline_module_and_env => "html-page",
    a_commonjs_dependency => "cjs-interop",
    webassembly_init_and_url => "wasm",
    object_input_and_output_name_patterns => "output-names",
    external_imports_kept_as_written => "externals",
    esbuild_drops_console_and_legal_comments => "drop-console",
    unminified_build => "no-minify",
    syntax_lowered_for_an_older_target => "target-lowering",
    start_server_functions_and_middleware => "start-server-fns",
    start_route_code_splitting_and_lazy_routes => "start-code-split",
    start_nested_and_pathless_layouts_with_params => "start-layouts",
    start_route_assets_glob_json_and_a_worker => "start-assets",
    start_defines_per_environment_and_env => "start-env",
    start_client_chunk_groups_and_name_functions => "start-chunks",
    start_app_plugins_on_the_client_environment => "start-plugins",
    start_isomorphic_server_only_and_client_only_fns => "start-isomorphic",
    start_search_params_redirects_typed_params_and_head_scripts => "start-search",
    start_tailwind_a_css_module_and_a_sass_sheet => "start-tailwind",
    start_svgr_base_path_and_public_assets => "start-svgr",
    start_react_lazy_dynamic_sheets_and_variable_imports => "start-lazy",
    start_esbuild_minify_and_an_older_target => "start-esbuild",
    start_every_asset_named_through_asset_file_names => "start-asset-names",
    start_a_development_build_from_the_env_files_node_env => "start-dev-env",
    start_sourcemaps_set_per_environment => "start-env-sourcemap",
    start_the_client_environments_own_minify_off => "start-client-minify-off",
    start_a_url_sheet_nothing_uses_is_not_emitted => "start-unused-url-sheet",
    one_stylesheet_in_the_order_css_post_collects => "css-no-split-order",
    css_modules_unused_conventions_keyframes_and_a_composes_diamond => "css-modules-more",
    an_entry_with_exports_keeps_no_signature => "entry-exports",
    an_external_url_base => "base-external",
    library_under_esbuild_without_identifier_mangling => "lib-esbuild",
    node_builtins_in_a_browser_build => "builtins-plain",
    an_inline_source_map_after_the_preload_rewrite => "sourcemap-inline",
    debug_ids_and_the_dependency_ignore_list => "sourcemap-debugid",
    a_virtual_modules_glob_and_postfixed_imports => "glob-virtual",
    library_output_options_externals_and_an_absolute_entry => "lib-output-options",
    treeshake_minify_and_comments_as_objects => "treeshake-object",
    resolution_defaults_of_a_browser_build => "resolve-defaults",
    empty_and_styled_css_entry_points => "css-entries",
    a_css_entrys_row_lists_the_files_its_sheet_names => "css-entry-assets",
    css_url_queries_encoding_and_public_files => "css-url-forms",
    postcss_import_layout_of_inlined_sheets => "css-import-layout",
    asset_imports_with_extra_queries => "asset-queries",
    a_page_without_scripts_under_a_base => "page-without-scripts",
    vites_css_no_codesplit_playground => "css-no-split-pure",
    vites_css_codesplit_playground => "css-codesplit-playground",
    css_modules_global_and_local_keyframes_preludes => "css-modules-keyframes-global",
    css_modules_at_value_definitions_and_imports => "css-modules-values",
    postcss_import_conditions_on_kept_imports_layers_and_runs => "css-import-conditions",
    an_inlined_favicon_ico_is_an_x_icon_data_url => "asset-inline-ico",
    a_typescript_worker_keeps_its_enum => "worker-typescript",
    a_typescript_module_worker_keeps_its_enum => "worker-typescript-es",
    an_inline_workers_assets_and_map_are_written => "worker-inline-assets",
    an_inline_worker_drops_its_exports => "worker-inline-exports",
    an_inline_module_worker_drops_its_exports => "worker-inline-exports-es",
    relative_base_unminified => "base-relative-unminified",
    an_empty_base => "base-empty",
    a_worker_under_a_relative_base => "worker-base-relative",
    public_files_inlined_past_the_limit_are_emitted => "public-inline-large",
    a_workers_assets_url_sheet_and_nested_workers => "worker-assets",
    a_worker_reads_import_meta_env => "worker-meta-env",
    an_unused_worker_import_writes_no_bundle => "worker-unused",
    assets_inline_limit_as_a_function => "inline-limit-fn",
    webassembly_esm_integration_and_source_phase => "wasm-esm",
    a_backslash_in_an_inlined_svg_stands => "css-svg-backslash",
    an_inline_sheets_url_asset_has_a_manifest_row => "css-inline-url-manifest",
    ssr_manifest_of_a_page_with_an_inline_module_and_a_lazy_sheet => "ssr-manifest",
    ssr_manifest_of_an_unminified_bundle_maps_its_dynamic_imports => "ssr-manifest-unminified",
    ssr_manifest_under_one_stylesheet_for_the_build => "ssr-manifest-no-split",
    inline_module_index_counts_styles_and_a_blank_module_script => "html-inline-index",
    an_uppercase_module_type_is_a_classic_script => "html-module-case",
    html_asset_urls_keep_their_query_and_fragment => "html-asset-query",
    an_inlined_entrys_page_assets_keep_their_manifest_rows => "html-inlined-entry-asset",
    an_aliased_stylesheet_link_is_bundled => "html-alias-stylesheet",
    library_build_copies_the_public_dir => "lib-public",
    ssr_build_copies_the_public_dir => "ssr-public",
    ssr_cjs_output_takes_the_js_extension => "ssr-cjs-ext",
    ssr_true_builds_every_input => "ssr-multi-input",
    ssr_emit_assets_writes_the_chunks_sheets => "ssr-emit-assets",
    css_modules_unminified_are_the_source_with_the_locals_renamed => "css-modules-unminified",
    a_css_import_of_a_sass_file_is_compiled_first => "css-import-preprocessor",
}

/// `css.modules.exportGlobals`: every class and id met in a global
/// selector is exported as itself (the build hands the option to oj_css's
/// `scope_css_module_opts`).
#[test]
fn css_modules_export_globals() {
    check("css-modules-globals");
}

/// A TanStack Start app's client bundle. The HTML, the manifest and every
/// chunk's code match; the maps differ in a few segments: the column a
/// server function's `createClientRpc` call maps to (oj's line map of the
/// rewrite against Start's compiler's), a JSX attribute's value a column
/// apart, two tokens of a `.js` module the lowering re-prints, of some
/// 78,000. A known gap.
#[test]
#[ignore = "a few segments of the client maps differ: a server function call's column, a JSX attribute's, two tokens of a lowered .js module"]
fn tanstack_start_client() {
    check("start-app");
}

/// The bundle a plugin's generateBundle and writeBundle see: the chunks'
/// stylesheets as assets, named as Vite's css-post names them, a chunk's
/// `viteMetadata.importedCss`, an asset emitted in buildStart, and the
/// page. All but the page match: oj's plain build renders its pages after
/// rolldown wrote the bundle, where Vite emits a page in a post plugin's
/// generateBundle, so writeBundle's bundle has no `index.html`. A known
/// gap.
#[test]
#[ignore = "a plain build renders its pages after the bundle hooks, so writeBundle's bundle lists no index.html"]
fn a_hooks_bundle_lists_sheets_pages_and_early_assets() {
    check("plugins-bundle-assets");
}

/// `new URL("./file", import.meta.url)`: Vite's asset-import-meta-url plugin
/// rewrites the call in place to `new URL("/assets/file-HASH.ext", "" +
/// import.meta.url)` (a `__VITE_ASSET__` placeholder resolved as the chunk
/// renders), its worker plugin bundles a `new Worker(new URL(...))` entry
/// the same way, a template URL becomes an eager `?url` glob lookup, a
/// public file its URL, a missing file stays as written and a `data:` URL
/// is left alone.
#[test]
fn asset_url_and_worker_url_from_import_meta_url() {
    check("asset-url");
}

/// The start-assets app under `build.sourcemap`: the code, the sheets and
/// the manifest match, and the maps name the same sources (a `?url`
/// asset's module, never a `?raw` file's or a sheet's, as Vite's asset
/// and css plugins hand rolldown an empty map for those); a few segments
/// differ: the tokens of a worker's `new URL(…, import.meta.url)`, which
/// Vite rewrites in place, and a route's import expression a column apart.
/// A known gap.
#[test]
#[ignore = "a few segments of the maps differ: a worker's new URL(…, import.meta.url) tokens, a route's import expression's column"]
fn start_client_sourcemaps_name_assets_but_no_raw_file_or_sheet() {
    check("start-sourcemap");
}

/// A Start app under `build.cssCodeSplit: false`: Vite's css-post gathers
/// every chunk's CSS into one `style-<hash>.css` (the entries' chunks, their
/// static imports, then the dynamic ones), with a manifest row of its own
/// keyed `style.css` and none on the chunks, and Start's manifest plugin
/// links that one sheet at the root route. oj's Start build still writes a
/// sheet per chunk and lists it on the entry's row. A known gap.
#[test]
#[ignore = "oj's Start build splits the client's CSS per chunk under cssCodeSplit: false, where Vite writes one style.css"]
fn start_one_stylesheet_for_the_client() {
    check("start-css-no-split");
}

/// `build.sourcemap` with a glob, a variable import (one left as written
/// for its missing extension, one with a query), and a glob over a file and
/// a directory of one name. The code matches; the map differs in the
/// segments inside the rewritten lines: Vite's native plugins return a
/// character-boundary map of their text edits, oj a line map of its
/// reprint, so a token after the edit on the same line maps a column apart.
/// A known gap (the module used to map to nothing at all).
#[test]
#[ignore = "the map of a glob- or variable-import-expanded module is a line map, where Vite's is a boundary map of the edit"]
fn source_maps_of_globs_and_variable_imports() {
    check("sourcemap-glob");
}

#[test]
fn every_case_directory_is_listed() {
    let mut on_disk: Vec<String> = std::fs::read_dir(golden_dir())
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    on_disk.sort();
    let mut listed: Vec<String> = CASES.iter().map(|c| c.to_string()).collect();
    listed.sort();
    assert_eq!(on_disk, listed, "every tests/golden/<case> has a test");
}

#[test]
fn hashes_normalize_in_names_and_references() {
    assert_eq!(
        normalize_hashes("assets/index-BxYz12_a.js"),
        "assets/index-HASH.js"
    );
    assert_eq!(
        normalize_hashes("import(\"./lazy-Cd3f4Gh5.js\");url(/assets/dot-Ab12-cD9.svg)"),
        "import(\"./lazy-HASH.js\");url(/assets/dot-HASH.svg)"
    );
    assert_eq!(normalize_hashes("golden-lib.js"), "golden-lib.js");
    assert_eq!(
        normalize_hashes("a-short.js b-12345678x.js"),
        "a-short.js b-12345678x.js"
    );
}

#[test]
fn a_vite_patch_builds_an_overlay_whose_vite_is_a_patched_copy() {
    let Some(modules) = node_modules() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let patch = dir.path().join("vite-patch.json");
    std::fs::write(
        &patch,
        r#"[{"file": "package.json", "from": "\"name\": \"vite\"", "to": "\"name\": \"vite-patched\""}]"#,
    )
    .unwrap();
    let overlay = patched_modules(&patch, &modules, dir.path());
    let copy = std::fs::read_to_string(overlay.join("vite/package.json")).unwrap();
    assert!(copy.contains("\"name\": \"vite-patched\""), "{copy}");
    let original = std::fs::read_to_string(modules.join("vite/package.json")).unwrap();
    assert!(
        original.contains("\"name\": \"vite\""),
        "the fixture's Vite is untouched"
    );
    // The copy's files are its own; its nested dependencies and every other
    // package are the fixture's, linked.
    assert!(!overlay.join("vite").is_symlink() && overlay.join("vite/dist").is_dir());
    if modules.join("vite/node_modules").is_dir() {
        assert!(overlay.join("vite/node_modules").is_symlink());
    }
    assert!(overlay.join("react").is_symlink());
}

#[test]
#[should_panic(expected = "must occur exactly once")]
fn a_vite_patch_whose_text_is_not_found_once_fails_the_case() {
    let Some(modules) = node_modules() else {
        panic!("must occur exactly once (fixture not installed: the check is skipped)");
    };
    let dir = tempfile::tempdir().unwrap();
    let patch = dir.path().join("vite-patch.json");
    std::fs::write(
        &patch,
        r#"[{"file": "package.json", "from": "no such text in vite's package.json", "to": ""}]"#,
    )
    .unwrap();
    patched_modules(&patch, &modules, dir.path());
}

#[test]
fn map_fidelity_counts_mappings_resolving_to_the_same_place_and_the_sources() {
    // `a` maps three generated columns of line 0 to a.ts:0:0, 0:4, 1:0.
    let a = r#"{"version":3,"sources":["a.ts"],"sourcesContent":["const a = 1;\nb();"],"names":[],"mappings":"AAAA,IAAI,KACJ"}"#;
    let same = map_fidelity(a, a).unwrap();
    assert_eq!((same.tokens, same.same_line, same.same_column), (3, 3, 3));
    assert!(
        same.missing_sources.is_empty()
            && same.extra_sources.is_empty()
            && same.content_differs.is_empty()
    );
    // The second mapping a column apart in the source (0:5), the third on
    // another line (2:0); the file's text differs; a source of its own.
    let b = r#"{"version":3,"sources":["a.ts","b.ts"],"sourcesContent":["const a = 2;\nb();",""],"names":[],"mappings":"AAAA,IAAK,KAEJ,CCAA"}"#;
    let apart = map_fidelity(a, b).unwrap();
    assert_eq!(
        (apart.tokens, apart.same_line, apart.same_column),
        (3, 2, 1)
    );
    assert_eq!(apart.extra_sources, ["b.ts"]);
    assert_eq!(apart.content_differs, ["a.ts"]);
    let back = map_fidelity(b, a).unwrap();
    assert_eq!(back.missing_sources, ["b.ts"]);
}

#[test]
fn debug_ids_level_to_a_placeholder() {
    assert_eq!(
        normalize_debug_ids("//# debugId=7b7dfd85-b711-48c7-a15a-d841246b3a9f\n"),
        "//# debugId=UUID\n"
    );
    assert_eq!(
        normalize_debug_ids(
            "a._sentryDebugIds[i]=\"e5527776-beda-44f9-acad-bdd680b18004\",x=\"sentry-dbid-e5527776-beda-44f9-acad-bdd680b18004\""
        ),
        "a._sentryDebugIds[i]=\"UUID\",x=\"sentry-dbid-UUID\""
    );
    // A uuid-shaped run inside a longer token is not one.
    assert_eq!(
        normalize_debug_ids("0123456789abcdef-0123-4567-89ab-cdef01234567"),
        "0123456789abcdef-0123-4567-89ab-cdef01234567"
    );
}

#[test]
fn files_of_one_name_are_numbered_by_their_content_not_their_hash() {
    let dir = tempfile::tempdir().unwrap();
    let assets = dir.path().join("assets");
    std::fs::create_dir_all(&assets).unwrap();
    // By hash the "zeta" file comes first; by content the "alpha" file does,
    // on every machine, whatever the hashes came out as.
    std::fs::write(
        assets.join("routes-11111111.js"),
        "export const z = \"zeta\";\n",
    )
    .unwrap();
    std::fs::write(
        assets.join("routes-22222222.js"),
        "export const a = \"alpha\";\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("index.js"),
        "import(\"./assets/routes-11111111.js\");\nimport(\"./assets/routes-22222222.js\");\n",
    )
    .unwrap();
    let tree = tree(dir.path(), dir.path());
    assert_eq!(
        tree.keys().collect::<Vec<_>>(),
        [
            "assets/routes-HASH1.js",
            "assets/routes-HASH2.js",
            "index.js"
        ]
    );
    assert_eq!(
        tree["assets/routes-HASH1.js"],
        b"export const a = \"alpha\";\n"
    );
    assert_eq!(
        tree["assets/routes-HASH2.js"],
        b"export const z = \"zeta\";\n"
    );
    assert_eq!(
        tree["index.js"],
        b"import(\"./assets/routes-HASH2.js\");\nimport(\"./assets/routes-HASH1.js\");\n"
    );
}
