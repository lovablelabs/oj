// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A package's module the loader hands the engine with one expression
//! rewritten, where oj needs a hand in what that code does and the package
//! offers no hook: each patch names the file and the exact text it replaces,
//! and a file whose text moved is served as it is (the package then behaves
//! as it does under Vite, nothing worse).

use deno_core::url::Url;

/// `@cloudflare/vite-plugin`'s dev server reads Vite's module runner (its
/// own bundled copy) off disk and hands the bytes to Miniflare as the runner
/// worker's `vite/module-runner` module. The read goes through a named
/// `node:fs` import, which nothing in the engine's JS can wrap, so the
/// expression is routed through `globalThis.__ojRunnerModule` when the host
/// defines it (plugin-host.mjs: the runner's cache revalidation off until a
/// hot update), else left to itself.
const CLOUDFLARE_PLUGIN_RUNNER_READ: &str = r#"contents: fs$1.readFileSync(fileURLToPath(new URL(satisfiesMinimumViteVersion("7.2.0") ? MODULE_RUNNER_PATH : MODULE_RUNNER_LEGACY_PATH, import.meta.url)))"#;
const CLOUDFLARE_PLUGIN_RUNNER_READ_PATCHED: &str = r#"contents: (globalThis.__ojRunnerModule ?? ((bytes) => bytes))(fs$1.readFileSync(fileURLToPath(new URL(satisfiesMinimumViteVersion("7.2.0") ? MODULE_RUNNER_PATH : MODULE_RUNNER_LEGACY_PATH, import.meta.url))))"#;

/// The source of the module at `specifier` with its patch applied, when
/// the file is one with a patch and the text the patch names is there once.
pub(crate) fn patched(specifier: &Url, source: &str) -> Option<String> {
    let path = specifier.path();
    if path.ends_with("/node_modules/@cloudflare/vite-plugin/dist/index.mjs") {
        return replace_once(
            source,
            CLOUDFLARE_PLUGIN_RUNNER_READ,
            CLOUDFLARE_PLUGIN_RUNNER_READ_PATCHED,
        );
    }
    None
}

fn replace_once(source: &str, from: &str, to: &str) -> Option<String> {
    let at = source.find(from)?;
    if source[at + from.len()..].contains(from) {
        return None;
    }
    let mut out = String::with_capacity(source.len() + to.len() - from.len());
    out.push_str(&source[..at]);
    out.push_str(to);
    out.push_str(&source[at + from.len()..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin_url() -> Url {
        Url::parse("file:///app/node_modules/@cloudflare/vite-plugin/dist/index.mjs").unwrap()
    }

    #[test]
    fn the_cloudflare_plugins_runner_read_goes_through_the_hosts_hook() {
        let source = format!("const a = 1;\n{{ path: p, {CLOUDFLARE_PLUGIN_RUNNER_READ} }}\n");
        let out = patched(&plugin_url(), &source).unwrap();
        assert!(out.contains("globalThis.__ojRunnerModule ?? ((bytes) => bytes)"));
        assert!(out.ends_with(" }\n"));
        assert_eq!(out.matches("fs$1.readFileSync").count(), 1);
    }

    #[test]
    fn a_file_whose_text_moved_is_served_as_it_is() {
        assert!(patched(&plugin_url(), "contents: fs.readFileSync(runnerPath)").is_none());
        let twice = format!("{CLOUDFLARE_PLUGIN_RUNNER_READ}\n{CLOUDFLARE_PLUGIN_RUNNER_READ}");
        assert!(patched(&plugin_url(), &twice).is_none());
        let other = Url::parse("file:///app/node_modules/other/dist/index.mjs").unwrap();
        assert!(patched(&other, CLOUDFLARE_PLUGIN_RUNNER_READ).is_none());
    }

    // The installed plugin's dist, where the e2e fixture is installed.
    #[test]
    fn the_installed_plugin_has_the_text_the_patch_names() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../e2e/fixtures/cloudflare-deps/node_modules/@cloudflare/vite-plugin/dist/index.mjs");
        let Ok(source) = std::fs::read_to_string(&path) else {
            eprintln!("skipping: npm ci --prefix e2e/fixtures/cloudflare-deps");
            return;
        };
        let url = Url::from_file_path(path.canonicalize().unwrap()).unwrap();
        assert!(
            patched(&url, &source).is_some(),
            "the plugin's runner read moved; update CLOUDFLARE_PLUGIN_RUNNER_READ"
        );
    }
}
