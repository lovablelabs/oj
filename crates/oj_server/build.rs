// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

fn main() {
    source_id();
    // Test binaries load napi addons (the dep optimizer's rolldown), which
    // resolve napi_* symbols against the running executable. Keep all global
    // symbols exported from test executables, as crates/oj_js/build.rs does;
    // the oj binary itself exports exactly deno_napi's list via
    // deno_napi::print_linker_flags in crates/oj/build.rs.
    #[cfg(target_os = "macos")]
    println!("cargo:rustc-link-arg-tests=-Wl,-export_dynamic");
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
    println!("cargo:rustc-link-arg-tests=-rdynamic");
}

/// `OJ_SOURCE_ID`: a digest of the sources of every crate that shapes
/// compiled output, plus the lockfile. Two builds of one package version
/// from different sources (a nightly, a branch, a dirty tree) then salt
/// their persistent caches apart, where the version alone would let one
/// serve the other's compiler output.
fn source_id() {
    use std::hash::Hasher;
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for name in [
        "oj_cache",
        "oj_compiler",
        "oj_config",
        "oj_css",
        "oj_env",
        "oj_graph",
        "oj_js",
        "oj_resolver",
        "oj_rolldown_dev",
        "oj_server",
        "oj_stylex",
    ] {
        let src = crates.join(name).join("src");
        println!("cargo:rerun-if-changed={}", src.display());
        walk(&src, &mut files);
    }
    let lock = crates.join("../Cargo.lock");
    println!("cargo:rerun-if-changed={}", lock.display());
    files.push(lock);
    files.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for file in files {
        if let Ok(bytes) = std::fs::read(&file) {
            let rel = file.strip_prefix(&crates).unwrap_or(&file);
            hasher.write(rel.to_string_lossy().as_bytes());
            hasher.write(&bytes);
        }
    }
    println!("cargo:rustc-env=OJ_SOURCE_ID={:016x}", hasher.finish());
}

/// Code and the assets embedded in it (`include_str!`ed scripts, templates
/// and stylesheets shape output as much as the Rust around them).
const SOURCE_EXTENSIONS: &[&str] = &["rs", "mjs", "js", "cjs", "ts", "tsx", "json", "css", "html"];

fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| SOURCE_EXTENSIONS.contains(&e))
        {
            out.push(path);
        }
    }
}
