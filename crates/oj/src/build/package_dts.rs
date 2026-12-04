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
    let root_dir = oj_config::common_directory(&entry_files);
    let tsconfig = pkg
        .config
        .resolve
        .as_ref()
        .and_then(|r| r.tsconfig_file.as_deref())
        .map(|t| root.join(t))
        .or_else(|| Some(root.join("tsconfig.json")).filter(|p| p.is_file()));

    // The project: the package's tsconfig extended with the emit settings
    // and the entries as its files (what they reach is the program), so a
    // test or a script the tsconfig includes is not emitted.
    let mut compiler = serde_json::Map::new();
    compiler.insert("declaration".into(), true.into());
    compiler.insert("emitDeclarationOnly".into(), true.into());
    compiler.insert("noEmit".into(), false.into());
    compiler.insert("composite".into(), false.into());
    compiler.insert("incremental".into(), false.into());
    compiler.insert(
        "outDir".into(),
        out_dir.to_string_lossy().into_owned().into(),
    );
    compiler.insert(
        "rootDir".into(),
        root_dir.to_string_lossy().into_owned().into(),
    );
    if let Some(over) = &pkg.dts_compiler_options {
        compiler.extend(over.iter().map(|(k, v)| (k.clone(), v.clone())));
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
        entry_files
            .iter()
            .map(|f| serde_json::Value::from(f.to_string_lossy().into_owned()))
            .collect::<Vec<_>>()
            .into(),
    );
    project.insert("include".into(), serde_json::Value::Array(Vec::new()));
    let project_file = std::env::temp_dir().join(format!(
        "oj-dts-{}-{}.json",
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

    let written: BTreeSet<PathBuf> = run
        .written
        .iter()
        .map(|p| normalize(Path::new(p)))
        .filter(|p| p.starts_with(out_dir) && is_declaration(p))
        .collect();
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
            let retargeted = retarget_specifiers(&text, dir, ext, &written);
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

fn is_declaration(p: &Path) -> bool {
    let s = p.to_string_lossy();
    s.ends_with(".d.ts")
        || s.ends_with(".d.mts")
        || s.ends_with(".d.cts")
        || s.ends_with(".d.ts.map")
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
/// sibling variant: `./types` and `./types.js` become `./types.cjs` when
/// `types.d.ts` was written, `./dir` becomes `./dir/index.cjs` when
/// `dir/index.d.ts` was, a `/// <reference path>` to a `.d.ts` follows,
/// anything else is left as written.
pub(crate) fn retarget_specifiers(
    text: &str,
    dir: &Path,
    js_ext: &str,
    written: &BTreeSet<PathBuf>,
) -> String {
    let map = |spec: &str| -> String {
        if let Some(stem) = spec.strip_suffix(".d.ts") {
            return if js_ext == "js" {
                spec.to_string()
            } else {
                format!("{stem}.d.{}ts", &js_ext[..1])
            };
        }
        if let Some(stem) = spec.strip_suffix(".js") {
            return format!("{stem}.{js_ext}");
        }
        if Path::new(spec).extension().is_some() {
            return spec.to_string();
        }
        let target = normalize(&dir.join(spec));
        if written.contains(&PathBuf::from(format!("{}.d.ts", target.display()))) {
            return format!("{spec}.{js_ext}");
        }
        if written.contains(&target.join("index.d.ts")) {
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
        ]
        .map(PathBuf::from)
        .into();
        let text = "import type { A } from \"./types\";\nimport { B } from './types.js';\nexport * from \"./util\";\nexport { C } from \"./protocols/mcp/index.js\";\nimport D from \"jose\";\nimport E from \"../outside\";\ntype F = import(\"./types\").A;\n/// <reference path=\"./mcp-app.d.ts\" />\nimport G from \"./data.json\";\n";
        let out = retarget_specifiers(text, &dir, "cjs", &written);
        assert_eq!(
            out,
            "import type { A } from \"./types.cjs\";\nimport { B } from './types.cjs';\nexport * from \"./util/index.cjs\";\nexport { C } from \"./protocols/mcp/index.cjs\";\nimport D from \"jose\";\nimport E from \"../outside\";\ntype F = import(\"./types.cjs\").A;\n/// <reference path=\"./mcp-app.d.cts\" />\nimport G from \"./data.json\";\n"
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
            "import type { A } from \"./types\";\nexport * from \"./util\";\n/// <reference path=\"./mcp-app.d.ts\" />\n",
            &dir,
            "js",
            &written,
        );
        assert_eq!(
            plain,
            "import type { A } from \"./types.js\";\nexport * from \"./util/index.js\";\n/// <reference path=\"./mcp-app.d.ts\" />\n"
        );
        assert_eq!(
            with_declaration_extension(Path::new("/pkg/dist/index.d.ts"), "mjs"),
            PathBuf::from("/pkg/dist/index.d.mts")
        );
    }
}
