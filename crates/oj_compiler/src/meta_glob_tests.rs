// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use super::*;
use crate::glob::no_alias;
use std::fs;

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::create_dir_all(d.join("content")).unwrap();
    fs::write(d.join("content/a.md"), "# a").unwrap();
    fs::write(d.join("content/b.md"), "# b").unwrap();
    fs::write(d.join("content/index.json"), "{}").unwrap();
    fs::create_dir_all(d.join("pages/home")).unwrap();
    fs::create_dir_all(d.join("pages/about")).unwrap();
    fs::write(d.join("pages/home/page.tsx"), "export default 1").unwrap();
    fs::write(d.join("pages/about/page.tsx"), "export default 2").unwrap();
    dir
}

/// The fixture root, canonicalized (macOS temp dirs sit behind a symlink).
fn root(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().canonicalize().unwrap()
}

fn glob(code: &str, file: &Path, root: &Path) -> String {
    transform_glob(code, file, root, &no_alias, &mut Vec::new()).unwrap()
}

fn re(pattern: &str) -> regex::Regex {
    regex::Regex::new(pattern).unwrap()
}

#[test]
fn code_without_a_glob_is_untouched() {
    let code = "export const x = 1;\nconsole.log('hi');";
    assert_eq!(glob(code, Path::new("/app/x.ts"), Path::new("/app")), code);
}

#[test]
fn a_lazy_glob_becomes_a_map_of_dynamic_imports() {
    let dir = fixture();
    let r = root(&dir);
    let out = glob(
        "const m = import.meta.glob(\"./content/*.md\");",
        &r.join("index.ts"),
        &r,
    );
    assert!(
        re(r#""\./content/a\.md":\s*\(\)\s*=>\s*import\("\./content/a\.md"\)"#).is_match(&out),
        "{out}"
    );
    assert!(out.contains("\"./content/b.md\":"), "{out}");
    assert!(
        !out.contains("index.json") && !out.contains("import.meta.glob"),
        "{out}"
    );
}

#[test]
fn wildcards_omit_hidden_paths_unless_asked_or_exhaustive() {
    let dir = fixture();
    let r = root(&dir);
    fs::write(r.join("content/.hidden.md"), "hidden").unwrap();
    fs::create_dir_all(r.join("content/.draft")).unwrap();
    fs::write(r.join("content/.draft/nested.md"), "draft").unwrap();
    let file = r.join("index.ts");
    let normal = glob(
        "const m = import.meta.glob(\"./content/**/*.md\");",
        &file,
        &r,
    );
    let explicit = glob(
        "const m = import.meta.glob(\"./content/.*.md\");",
        &file,
        &r,
    );
    assert!(normal.contains("./content/a.md"), "{normal}");
    assert!(
        !normal.contains(".hidden.md") && !normal.contains(".draft"),
        "{normal}"
    );
    // rolldown's native plugin (utils.rs `walk_files`) skips every dot-led
    // entry below the walk's root unless exhaustive, spelled out or not;
    // Vite's JS plugin matched a spelled-out one.
    assert!(!explicit.contains(".hidden.md"), "{explicit}");
    let own_root = glob(
        "const m = import.meta.glob(\"./content/.draft/*.md\");",
        &file,
        &r,
    );
    assert!(
        own_root.contains("./content/.draft/nested.md"),
        "the walk's root may be dot-led: {own_root}"
    );

    fs::create_dir_all(r.join("content/node_modules")).unwrap();
    fs::write(r.join("content/node_modules/dep.md"), "dep").unwrap();
    let exhaustive = glob(
        "const m = import.meta.glob(\"./content/**/*.md\", { exhaustive: true });",
        &file,
        &r,
    );
    assert!(exhaustive.contains(".hidden.md"), "{exhaustive}");
    assert!(exhaustive.contains(".draft/nested.md"), "{exhaustive}");
    assert!(exhaustive.contains("node_modules/dep.md"), "{exhaustive}");
    let plain = glob(
        "const m = import.meta.glob(\"./content/**/*.md\");",
        &file,
        &r,
    );
    assert!(!plain.contains("node_modules"), "{plain}");
}

#[test]
fn type_arguments_are_skipped_however_nested() {
    let dir = fixture();
    let r = root(&dir);
    let file = r.join("index.ts");
    let out = glob(
        "const p = import.meta.glob<string>(\"./pages/*/page.tsx\");",
        &file,
        &r,
    );
    assert!(out.contains("\"./pages/home/page.tsx\":"), "{out}");
    assert!(out.contains("\"./pages/about/page.tsx\":"), "{out}");
    let nested = glob(
        "const m = import.meta.glob<Record<string, unknown>>([\"./content/*.md\"]);",
        &file,
        &r,
    );
    assert!(nested.contains("\"./content/a.md\":"), "{nested}");
    let object = glob(
        "const m = import.meta.glob<{ default: string }>(\"./content/*.md\", { eager: true });",
        &file,
        &r,
    );
    assert!(
        re(r#"^import \* as \w+ from "\./content/a\.md";"#).is_match(&object),
        "{object}"
    );
    let several = glob(
        &[
            "const a = import.meta.glob<{ default: Foo }>(\"./content/*.json\");",
            "const b = import.meta.glob<SidecarModule>(\"./pages/**/*.tsx\");",
            "const c = import.meta.glob<Record<string, unknown>>([\"./content/*.md\"]);",
        ]
        .join("\n"),
        &file,
        &r,
    );
    assert!(!several.contains("import.meta.glob"), "{several}");
    assert!(several.contains("\"./pages/home/page.tsx\":"), "{several}");
    assert!(several.contains("\"./content/a.md\":"), "{several}");
}

#[test]
fn a_pattern_may_climb_above_the_importer() {
    let dir = fixture();
    let r = root(&dir);
    fs::create_dir_all(r.join("app/deep")).unwrap();
    let out = glob(
        "const m = import.meta.glob(\"../../content/*.md\");",
        &r.join("app/deep/index.ts"),
        &r,
    );
    assert!(out.contains("\"../../content/a.md\":"), "{out}");
}

#[test]
fn eager_query_and_import_default_produce_static_imports() {
    let dir = fixture();
    let r = root(&dir);
    let out = glob(
        "const s = import.meta.glob(\"./content/*.md\", { eager: true, query: \"?raw\", import: \"default\" });",
        &r.join("index.ts"),
        &r,
    );
    assert!(out.starts_with("import { default as __import_glob__0_0_ } from \"./content/a.md?raw\";import { default as __import_glob__0_1_ } from \"./content/b.md?raw\";"), "{out}");
    assert!(!out.contains("=> import"), "{out}");
    let lazy = glob(
        "const s = import.meta.glob(\"./content/*.md\", { import: \"default\" });",
        &r.join("index.ts"),
        &r,
    );
    assert!(
        lazy.contains("() => import(\"./content/a.md\").then((m) => m[\"default\"])"),
        "{lazy}"
    );
}

// rolldown's native import-glob plugin (utils.rs `update_options`, the
// `query` object arm): `key=value` joined by `&`, written raw, a boolean,
// number or `null` as its text, an array or object skipped, and no `?` at
// all when nothing is left.
#[test]
fn query_objects_serialize_like_the_native_plugin() {
    let dir = fixture();
    let r = root(&dir);
    let out = glob(
        "const m = import.meta.glob(\"./content/*.md\", { query: { raw: \"\", locale: \"en US\", n: 1.5, i: 2, t: true, z: null, list: [1], o: {} } });",
        &r.join("index.ts"),
        &r,
    );
    assert!(
        out.contains("import(\"./content/a.md?raw=&locale=en US&n=1.5&i=2&t=true&z=null\")"),
        "{out}"
    );
    assert!(out.contains("\"./content/a.md\":"), "{out}");
    let empty = glob(
        "const m = import.meta.glob(\"./content/*.md\", { query: { list: [1] } });",
        &r.join("index.ts"),
        &r,
    );
    assert!(empty.contains("import(\"./content/a.md\")"), "{empty}");
}

#[test]
fn named_imports_select_the_export_in_both_modes() {
    let dir = fixture();
    let r = root(&dir);
    let file = r.join("index.ts");
    let lazy = glob(
        "const m = import.meta.glob(\"./content/*.md\", { import: \"metadata\" });",
        &file,
        &r,
    );
    let eager = glob(
        "const m = import.meta.glob(\"./content/*.md\", { eager: true, import: \"metadata\" });",
        &file,
        &r,
    );
    assert!(
        lazy.contains("import(\"./content/a.md\").then((m) => m[\"metadata\"])"),
        "{lazy}"
    );
    assert!(
        eager.starts_with("import { metadata as __import_glob__0_0_ } from \"./content/a.md\";"),
        "{eager}"
    );
    let namespace = glob(
        "const m = import.meta.glob(\"./content/*.md\", { import: \"*\" });",
        &file,
        &r,
    );
    assert!(
        namespace.contains("() => import(\"./content/a.md\")})")
            || namespace.contains("() => import(\"./content/a.md\"),"),
        "{namespace}"
    );
}

#[test]
fn negated_patterns_exclude_matches() {
    let dir = fixture();
    let r = root(&dir);
    let out = glob(
        "const m = import.meta.glob([\"./content/*.md\", \"!./content/b.md\"]);",
        &r.join("index.ts"),
        &r,
    );
    assert!(out.contains("\"./content/a.md\":"), "{out}");
    assert!(!out.contains("\"./content/b.md\":"), "{out}");
}

// Vite's dialect (picomatch via tinyglobby): `**` spans whole parts only,
// classes and braces expand, and the importer's `[id]` directory is matched
// literally (Vite's globSafePath).
#[test]
fn globs_expand_in_picomatchs_dialect() {
    let dir = tempfile::tempdir().unwrap();
    let r = dir.path().canonicalize().unwrap();
    for f in [
        "x/a/m.json",
        "x/b/m.json",
        "x/c/m.json",
        "c/foox.json",
        "c/d/x.json",
        "r/[id]/one.ts",
        "r/[id]/two.ts",
    ] {
        fs::create_dir_all(r.join(f).parent().unwrap()).unwrap();
        fs::write(r.join(f), "{}").unwrap();
    }
    let expand = |pattern: &str, importer: &str| {
        glob(
            &format!("const m = import.meta.glob({});", json(pattern)),
            &r.join(importer),
            &r,
        )
    };
    for pattern in ["./x/[ab]/*.json", "./x/{a,b}/*.json", "./x/[!c]/*.json"] {
        let out = expand(pattern, "index.ts");
        assert!(out.contains("\"./x/a/m.json\""), "{pattern}: {out}");
        assert!(out.contains("\"./x/b/m.json\""), "{pattern}: {out}");
        assert!(!out.contains("/c/m.json"), "{pattern}: {out}");
    }
    let deep = expand("./c/**/x.json", "index.ts");
    assert!(
        deep.contains("\"./c/d/x.json\"") && !deep.contains("foox"),
        "{deep}"
    );
    assert!(expand("./*.ts", "r/[id]/one.ts").contains("\"./two.ts\""));
}

// What the dev rebundle gate reads: each call's patterns as Vite resolves
// them (prefixes glob-escaped, negatives kept) and its options.
#[test]
fn scopes_collect_each_calls_resolved_patterns_and_options() {
    let mut scopes = Vec::new();
    transform_glob(
        "const m = import.meta.glob(['./*.ts', '!./skip.ts'], { caseSensitive: false, exhaustive: true });",
        Path::new("/app/r/[id]/one.ts"),
        Path::new("/app"),
        &no_alias,
        &mut scopes,
    )
    .unwrap();
    assert_eq!(
        scopes,
        [GlobCall {
            patterns: vec![
                "/app/r/\\[id\\]/*.ts".to_string(),
                "!/app/r/\\[id\\]/skip.ts".to_string()
            ],
            exhaustive: true,
            case_sensitive: false,
        }]
    );
}

#[test]
fn an_empty_glob_yields_an_empty_map() {
    let dir = fixture();
    let r = root(&dir);
    let out = glob(
        "const m = import.meta.glob(\"./nope/*.md\");",
        &r.join("index.ts"),
        &r,
    );
    assert_eq!(out, "const m = /* #__PURE__ */ Object.assign({});");
}

#[test]
fn the_rewrite_adds_no_lines() {
    let dir = fixture();
    let r = root(&dir);
    let code = [
        "// header",
        "const eager = import.meta.glob(",
        "  \"./content/*.md\",",
        "  { eager: true },",
        ") as Record<string, unknown>;",
        "const lazy = import.meta.glob(\"./pages/**/*.tsx\");",
        "export const marker = 1;",
    ]
    .join("\n");
    let out = glob(&code, &r.join("index.ts"), &r);
    let lines: Vec<&str> = out.split('\n').collect();
    assert_eq!(lines.len(), code.split('\n').count(), "{out}");
    assert_eq!(
        lines[0],
        "import * as __import_glob__0_0_ from \"./content/a.md\";import * as __import_glob__0_1_ from \"./content/b.md\";// header"
    );
    assert_eq!(
        lines[1],
        "const eager = /* #__PURE__ */ Object.assign({\"./content/a.md\": __import_glob__0_0_,\"./content/b.md\": __import_glob__0_1_"
    );
    assert_eq!(lines[4], "}) as Record<string, unknown>;");
    assert!(
        re(r"^const lazy = /\* #__PURE__ \*/ Object\.assign\(\{.*\}\);$").is_match(lines[5]),
        "{}",
        lines[5]
    );
    assert_eq!(lines[6], "export const marker = 1;");
}

// Vite's `base` option: patterns resolve against the base, root-relative
// when it starts with `/`, and the keys are relative to that base; import
// specifiers stay relative to the importer.
#[test]
fn the_base_option_resolves_patterns_and_keys_against_the_base() {
    let dir = fixture();
    let r = root(&dir);
    fs::create_dir_all(r.join("app/deep")).unwrap();
    let importer = r.join("app/deep/index.ts");
    for base in ["../../content", "/content"] {
        let out = glob(
            &format!("const m = import.meta.glob(\"./*.md\", {{ base: \"{base}\" }});"),
            &importer,
            &r,
        );
        assert!(
            out.contains("\"./a.md\": () => import(\"../../content/a.md\")"),
            "{base}: {out}"
        );
        assert!(out.contains("\"./b.md\":"), "{base}: {out}");
    }
    // The native plugin's `update_options` takes any non-empty `base` and
    // joins it to the importer's directory (`path_posix::join`), so
    // `"content"` is `./content`; a template literal is one too. Vite's JS
    // plugin required a `/`, `./` or `../` start, which an earlier oj
    // enforced.
    fs::create_dir_all(r.join("app/deep/content")).unwrap();
    fs::write(r.join("app/deep/content/c.md"), "# c").unwrap();
    for base in ["\"content\"", "`content`"] {
        let out = glob(
            &format!("const m = import.meta.glob(\"./*.md\", {{ base: {base} }});"),
            &importer,
            &r,
        );
        assert!(
            out.contains("\"./c.md\": () => import(\"./content/c.md\")"),
            "{base}: {out}"
        );
        assert!(!out.contains("a.md"), "{base}: {out}");
    }
}

#[test]
fn root_relative_patterns_resolve_from_the_root_with_slash_keys() {
    let dir = fixture();
    let r = root(&dir);
    fs::create_dir_all(r.join("app")).unwrap();
    let out = glob(
        "const m = import.meta.glob(\"/pages/**/page.tsx\");",
        &r.join("app/index.ts"),
        &r,
    );
    assert!(
        out.contains("\"/pages/home/page.tsx\": () => import(\"../pages/home/page.tsx\")"),
        "{out}"
    );
    assert!(out.contains("\"/pages/about/page.tsx\":"), "{out}");
}

// rolldown's native import-glob plugin, which Vite 8's build runs, has no
// `as` arm in its `update_options`: the deprecated `as: "raw"` is no query
// and no default import (Vite's JS plugin read it as `query` with `import:
// "default"`, and rejected `as` beside `query`), so `vite build` writes a
// plain import of each module, and the option's checks are gone with it.
#[test]
fn the_as_option_is_not_the_native_plugins() {
    let dir = fixture();
    let r = root(&dir);
    let file = r.join("index.ts");
    let raw = glob(
        "const m = import.meta.glob(\"./content/*.md\", { as: \"raw\", eager: true });",
        &file,
        &r,
    );
    assert!(
        raw.starts_with("import * as __import_glob__0_0_ from \"./content/a.md\";"),
        "{raw}"
    );
    let url = glob(
        "const m = import.meta.glob(\"./content/*.md\", { as: \"url\" });",
        &file,
        &r,
    );
    assert!(
        url.contains("() => import(\"./content/a.md\")") && !url.contains(".then("),
        "{url}"
    );
    let bare = glob(
        "const m = import.meta.glob(\"./content/*.md\", { query: \"raw\" });",
        &file,
        &r,
    );
    assert!(bare.contains("import(\"./content/a.md?raw\")"), "{bare}");
    // Beside `query` or `import`, `as` changes nothing.
    let both = glob(
        "const m = import.meta.glob(\"./content/*.md\", { as: \"raw\", query: \"?x\" });",
        &file,
        &r,
    );
    assert!(both.contains("import(\"./content/a.md?x\")"), "{both}");
    let named = glob(
        "const m = import.meta.glob(\"./content/*.md\", { as: \"raw\", import: \"named\" });",
        &file,
        &r,
    );
    assert!(
        named.contains("import(\"./content/a.md\").then((m) => m[\"named\"])"),
        "{named}"
    );
}

// Vite's JS import-glob plugin, which an unbundled environment (the dev
// server) runs, still reads `as` (parseGlobOptions): the query, with the
// default export for `raw`/`url`, and its two refusals.
#[test]
fn the_dev_plugin_reads_the_deprecated_as_option() {
    let dir = fixture();
    let r = root(&dir);
    let file = r.join("index.ts");
    let dev = |code: &str| {
        let mut scopes = Vec::new();
        transform_glob_as(code, &file, &r, &no_alias, &mut scopes, GlobPlugin::Dev)
    };
    let raw = dev("const m = import.meta.glob(\"./content/*.md\", { as: \"raw\", eager: true });")
        .unwrap();
    assert!(
        raw.starts_with("import { default as __import_glob__0_0_ } from \"./content/a.md?raw\";"),
        "{raw}"
    );
    let url = dev("const m = import.meta.glob(\"./content/*.md\", { as: \"url\" });").unwrap();
    assert!(
        url.contains("import(\"./content/a.md?url\").then((m) => m[\"default\"])"),
        "{url}"
    );
    let other = dev("const m = import.meta.glob(\"./content/*.md\", { as: \"inline\" });").unwrap();
    assert!(
        other.contains("import(\"./content/a.md?inline\")") && !other.contains(".then("),
        "{other}"
    );
    let both =
        dev("const m = import.meta.glob(\"./content/*.md\", { as: \"raw\", query: \"?x\" });");
    assert!(both
        .unwrap_err()
        .to_string()
        .contains("cannot be used together"));
    let named =
        dev("const m = import.meta.glob(\"./content/*.md\", { as: \"raw\", import: \"named\" });");
    assert!(named
        .unwrap_err()
        .to_string()
        .contains("can only be \"default\" or \"*\""));
}

// The literal target is the final URL the caller hands in, written as it
// is: Vite keeps a site's `#hash` on a file's URL (the caller appends it)
// and none on a data URL (the caller does not).
#[test]
fn a_literal_target_is_written_as_the_caller_hands_it() {
    let code = "const a = new URL(\"./img/a.png#frag\", import.meta.url);\nconst b = new URL(\"./img/b.png#frag\", import.meta.url);\n";
    let sites = scan_import_meta_urls(code, "/app/index.ts").unwrap();
    assert_eq!(sites.len(), 2);
    let out = apply_import_meta_urls(
        code,
        &sites,
        &[
            MetaUrlTarget::Literal("data:image/png;base64,AAAA".into()),
            MetaUrlTarget::Literal("/assets/b-abc123.png#frag".into()),
        ],
    );
    assert_eq!(
        out,
        "const a = new URL(\"data:image/png;base64,AAAA\", '' + import.meta.url);\nconst b = new URL(\"/assets/b-abc123.png#frag\", '' + import.meta.url);\n"
    );
}

#[test]
fn case_insensitive_matching_and_the_importer_itself_is_skipped() {
    let dir = fixture();
    let r = root(&dir);
    fs::write(r.join("content/Upper.MD"), "# u").unwrap();
    let file = r.join("index.ts");
    let strict = glob("const m = import.meta.glob(\"./content/*.md\");", &file, &r);
    assert!(!strict.contains("Upper.MD"), "{strict}");
    let loose = glob(
        "const m = import.meta.glob(\"./content/*.md\", { caseSensitive: false });",
        &file,
        &r,
    );
    assert!(loose.contains("\"./content/Upper.MD\":"), "{loose}");
    assert!(loose.contains("\"./content/a.md\":"), "{loose}");
    fs::write(r.join("pages/index.ts"), "").unwrap();
    let own = glob(
        "const m = import.meta.glob(\"./**/*.ts\");",
        &r.join("pages/index.ts"),
        &r,
    );
    assert!(!own.contains("\"./index.ts\""), "{own}");
}

// rolldown's native plugin (utils.rs `glob_values`, `update_options`) reads
// only the literal arguments: a variable pattern is no pattern (an empty
// object), variable options are the defaults. `globEager` is no call of it.
#[test]
fn arguments_that_are_not_literals_count_for_nothing() {
    let code = "const m = import.meta.glob(pattern);\nconst n = import.meta.globEager(\"./x\");";
    assert_eq!(
        glob(code, Path::new("/app/x.ts"), Path::new("/app")),
        "const m = /* #__PURE__ */ Object.assign({});\nconst n = import.meta.globEager(\"./x\");"
    );
    let dir = fixture();
    let r = root(&dir);
    let out = glob(
        "const m = import.meta.glob([\"./content/*.md\", other, `./content/*.json`], opts);",
        &r.join("index.ts"),
        &r,
    );
    assert!(
        out.contains("\"./content/a.md\": () => import(\"./content/a.md\")"),
        "{out}"
    );
    assert!(out.contains("\"./content/index.json\":"), "{out}");
    let out = glob(
        "const m = import.meta.glob(\"./content/*.md\", { eager, import: \"default\" });",
        &r.join("index.ts"),
        &r,
    );
    assert!(
        out.contains("() => import(\"./content/a.md\").then((m) => m[\"default\"])"),
        "{out}"
    );
}

// The native plugin's `to_absolute_glob`: a pattern that is neither `/`,
// `**`, `./` nor `../`-led and that the resolver (oj: the alias) cannot
// make absolute warns and leaves the call as written. The call still
// counts in the eager binding numbering of the calls after it.
/// A virtual module (`\0`-led id) globs from the root and imports
/// root-relative paths; its keys are root-relative, or base-relative with a
/// `base` (the native plugin's `is_virtual_module`).
#[test]
fn a_virtual_module_globs_from_the_root_with_root_relative_imports() {
    let dir = fixture();
    let r = root(&dir);
    let out = glob(
        "export const v = import.meta.glob('/content/*.md');\nexport const vb = import.meta.glob('./*.md', { base: '/content' });",
        Path::new("\0virtual:globs"),
        &r,
    );
    assert!(
        re(r#""/content/a\.md":\s*\(\)\s*=>\s*import\("/content/a\.md"\)"#).is_match(&out),
        "{out}"
    );
    assert!(
        re(r#""\./a\.md":\s*\(\)\s*=>\s*import\("/content/a\.md"\)"#).is_match(&out),
        "{out}"
    );
    assert!(!out.contains(".//"), "{out}");
}

/// An alias replacement ending in `/` meets a `/`-led tail: the `//` folds.
#[test]
fn an_alias_replacement_with_a_trailing_slash_still_matches() {
    let dir = fixture();
    let r = root(&dir);
    let content = format!("{}/", r.join("content").display());
    let entries = vec![("~c".to_string(), content)];
    let alias = |spec: &str| crate::glob::string_alias(&entries, spec);
    let out = transform_glob(
        "const m = import.meta.glob('~c/*.md');",
        &r.join("index.ts"),
        &r,
        &alias,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(
        out.contains("\"/content/a.md\": () => import(\"./content/a.md\")"),
        "{out}"
    );
}

/// A `#`-led pattern maps through the nearest package.json `imports`.
#[test]
fn a_subpath_imports_pattern_resolves_through_the_package_json() {
    let dir = fixture();
    let r = root(&dir);
    fs::write(
        r.join("package.json"),
        r##"{ "name": "app", "imports": { "#content/*": "./content/*", "#pages": "./pages" } }"##,
    )
    .unwrap();
    let out = glob(
        "const m = import.meta.glob('#content/*.md', { eager: true });",
        &r.join("src/index.ts"),
        &r,
    );
    assert!(
        out.contains("\"/content/a.md\": __import_glob__0_0_"),
        "{out}"
    );
    assert!(out.contains("from \"../content/a.md\""), "{out}");
    assert_eq!(
        crate::glob::subpath_imports_glob(&r.join("src"), "#pages/*/page.tsx").as_deref(),
        None,
        "an exact key takes no tail"
    );
    assert_eq!(
        crate::glob::subpath_imports_glob(&r.join("src"), "#content/x/*.md"),
        Some(r.join("content/x/*.md").to_string_lossy().into_owned())
    );
}

#[test]
fn an_unresolvable_bare_pattern_leaves_the_call_as_written() {
    let dir = fixture();
    let r = root(&dir);
    let code = "const m = import.meta.glob(\"pkg/*.md\");\nconst n = import.meta.glob([\"./content/*.md\", \"!pkg/*.md\"]);\nconst e = import.meta.glob(\"./content/*.md\", { eager: true });";
    let out = glob(code, &r.join("index.ts"), &r);
    assert!(
        out.contains("const m = import.meta.glob(\"pkg/*.md\");\n"),
        "{out}"
    );
    assert!(
        out.contains("const n = import.meta.glob([\"./content/*.md\", \"!pkg/*.md\"]);\n"),
        "{out}"
    );
    assert!(
        out.contains("import * as __import_glob__2_0_ from \"./content/a.md\";"),
        "{out}"
    );
}

// Vite's vite:worker-import-meta-url and vite:asset-import-meta-url on a
// client module: the URL points at the file's worker/asset import.
fn url_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::create_dir_all(d.join("img")).unwrap();
    fs::write(d.join("draw-worker.ts"), "self.onmessage = () => {};").unwrap();
    fs::write(d.join("img/a.png"), "").unwrap();
    fs::write(d.join("img/b.png"), "").unwrap();
    dir
}

/// What a bundler resolves a site's file to here: relative files only.
fn rewrite(code: &str, id: &Path, root: &Path, self_entry: Option<&Path>) -> String {
    let sites = scan_import_meta_urls(code, &id.to_string_lossy()).unwrap();
    let targets: Vec<MetaUrlTarget> = sites
        .iter()
        .map(|s| {
            let Some(file) = s.kind.file() else {
                return MetaUrlTarget::Unresolved;
            };
            if has_scheme(file) {
                return MetaUrlTarget::Unresolved;
            }
            let abs = if let Some(rest) = file.strip_prefix('/') {
                root.join(rest)
            } else {
                id.parent().unwrap().join(file.trim_start_matches("./"))
            };
            if !abs.is_file() {
                return MetaUrlTarget::Unresolved;
            }
            if Some(abs.as_path()) == self_entry {
                MetaUrlTarget::SelfWorker
            } else {
                MetaUrlTarget::File(abs)
            }
        })
        .collect();
    apply_import_meta_urls(code, &sites, &targets)
}

#[test]
fn a_worker_url_imports_the_workers_worker_url() {
    let dir = url_fixture();
    let r = root(&dir);
    let code = "const w = new Worker(new URL(\"./draw-worker.ts\", import.meta.url), { type: \"module\" });";
    let out = rewrite(code, &r.join("game.ts"), &r, None);
    let spec = json(&format!(
        "{}?worker&url&worker_type=module",
        r.join("draw-worker.ts").display()
    ));
    assert!(
        out.starts_with(&format!("import __oj_worker_url0 from {spec};")),
        "{out}"
    );
    assert!(
        out.contains("new Worker(new URL(/* @vite-ignore */ __oj_worker_url0, '' + import.meta.url), { type: \"module\" })"),
        "{out}"
    );
    assert!(!out.contains("\"./draw-worker.ts\""), "{out}");
}

#[test]
fn a_shared_worker_url_keeps_its_query() {
    let dir = url_fixture();
    let r = root(&dir);
    let out = rewrite(
        "new SharedWorker(new URL('./draw-worker.ts?x=1', import.meta.url))",
        &r.join("game.ts"),
        &r,
        None,
    );
    let spec = json(&format!(
        "{}?sharedworker&url&worker_type=classic&x=1",
        r.join("draw-worker.ts").display()
    ));
    assert!(out.contains(&spec), "{out}");
}

#[test]
fn an_asset_url_imports_the_assets_url() {
    let dir = url_fixture();
    let r = root(&dir);
    let out = rewrite(
        "export const a = new URL(\"./img/a.png\", import.meta.url).href;",
        &r.join("game.ts"),
        &r,
        None,
    );
    let spec = json(&format!("{}?url", r.join("img/a.png").display()));
    assert!(
        out.starts_with(&format!("import __oj_asset_url0 from {spec};")),
        "{out}"
    );
    assert!(
        out.contains("new URL(__oj_asset_url0, '' + import.meta.url).href"),
        "{out}"
    );
}

#[test]
fn a_template_asset_url_becomes_the_eager_url_glob_lookup() {
    let dir = url_fixture();
    let r = root(&dir);
    let id = r.join("game.ts");
    let code = "const n = 'a';\nexport const u = new URL(`./img/${n}.png`, import.meta.url);";
    let out = rewrite(code, &id, &r, None);
    assert!(
        out.contains("new URL((import.meta.glob(\"./img/*.png\", {\"eager\":true,\"import\":\"default\",\"query\":\"?url\"}))[`./img/${n}.png`], import.meta.url)"),
        "{out}"
    );
    let expanded = glob(&out, &id, &r);
    assert!(
        expanded.contains("import { default as __import_glob__0_0_ } from \"./img/a.png?url\";"),
        "{expanded}"
    );
    assert!(
        expanded.contains("\"./img/b.png\": __import_glob__0_1_"),
        "{expanded}"
    );
}

#[test]
fn comments_strings_data_urls_and_ignored_sites_stay_as_written() {
    let dir = url_fixture();
    let r = root(&dir);
    let code = [
        "// new Worker(new URL(\"./draw-worker.ts\", import.meta.url))",
        "const s = \"new URL('./img/a.png', import.meta.url)\";",
        "const d = new URL(\"data:text/plain,hi\", import.meta.url);",
        "const i = new URL(/* @vite-ignore */ \"./img/a.png\", import.meta.url);",
        "const m = new URL(\"./img/missing.png\", import.meta.url);",
        "const w = new Worker(new URL(\"./missing-worker.ts\", import.meta.url));",
        "",
    ]
    .join("\n");
    assert_eq!(rewrite(&code, &r.join("game.ts"), &r, None), code);
    let sites = scan_import_meta_urls(&code, "game.ts").unwrap();
    let files: Vec<_> = sites.iter().filter_map(|s| s.kind.file()).collect();
    assert_eq!(files, ["./missing-worker.ts", "./img/missing.png"]);
}

#[test]
fn a_dynamic_template_worker_url_is_an_error() {
    let err = scan_import_meta_urls(
        "new Worker(new URL(`./${n}.ts`, import.meta.url))",
        "/app/x.ts",
    )
    .unwrap_err();
    assert!(
        err.0.contains("not supported in dynamic template string"),
        "{err}"
    );
}

#[test]
fn the_url_rewrite_keeps_every_line() {
    let dir = url_fixture();
    let r = root(&dir);
    let code = "a();\nconst w = new Worker(\n  new URL(\n    \"./draw-worker.ts\",\n    import.meta.url,\n  ),\n);\nb();";
    let out = rewrite(code, &r.join("game.ts"), &r, None);
    assert_eq!(out.split('\n').count(), code.split('\n').count(), "{out}");
    assert_eq!(out.rsplit('\n').next(), Some("b();"));
}

#[test]
fn an_asset_query_joins_its_import_and_a_hash_stays_on_the_url() {
    let dir = url_fixture();
    let r = root(&dir);
    let code = "new URL(\"./img/a.png?inline\", import.meta.url); new URL(\"./img/b.png#top\", import.meta.url);";
    let out = rewrite(code, &r.join("game.ts"), &r, None);
    assert!(
        out.contains(&json(&format!(
            "{}?url&inline",
            r.join("img/a.png").display()
        ))),
        "{out}"
    );
    assert!(
        out.contains(&json(&format!("{}?url", r.join("img/b.png").display()))),
        "{out}"
    );
    assert!(
        out.contains("new URL(__oj_asset_url1 + \"#top\", '' + import.meta.url)"),
        "{out}"
    );
}

#[test]
fn literals_strip_like_strip_literal() {
    assert_eq!(
        strip_literals("a(`x${b('c')}y`) // d"),
        "a(` ${b(' ')} `)     "
    );
    assert_eq!(
        strip_literals("x = /'[/]\\//g; y = a / b / c;"),
        "x = /      /g; y = a / b / c;"
    );
    // Multi-byte text blanks to as many spaces as it has bytes.
    let s = strip_literals("const s = \"ação\"; f()");
    assert_eq!(s.len(), "const s = \"ação\"; f()".len());
    assert!(s.ends_with("\"; f()"), "{s}");

    let dir = url_fixture();
    let r = root(&dir);
    let code = [
        "const q = /'/;",
        "const html = `<p>${new URL(\"./img/a.png\", import.meta.url)}</p>`;",
        "const w = new Worker(new URL(\"./draw-worker.ts\", import.meta.url));",
        "",
    ]
    .join("\n");
    let out = rewrite(&code, &r.join("game.ts"), &r, None);
    assert!(
        out.contains("${new URL(__oj_asset_url1, '' + import.meta.url)}"),
        "{out}"
    );
    assert!(
        out.contains("new Worker(new URL(/* @vite-ignore */ __oj_worker_url0"),
        "{out}"
    );
}

#[test]
fn a_worker_starting_itself_gets_self_location_href() {
    let dir = url_fixture();
    let r = root(&dir);
    let id = r.join("draw-worker.ts");
    let out = rewrite(
        "new Worker(new URL(\"./draw-worker.ts\", import.meta.url), { type: \"module\" });",
        &id,
        &r,
        Some(&id),
    );
    assert_eq!(out, "new Worker(self.location.href, { type: \"module\" });");
}

#[test]
fn schemes_are_no_files() {
    assert!(has_scheme("https://x.test/a.png"));
    assert!(has_scheme("blob:abc"));
    assert!(!has_scheme("./a.png"));
    assert!(!has_scheme("/a.png"));
    assert!(!has_scheme("img/a.png"));
}

// Vite finds the calls in the AST: one spelled inside a string or a comment
// is text, never expanded (a string's quotes would break, a comment's eager
// glob would hoist real imports).
#[test]
fn a_glob_inside_a_string_or_comment_is_left_alone() {
    let dir = fixture();
    let r = root(&dir);
    let code = concat!(
        "const doc = \"use import.meta.glob('./content/*.md') here\";\n",
        "// const old = import.meta.glob('./content/*.md', { eager: true });\n",
        "/* import.meta.glob('./pages/**/page.tsx') */\n",
        "const real = import.meta.glob('./content/*.md');\n",
    );
    let out = glob(code, &r.join("main.ts"), &r);
    assert!(
        out.starts_with("const doc = \"use import.meta.glob('./content/*.md') here\";\n"),
        "{out}"
    );
    assert!(
        out.contains("// const old = import.meta.glob('./content/*.md', { eager: true });"),
        "{out}"
    );
    assert!(
        out.contains("/* import.meta.glob('./pages/**/page.tsx') */"),
        "{out}"
    );
    assert!(
        !out.contains("__import_glob__"),
        "a comment's eager glob hoists nothing:\n{out}"
    );
    assert!(
        out.contains("\"./content/a.md\": () => import("),
        "the real call expands:\n{out}"
    );
    assert!(!out.contains("page.tsx\": "), "{out}");
    assert_eq!(out.split('\n').count(), code.split('\n').count(), "{out}");
}

// A quote or a bracket in a comment inside the call is text: it opens no
// string and closes no call.
#[test]
fn a_comment_inside_the_call_does_not_hide_its_end() {
    let dir = fixture();
    let r = root(&dir);
    let file = r.join("main.ts");
    for call in [
        "import.meta.glob([\n  // we don't ship drafts\n  './content/*.md',\n])",
        "import.meta.glob(/* we don't ship drafts */ './content/*.md')",
        "import.meta.glob('./content/*.md', // 5\" screens\n)",
        "import.meta.glob('./content/*.md' /* a ` */)",
        "import.meta.glob(\n  // a) skip drafts\n  './content/*.md',\n)",
        "import.meta.glob(\n  // (skip drafts\n  './content/*.md',\n)",
        "import.meta.glob(/* l'été, 日本語 */ './content/*.md')",
        "import.meta.glob/* don't */('./content/*.md')",
        "import.meta.glob<string /* don't > */>('./content/*.md')",
    ] {
        let code = format!("const a = {call};\nconst b = import.meta.glob('./content/*.json');\n");
        let out = glob(&code, &file, &r);
        assert!(!out.contains("import.meta.glob"), "{call}:\n{out}");
        assert!(out.contains("\"./content/a.md\": () => import("), "{out}");
        assert!(
            out.contains("\"./content/index.json\": () => import("),
            "{out}"
        );
        assert_eq!(out.split('\n').count(), code.split('\n').count(), "{out}");
    }
}

// Start's client and server bundles expand an aliased glob through the app's
// `resolve.alias` too (Vite's toAbsoluteGlob -> resolveId), not as a path
// under the importer's directory.
#[test]
fn aliased_glob_resolves_through_the_alias() {
    let dir = fixture();
    let r = root(&dir);
    let file = r.join("pages/home/page.tsx");
    let src = r.display().to_string();
    let alias = |id: &str| crate::glob::string_alias(&[("@".to_string(), src.clone())], id);
    let mut scopes = Vec::new();
    let out = transform_glob(
        "const m = import.meta.glob(\"@/content/*.md\");",
        &file,
        &r,
        &alias,
        &mut scopes,
    )
    .unwrap();
    assert!(
        out.contains(r#""/content/a.md": () => import("../../content/a.md")"#),
        "{out}"
    );
    assert!(out.contains("/content/b.md"), "{out}");
    assert!(scopes[0]
        .matcher()
        .is_match(&r.join("content/c.md").display().to_string()));
}

// Vite's getWorkerType: no options or empty ones are classic, options marked
// `/* @vite-ignore */` are ignore, the last static `type` of module or classic
// decides, and anything else is classic (non-static options are an error in
// Vite; oj takes them as classic).
#[test]
fn a_worker_url_carries_the_options_worker_type() {
    let dir = url_fixture();
    let r = root(&dir);
    let cases = [
        ("new Worker(new URL('./draw-worker.ts', import.meta.url))", "classic"),
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), {})", "classic"),
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), { type: 'module' })", "module"),
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), { \"type\": \"classic\", name: 'x' })", "classic"),
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), /* @vite-ignore */ opts)", "ignore"),
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), { name: 'x' })", "classic"),
        // A `type:` inside a string or a comment is not a key.
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), { name: \"type: 'module'\" })", "classic"),
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), { /* type: \"module\" */ })", "classic"),
        // The last key wins, as in the evaluated object.
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), { type: 'module', type: 'classic' })", "classic"),
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), { type: 'classic', type: 'module' })", "module"),
        // A nested object's `type` is not the worker's.
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), { meta: { type: 'module' } })", "classic"),
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), { type: 'module', meta: { type: 'classic' } })", "module"),
        // A comment around the colon is whitespace.
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), { type /* c */ : /* d */ 'module' })", "module"),
        ("new Worker(new URL('./draw-worker.ts', import.meta.url), {/* c */type: 'module'})", "module"),
    ];
    for (code, want) in cases {
        let out = rewrite(code, &r.join("game.ts"), &r, None);
        let spec = json(&format!(
            "{}?worker&url&worker_type={want}",
            r.join("draw-worker.ts").display()
        ));
        assert!(out.contains(&spec), "{code}: {out}");
    }
}

// The native plugin's text for a named lazy import (utils.rs
// `generate_glob_object_expression`): `.then((m) => m["x"])`, the parameter
// in parentheses.
#[test]
fn a_named_lazy_import_is_written_as_the_native_plugin_writes_it() {
    let dir = fixture();
    let r = root(&dir);
    let out = glob(
        "const m = import.meta.glob(\"./content/*.md\", { import: \"x\" });",
        &r.join("index.ts"),
        &r,
    );
    assert!(
        out.contains("\"./content/a.md\": () => import(\"./content/a.md\").then((m) => m[\"x\"])"),
        "{out}"
    );
    assert!(!out.contains("then(m =>"), "{out}");
}

// The native plugin's `update_options`: properties are read in order and
// the last of the right type wins; a template literal is skipped as a
// `query` string and as a query object's value (`_ => continue`), while a
// pattern may be one; the arguments parse as the file does, so a TypeScript
// `as const` on a pattern is looked through.
#[test]
fn options_are_read_as_the_native_plugin_reads_them() {
    let dir = fixture();
    let r = root(&dir);
    let file = r.join("index.ts");
    let eager = glob(
        "const m = import.meta.glob(\"./content/*.md\", { eager: false, eager: true });",
        &file,
        &r,
    );
    assert!(
        eager.starts_with("import * as __import_glob__0_0_ from \"./content/a.md\";"),
        "{eager}"
    );
    let lazy = glob(
        "const m = import.meta.glob(\"./content/*.md\", { eager: true, eager: false });",
        &file,
        &r,
    );
    assert!(lazy.contains("() => import(\"./content/a.md\")"), "{lazy}");
    let no_query = glob(
        "const m = import.meta.glob(\"./content/*.md\", { query: { lang: `en`, raw: true } });",
        &file,
        &r,
    );
    assert!(
        no_query.contains("() => import(\"./content/a.md?raw=true\")"),
        "{no_query}"
    );
    let only_template = glob(
        "const m = import.meta.glob(\"./content/*.md\", { query: { lang: `en` } });",
        &file,
        &r,
    );
    assert!(
        only_template.contains("() => import(\"./content/a.md\")"),
        "{only_template}"
    );
    let template_query = glob(
        "const m = import.meta.glob(\"./content/*.md\", { query: `?raw` });",
        &file,
        &r,
    );
    assert!(
        template_query.contains("() => import(\"./content/a.md\")"),
        "{template_query}"
    );
    let as_const = glob(
        "const m = import.meta.glob('./content/*.md' as const, { eager: true } as const);",
        &file,
        &r,
    );
    assert!(
        as_const.starts_with("import * as __import_glob__0_0_ from \"./content/a.md\";"),
        "{as_const}"
    );
    // In a JavaScript module the same text does not parse and the call is
    // left as written.
    let js = glob(
        "const m = import.meta.glob('./content/*.md' as const);",
        &r.join("index.js"),
        &r,
    );
    assert!(
        js.contains("import.meta.glob('./content/*.md' as const)"),
        "{js}"
    );
}

// An eager named import of an export that is no identifier name is quoted
// (`to_module_import_export_name_with_ascii`).
#[test]
fn an_eager_import_of_a_non_identifier_export_is_quoted() {
    let dir = fixture();
    let r = root(&dir);
    let out = glob(
        "const m = import.meta.glob(\"./content/*.md\", { eager: true, import: \"foo-bar\" });",
        &r.join("index.ts"),
        &r,
    );
    assert!(
        out.starts_with("import { \"foo-bar\" as __import_glob__0_0_ } from \"./content/a.md\";import { \"foo-bar\" as __import_glob__0_1_ } from \"./content/b.md\";"),
        "{out}"
    );
    let plain = glob(
        "const m = import.meta.glob(\"./content/*.md\", { eager: true, import: \"fooBar\" });",
        &r.join("index.ts"),
        &r,
    );
    assert!(
        plain.starts_with("import { fooBar as __import_glob__0_0_ } from \"./content/a.md\";"),
        "{plain}"
    );
}

// `import.meta.glob()` with no argument returns early in the plugin
// (utils.rs: `let Some(arg) = call_expr.arguments.first() else { return
// true }`) before a call is collected: it stays as written and the calls
// after it are numbered as if it were not there.
#[test]
fn a_glob_call_without_arguments_is_left_as_written_and_not_numbered() {
    let dir = fixture();
    let r = root(&dir);
    let out = glob(
        "const m = import.meta.glob();\nconst e = import.meta.glob('./content/*.md', { eager: true });",
        &r.join("index.ts"),
        &r,
    );
    assert!(out.contains("const m = import.meta.glob();\n"), "{out}");
    assert!(
        out.starts_with("import * as __import_glob__0_0_ from \"./content/a.md\";"),
        "{out}"
    );
    assert!(!out.contains("__import_glob__1_"), "{out}");
}

// A virtual module has no directory for a relative pattern to resolve
// from: `In virtual modules, all globs must start with '/'` (utils.rs
// `eval_glob_expr`), unless `base` gives it one.
#[test]
fn a_virtual_modules_relative_pattern_without_a_base_is_an_error() {
    let dir = fixture();
    let r = root(&dir);
    let err = transform_glob(
        "export const v = import.meta.glob('./content/*.md');",
        Path::new("\0virtual:globs"),
        &r,
        &no_alias,
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(
        err.0
            .contains("In virtual modules, all globs must start with '/'"),
        "{err}"
    );
    // A `/` pattern, a based one, or no pattern at all is fine.
    let out = glob(
        "export const a = import.meta.glob('/content/*.md');\nexport const b = import.meta.glob('./*.md', { base: '/content' });\nexport const c = import.meta.glob([]);",
        Path::new("\0virtual:globs"),
        &r,
    );
    assert!(out.contains("\"/content/a.md\""), "{out}");
    assert!(
        out.contains("export const c = /* #__PURE__ */ Object.assign({});"),
        "{out}"
    );
}

// The plugin's `Object.keys(…)` / `Object.values(…)` forms take the glob
// call as the method's one argument (`let [arg] = call_expr.arguments`);
// with another argument, the glob is an ordinary call.
#[test]
fn object_keys_with_another_argument_is_an_ordinary_glob() {
    let dir = fixture();
    let r = root(&dir);
    let file = r.join("index.ts");
    let keys = glob(
        "const k = Object.keys(import.meta.glob(\"./content/*.md\"));",
        &file,
        &r,
    );
    assert!(keys.contains("\"./content/a.md\": 0"), "{keys}");
    let extra = glob(
        "const k = Object.keys(import.meta.glob(\"./content/*.md\"), extra);",
        &file,
        &r,
    );
    assert!(
        extra.contains("\"./content/a.md\": () => import(\"./content/a.md\")"),
        "{extra}"
    );
    assert!(!extra.contains(": 0"), "{extra}");
}
