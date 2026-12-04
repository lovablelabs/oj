// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The declarations of a package build (`package.dts`): TypeScript's own
//! declaration emit, file by file, run on oj's tsc (tsrs) over the
//! entries' program into the outDir, rooted at the entries' common
//! directory so `dist/index.d.ts` sits beside `dist/index.js` and a nested
//! entry's beside its own file.
//!
//! tsdown writes one bundled declaration file per entry; this writes the
//! per-file tree TypeScript writes, which the same entry points reach.
//! Where the JS is `.mjs` or `.cjs`, the entry points are `.d.mts` or
//! `.d.cts`: each `.d.ts` is written again under that extension with its
//! relative specifiers retargeted (`./types` is `./types.cjs`, which
//! TypeScript resolves to `types.d.cts`), and the `.d.ts` tree itself stays
//! only when some format is plain `.js`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{bail, Context};

/// Emits the declarations of `entries` into `out_dir` and lists what it
/// wrote in `emitted` (names relative to `out_dir`, sizes). tsc's
/// diagnostics are printed as a warning when it still emitted (type errors
/// do not hold a declaration back, as under tsdown); a run that emitted
/// nothing fails the build with them.
pub(crate) fn emit_declarations(
    pkg: &oj_config::PackageBuild,
    root: &Path,
    out_dir: &Path,
    entries: &[(String, String)],
    formats: &[String],
    package_type_module: bool,
    emitted: &mut Vec<(String, usize)>,
) -> anyhow::Result<()> {
    let entry_files: Vec<PathBuf> = entries
        .iter()
        .map(|(_, import)| normalize(&root.join(import)))
        .collect();
    // TypeScript emits declarations for TypeScript sources; a JavaScript
    // package's hand-written ones travel with `copy`.
    if !entry_files.iter().any(|f| is_typescript_source(f)) {
        super::build_warning(
            "oj build (package): (!) dts: no entry is a TypeScript file, so no declaration is written (hand-written declarations travel with `copy`)"
                .to_string(),
        );
        return Ok(());
    }
    let root_dir = oj_config::common_directory(&entry_files);
    let tsconfig = pkg
        .config
        .resolve
        .as_ref()
        .and_then(|r| r.tsconfig_file.as_deref())
        .map(|t| root.join(t))
        .or_else(|| Some(root.join("tsconfig.json")).filter(|p| p.is_file()));

    // The project: the package's tsconfig extended with the emit settings
    // and the entries as its files (what they reach is the program, so a
    // test or a script the tsconfig includes is not emitted), plus the
    // tsconfig's own declaration files, which nothing imports and which
    // declare the ambient modules and globals the sources count on.
    let mut compiler = serde_json::Map::new();
    compiler.insert("declaration".into(), true.into());
    compiler.insert("emitDeclarationOnly".into(), true.into());
    compiler.insert("noEmit".into(), false.into());
    // A type error holds no declaration back, as under tsdown.
    compiler.insert("noEmitOnError".into(), false.into());
    compiler.insert("composite".into(), false.into());
    compiler.insert("incremental".into(), false.into());
    compiler.insert("outFile".into(), serde_json::Value::Null);
    let out_dir_text = serde_json::Value::from(out_dir.to_string_lossy().into_owned());
    compiler.insert("outDir".into(), out_dir_text.clone());
    compiler.insert("declarationDir".into(), out_dir_text);
    compiler.insert(
        "rootDir".into(),
        root_dir.to_string_lossy().into_owned().into(),
    );
    // The `@types` packages under the root (and above it), as tsc includes
    // them by default when the tsconfig names no `types` or `typeRoots`;
    // tsrs leaves that default to its caller.
    let names_types = |o: &serde_json::Map<String, serde_json::Value>| {
        o.contains_key("types") || o.contains_key("typeRoots")
    };
    let types_named = tsconfig
        .as_ref()
        .is_some_and(|t| tsconfig_chain_has(t, &names_types))
        || pkg.dts_compiler_options.as_ref().is_some_and(names_types);
    if !types_named {
        let types = visible_types_packages(root);
        if !types.is_empty() {
            compiler.insert(
                "types".into(),
                types.into_iter().map(serde_json::Value::from).collect(),
            );
        }
    }
    if let Some(over) = &pkg.dts_compiler_options {
        compiler.extend(over.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    let mut files = entry_files.clone();
    if let Some(tsconfig) = &tsconfig {
        for ambient in ambient_declarations(tsconfig, out_dir) {
            if !files.contains(&ambient) {
                files.push(ambient);
            }
        }
    }
    let mut project = serde_json::Map::new();
    if let Some(tsconfig) = &tsconfig {
        project.insert(
            "extends".into(),
            tsconfig.to_string_lossy().into_owned().into(),
        );
    }
    project.insert("compilerOptions".into(), compiler.into());
    project.insert(
        "files".into(),
        files
            .iter()
            .map(|f| serde_json::Value::from(f.to_string_lossy().into_owned()))
            .collect::<Vec<_>>()
            .into(),
    );
    project.insert("include".into(), serde_json::Value::Array(Vec::new()));
    // In the package root, as a file of the project's own: `extends` and
    // the paths the base tsconfig names resolve as they would from there.
    let project_file = root.join(format!(
        ".oj-package-dts-{}-{}.tsconfig.json",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::write(
        &project_file,
        serde_json::Value::Object(project).to_string(),
    )
    .with_context(|| format!("write {}", project_file.display()))?;
    let run = oj_typecheck::tsc_captured(vec![
        "-p".into(),
        project_file.to_string_lossy().into_owned(),
    ]);
    let _ = fs::remove_file(&project_file);

    let (written, strayed): (BTreeSet<PathBuf>, BTreeSet<PathBuf>) = run
        .written
        .iter()
        .map(|p| normalize(Path::new(p)))
        .filter(|p| is_declaration(p))
        .partition(|p| p.starts_with(out_dir));
    // A module the entries reach from above their common directory (an
    // entry under `src/cli` importing `src/util.ts`) has its declaration
    // placed above `outDir` by tsc (TS6059 beside it): nothing of a build's
    // lands outside its outDir, so those go, and the build says why.
    if !strayed.is_empty() {
        for file in &strayed {
            let _ = fs::remove_file(file);
        }
        bail!(
            "oj build (package): dts: {} outside the entries' common directory {}, where its declaration cannot sit beside the JS; add an entry under that directory's parent, or set dts.compilerOptions.rootDir and name the entries accordingly",
            strayed
                .iter()
                .map(|f| format!("`{}`", f.strip_prefix(root).unwrap_or(f).display()))
                .collect::<Vec<_>>()
                .join(", "),
            root_dir.strip_prefix(root).unwrap_or(&root_dir).display()
        );
    }
    let output = run.output.trim_end();
    if written.is_empty() || !matches!(run.status, 0 | 2) {
        bail!(
            "oj build (package): tsc wrote no declarations (exit {}){}{}",
            run.status,
            if output.is_empty() { "" } else { ":\n" },
            output
        );
    }
    if !output.is_empty() {
        super::build_warning(format!(
            "oj build (package): (!) tsc reported while writing the declarations:\n{output}"
        ));
    }

    // The extensions the es and cjs files take: `.d.ts` beside `.js`,
    // `.d.mts` beside `.mjs`, `.d.cts` beside `.cjs`.
    let js_exts: BTreeSet<&str> = formats
        .iter()
        .filter(|f| matches!(f.as_str(), "es" | "esm" | "cjs"))
        .map(|f| oj_config::js_extension(f, package_type_module, pkg.fixed_extension))
        .collect();
    let keep_dts = js_exts.contains("js") || js_exts.is_empty();
    let dts_files: Vec<&PathBuf> = written
        .iter()
        .filter(|p| p.to_string_lossy().ends_with(".d.ts"))
        .collect();
    for file in &dts_files {
        let text = fs::read_to_string(file)?;
        let dir = file.parent().unwrap_or(out_dir);
        for ext in js_exts.iter().filter(|e| **e != "js") {
            let variant = with_declaration_extension(file, ext);
            // No declaration map is written for a twin, so none is named.
            let retargeted =
                without_source_map_comment(&retarget_specifiers(&text, dir, ext, &written));
            fs::write(&variant, &retargeted)?;
            emitted.push((relative_name(&variant, out_dir), retargeted.len()));
        }
    }
    for file in &written {
        let name = relative_name(file, out_dir);
        if !keep_dts {
            let _ = fs::remove_file(file);
            continue;
        }
        // The `.d.ts` tree itself: an extensionless relative specifier is
        // what the source wrote, and `node16` resolution refuses one in an
        // ES module, so it names the file (`./types.js`, resolved to
        // `types.d.ts`), as the twins do.
        if name.ends_with(".d.ts") {
            let text = fs::read_to_string(file)?;
            let dir = file.parent().unwrap_or(out_dir);
            let retargeted = retarget_specifiers(&text, dir, "js", &written);
            if retargeted != text {
                fs::write(file, &retargeted)?;
            }
            emitted.push((name, retargeted.len()));
            continue;
        }
        let size = fs::metadata(file).map(|m| m.len() as usize).unwrap_or(0);
        emitted.push((name, size));
    }
    Ok(())
}

static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn is_typescript_source(p: &Path) -> bool {
    let s = p.to_string_lossy();
    (s.ends_with(".ts") || s.ends_with(".tsx") || s.ends_with(".mts") || s.ends_with(".cts"))
        && !is_declaration(p)
}

fn is_declaration(p: &Path) -> bool {
    let s = p.to_string_lossy();
    s.ends_with(".d.ts")
        || s.ends_with(".d.mts")
        || s.ends_with(".d.cts")
        || s.ends_with(".d.ts.map")
}

/// The declaration files of `tsconfig`'s own program (its `files` and
/// `include`, not what they import): `tsc --listFilesOnly` over it, kept to
/// the `.d.ts` files outside node_modules and outside `out_dir`.
fn ambient_declarations(tsconfig: &Path, out_dir: &Path) -> Vec<PathBuf> {
    let run = oj_typecheck::tsc_captured(vec![
        "-p".into(),
        tsconfig.to_string_lossy().into_owned(),
        "--listFilesOnly".into(),
    ]);
    run.output
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('/') && !l.contains("/node_modules/"))
        .map(|l| normalize(Path::new(l)))
        .filter(|p| is_declaration(p) && !p.starts_with(out_dir))
        .collect()
}

/// Whether a tsconfig or one it `extends` has `compilerOptions` for which
/// `has` holds. JSON with comments and trailing commas, as tsc reads it; an
/// `extends` is a path from the config's directory or a package under a
/// node_modules above it.
fn tsconfig_chain_has(
    tsconfig: &Path,
    has: &dyn Fn(&serde_json::Map<String, serde_json::Value>) -> bool,
) -> bool {
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut pending = vec![tsconfig.to_path_buf()];
    while let Some(path) = pending.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let Some(config) = read_tsconfig(&path) else {
            continue;
        };
        if config
            .get("compilerOptions")
            .and_then(|c| c.as_object())
            .is_some_and(has)
        {
            return true;
        }
        let dir = path.parent().unwrap_or(Path::new("/"));
        let bases: Vec<&str> = match config.get("extends") {
            Some(serde_json::Value::String(s)) => vec![s.as_str()],
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(|v| v.as_str()).collect(),
            _ => Vec::new(),
        };
        for base in bases {
            if let Some(found) = resolve_tsconfig_extends(dir, base) {
                pending.push(found);
            }
        }
    }
    false
}

fn read_tsconfig(path: &Path) -> Option<serde_json::Value> {
    let mut text = fs::read_to_string(path).ok()?;
    json_strip_comments::strip(&mut text).ok()?;
    serde_json::from_str(&text).ok()
}

/// The file an `extends` names: a relative or absolute path (with or
/// without `.json`, or a directory holding `tsconfig.json`), else a package
/// path looked up in the `node_modules` directories above `dir`.
fn resolve_tsconfig_extends(dir: &Path, base: &str) -> Option<PathBuf> {
    let as_file = |candidate: PathBuf| -> Option<PathBuf> {
        if candidate.is_file() {
            return Some(candidate);
        }
        let with_json = PathBuf::from(format!("{}.json", candidate.display()));
        if with_json.is_file() {
            return Some(with_json);
        }
        let in_dir = candidate.join("tsconfig.json");
        in_dir.is_file().then_some(in_dir)
    };
    if base.starts_with('.') || Path::new(base).is_absolute() {
        return as_file(normalize(&dir.join(base)));
    }
    dir.ancestors()
        .find_map(|a| as_file(a.join("node_modules").join(base)))
}

/// The packages under every `node_modules/@types` from `root` upwards, by
/// the names tsc's `types` option takes (the directory names), sorted.
fn visible_types_packages(root: &Path) -> Vec<String> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for dir in root.ancestors() {
        let Ok(entries) = fs::read_dir(dir.join("node_modules/@types")) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') && entry.path().is_dir() {
                names.insert(name);
            }
        }
    }
    names.into_iter().collect()
}

fn relative_name(file: &Path, out_dir: &Path) -> String {
    file.strip_prefix(out_dir)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/")
}

/// `x.d.ts` as `x.d.mts` / `x.d.cts` for the `mjs` / `cjs` extension.
fn with_declaration_extension(file: &Path, js_ext: &str) -> PathBuf {
    let s = file.to_string_lossy();
    let stem = s.strip_suffix(".d.ts").unwrap_or(&s);
    PathBuf::from(format!("{stem}.d.{}ts", &js_ext[..1]))
}

/// `text` without its `//# sourceMappingURL=` line.
fn without_source_map_comment(text: &str) -> String {
    text.lines()
        .filter(|l| !l.trim_start().starts_with("//# sourceMappingURL="))
        .map(|l| format!("{l}\n"))
        .collect()
}

/// `path` with `.` and `..` segments folded, no filesystem access.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

static FROM: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(?P<lead>\b(?:from|import)\s*\(?\s*)"(?P<spec>\.\.?/[^"\n]*)""#).unwrap()
});
static FROM_SINGLE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(?P<lead>\b(?:from|import)\s*\(?\s*)'(?P<spec>\.\.?/[^'\n]*)'"#).unwrap()
});
static REFERENCE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(?P<lead><reference\s+path=")(?P<spec>[^"\n]*)""#).unwrap()
});

/// The declaration text with every relative specifier pointed at the
/// sibling variant, where that sibling was written: `./types` and
/// `./types.js` become `./types.cjs` when `types.d.ts` was written, `./dir`
/// becomes `./dir/index.cjs` when `dir/index.d.ts` was, a
/// `/// <reference path>` to a written `.d.ts` follows; anything else (a
/// package, a `.json`, a hand-written declaration `copy` brings) is left
/// as written.
pub(crate) fn retarget_specifiers(
    text: &str,
    dir: &Path,
    js_ext: &str,
    written: &BTreeSet<PathBuf>,
) -> String {
    let was_written = |spec: &str| written.contains(&normalize(&dir.join(spec)));
    let map = |spec: &str| -> String {
        if let Some(stem) = spec.strip_suffix(".d.ts") {
            return if js_ext == "js" || !was_written(spec) {
                spec.to_string()
            } else {
                format!("{stem}.d.{}ts", &js_ext[..1])
            };
        }
        if let Some(stem) = spec.strip_suffix(".js") {
            return if was_written(&format!("{stem}.d.ts")) {
                format!("{stem}.{js_ext}")
            } else {
                spec.to_string()
            };
        }
        if Path::new(spec).extension().is_some() {
            return spec.to_string();
        }
        if was_written(&format!("{spec}.d.ts")) {
            return format!("{spec}.{js_ext}");
        }
        if was_written(&format!("{}/index.d.ts", spec.trim_end_matches('/'))) {
            return format!("{}/index.{js_ext}", spec.trim_end_matches('/'));
        }
        spec.to_string()
    };
    let text = FROM.replace_all(text, |c: &regex::Captures| {
        format!("{}\"{}\"", &c["lead"], map(&c["spec"]))
    });
    let text = FROM_SINGLE.replace_all(&text, |c: &regex::Captures| {
        format!("{}'{}'", &c["lead"], map(&c["spec"]))
    });
    REFERENCE
        .replace_all(&text, |c: &regex::Captures| {
            format!("{}{}\"", &c["lead"], map(&c["spec"]))
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_specifiers_follow_the_variant_and_the_rest_stays() {
        let dir = PathBuf::from("/pkg/dist");
        let written: BTreeSet<PathBuf> = [
            "/pkg/dist/types.d.ts",
            "/pkg/dist/util/index.d.ts",
            "/pkg/dist/protocols/mcp/index.d.ts",
            "/pkg/dist/globals.d.ts",
        ]
        .map(PathBuf::from)
        .into();
        let text = "import type { A } from \"./types\";\nimport { B } from './types.js';\nexport * from \"./util\";\nexport { C } from \"./protocols/mcp/index.js\";\nimport D from \"jose\";\nimport E from \"../outside\";\ntype F = import(\"./types\").A;\n/// <reference path=\"./mcp-app.d.ts\" />\n/// <reference path=\"./globals.d.ts\" />\nimport G from \"./data.json\";\nimport H from \"./copied.js\";\n";
        let out = retarget_specifiers(text, &dir, "cjs", &written);
        assert_eq!(
            out,
            "import type { A } from \"./types.cjs\";\nimport { B } from './types.cjs';\nexport * from \"./util/index.cjs\";\nexport { C } from \"./protocols/mcp/index.cjs\";\nimport D from \"jose\";\nimport E from \"../outside\";\ntype F = import(\"./types.cjs\").A;\n/// <reference path=\"./mcp-app.d.ts\" />\n/// <reference path=\"./globals.d.cts\" />\nimport G from \"./data.json\";\nimport H from \"./copied.js\";\n",
            "a reference to a declaration nothing wrote (one `copy` brings) and a `.js` without a written declaration stay"
        );
        let nested = retarget_specifiers(
            "export type { A } from \"../../types\";\n",
            &dir.join("protocols/mcp"),
            "mjs",
            &written,
        );
        assert_eq!(nested, "export type { A } from \"../../types.mjs\";\n");
        // The `.d.ts` tree itself names the `.js` file; a reference to a
        // `.d.ts` stays.
        let plain = retarget_specifiers(
            "import type { A } from \"./types\";\nexport * from \"./util\";\n/// <reference path=\"./globals.d.ts\" />\n",
            &dir,
            "js",
            &written,
        );
        assert_eq!(
            plain,
            "import type { A } from \"./types.js\";\nexport * from \"./util/index.js\";\n/// <reference path=\"./globals.d.ts\" />\n"
        );
        assert_eq!(
            with_declaration_extension(Path::new("/pkg/dist/index.d.ts"), "mjs"),
            PathBuf::from("/pkg/dist/index.d.mts")
        );
        assert_eq!(
            without_source_map_comment("export {};\n//# sourceMappingURL=index.d.ts.map\n"),
            "export {};\n"
        );
    }

    #[test]
    fn a_tsconfig_chain_is_read_with_comments_and_extends() {
        let root = tempfile::tempdir().unwrap();
        let r = root.path();
        fs::create_dir_all(r.join("node_modules/@tsconfig/node20")).unwrap();
        fs::write(
            r.join("node_modules/@tsconfig/node20/tsconfig.json"),
            "{ \"compilerOptions\": { \"types\": [\"node\"], } }",
        )
        .unwrap();
        fs::write(
            r.join("tsconfig.base.json"),
            "// a comment\n{ \"extends\": \"@tsconfig/node20/tsconfig.json\", \"compilerOptions\": { \"strict\": true } }",
        )
        .unwrap();
        fs::write(
            r.join("tsconfig.json"),
            "{ \"extends\": \"./tsconfig.base\", /* here */ \"compilerOptions\": { \"outDir\": \"dist\", }, }",
        )
        .unwrap();
        let names_types = |o: &serde_json::Map<String, serde_json::Value>| o.contains_key("types");
        assert!(tsconfig_chain_has(&r.join("tsconfig.json"), &names_types));
        assert!(!tsconfig_chain_has(&r.join("tsconfig.json"), &|o| o.contains_key("typeRoots")));
        fs::create_dir_all(r.join("node_modules/@types/node")).unwrap();
        fs::create_dir_all(r.join("node_modules/@types/babel__core")).unwrap();
        fs::create_dir_all(r.join("pkg")).unwrap();
        assert_eq!(
            visible_types_packages(&r.join("pkg")),
            ["babel__core", "node"]
        );
    }
}
