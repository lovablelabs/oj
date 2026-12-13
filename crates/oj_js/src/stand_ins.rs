//! Packages oj answers for itself when engine code imports them: a module
//! file inside one is served oj's stand-in, never the package's own code.
//! `@stylexjs/unplugin` always; `@tanstack/<framework>-start/plugin/vite`
//! when the engine's owner switched that on ([`StandIns`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const STYLEX_UNPLUGIN: &str = include_str!("stand_ins/stylex-unplugin.js");
const START_PLUGIN: &str = include_str!("stand_ins/tanstack-start-plugin.js");

/// The frameworks whose Start package has the `plugin/vite` module the
/// stand-in covers (`tanstack-<framework>-start:config` is its first plugin).
const START_FRAMEWORKS: &[&str] = &["react", "solid"];

/// The stand-ins an engine switches on beyond the always-on ones, shared
/// with its loaders so the owner can switch one after the engine spawned (a
/// plugin host's engine starts before the boot knows what it serves). A
/// module already loaded stays what it was.
#[derive(Debug, Clone, Default)]
pub struct StandIns {
    start_plugin: Arc<AtomicBool>,
}

impl StandIns {
    /// Whether `@tanstack/<framework>-start/plugin/vite` is stood in for
    /// (stand_ins/tanstack-start-plugin.js): Start's Vite plugins by name,
    /// enforce, apply and environment, with no hooks, for a dev server's
    /// plugin host that runs none of them. The list is the one
    /// `@tanstack/start-plugin-core` 1.171.50 returns, checked against that
    /// version (oj_js's stand_ins test); the owner switches it on for the
    /// plugin cores its own import check covers, 1.171.34 to 1.172.x, and
    /// no other (1.169 names the entry plugin differently and has a
    /// dev-server plugin more).
    pub fn start_plugin(&self) -> bool {
        self.start_plugin.load(Ordering::Acquire)
    }

    /// Switches the Start plugin stand-in on or off.
    pub fn set_start_plugin(&self, on: bool) {
        self.start_plugin.store(on, Ordering::Release);
    }
}

/// `@stylexjs/unplugin`'s bundler adapters, each a module of its own
/// (`@stylexjs/unplugin/vite`) whose default export is the adapter.
const STYLEX_ADAPTERS: &[&str] = &[
    "bun", "esbuild", "farm", "rolldown", "rollup", "rspack", "unloader", "vite", "webpack",
];

/// The package's modules served as they are: what its real Vite adapter
/// requires when the stand-in evaluates it (see the stand-in's
/// `realVitePlugin`).
const STYLEX_REAL_MODULES: &[&str] = &["core", "consts", "dev-inject-middleware"];

/// How the engine is loading the file.
#[derive(Clone, Copy)]
pub(crate) enum Format {
    /// `import`: the module loader.
    Esm,
    /// `require()`: Node's CommonJS loader.
    CommonJs,
}

/// The stand-in for the module file at `path`, when its package is one oj
/// replaces.
pub(crate) fn source_for(path: &str, format: Format, stand_ins: &StandIns) -> Option<String> {
    let path = path.replace('\\', "/");
    start_plugin_source(&path, format, stand_ins).or_else(|| stylex_source(&path, format))
}

/// The Start plugin stand-in, for the package's ESM `plugin/vite` module
/// (its only build of it) while the switch is on.
fn start_plugin_source(path: &str, format: Format, stand_ins: &StandIns) -> Option<String> {
    if !stand_ins.start_plugin() || !matches!(format, Format::Esm) {
        return None;
    }
    let (_, rest) = path.rsplit_once("/node_modules/@tanstack/")?;
    let (package, file) = rest.split_once('/')?;
    let framework = package.strip_suffix("-start")?;
    if !START_FRAMEWORKS.contains(&framework) || file != "dist/esm/plugin/vite.js" {
        return None;
    }
    Some(START_PLUGIN.replace("__OJ_FRAMEWORK__", framework))
}

/// The StyleX stand-in, for every module of `@stylexjs/unplugin` but the
/// ones its real Vite adapter needs.
fn stylex_source(path: &str, format: Format) -> Option<String> {
    let (prefix, file) = path.split_once("/node_modules/@stylexjs/unplugin/")?;
    let name = file.rsplit('/').next()?;
    let (stem, ext) = name.split_once('.')?;
    if !matches!(ext, "js" | "mjs" | "cjs") || STYLEX_REAL_MODULES.contains(&stem) {
        return None;
    }
    let default = if STYLEX_ADAPTERS.contains(&stem) {
        stem
    } else {
        "stylex"
    };
    let dir = serde_json::Value::String(format!("{prefix}/node_modules/@stylexjs/unplugin"));
    let names = "bun, esbuild, farm, rolldown, rollup, rspack, unloader, vite, webpack";
    let (prelude, exports) = match format {
        Format::Esm => (
            format!(
                "import {{ createRequire as __ojCreateRequire }} from \"node:module\";\n\
                 import {{ readFileSync as __ojReadFile, realpathSync as __ojRealpath }} from \"node:fs\";\n\
                 import {{ dirname as __ojDirname }} from \"node:path\";\n\
                 const __ojUnpluginDir = {dir};\n"
            ),
            format!(
                "export {{ {names} }};\n\
                 export {{ stylexPlugin as createStylexBunPlugin, stylexPlugin as unpluginFactory, stylex as unplugin }};\n\
                 export default {default};\n"
            ),
        ),
        // The package's CommonJS build: named exports beside `default`,
        // flagged `__esModule` for bundlers' interop.
        Format::CommonJs => (
            format!(
                "const {{ createRequire: __ojCreateRequire }} = require(\"node:module\");\n\
                 const {{ readFileSync: __ojReadFile, realpathSync: __ojRealpath }} = require(\"node:fs\");\n\
                 const {{ dirname: __ojDirname }} = require(\"node:path\");\n\
                 const __ojUnpluginDir = {dir};\n"
            ),
            format!(
                "module.exports = {{ __esModule: true, {names}, createStylexBunPlugin: stylexPlugin, \
                 unpluginFactory: stylexPlugin, unplugin: stylex, default: {default} }};\n"
            ),
        ),
    };
    Some(format!("{prelude}{STYLEX_UNPLUGIN}\n{exports}"))
}

#[cfg(test)]
mod tests {
    use super::{source_for as source_for_with, Format, StandIns};

    fn source_for(path: &str, format: Format) -> Option<String> {
        source_for_with(path, format, &StandIns::default())
    }

    #[test]
    fn the_start_plugin_is_stood_in_for_only_while_switched_on() {
        let switched = StandIns::default();
        let react = "/app/node_modules/@tanstack/react-start/dist/esm/plugin/vite.js";
        assert!(source_for_with(react, Format::Esm, &switched).is_none());
        switched.set_start_plugin(true);
        let code = source_for_with(react, Format::Esm, &switched).unwrap();
        assert!(code.contains("const FRAMEWORK = \"react\";"));
        assert!(code.contains("export function tanstackStart()"));
        assert!(code.contains("\"tanstack-start-core::server-fn:client\""));
        let solid = "/app/node_modules/.pnpm/@tanstack+solid-start@1.170.0/node_modules/@tanstack/solid-start/dist/esm/plugin/vite.js";
        assert!(source_for_with(solid, Format::Esm, &switched)
            .unwrap()
            .contains("const FRAMEWORK = \"solid\";"));
        // The switch is shared by its clones, so the owner's switch reaches the loaders'.
        let shared = switched.clone();
        shared.set_start_plugin(false);
        assert!(!switched.start_plugin());
        switched.set_start_plugin(true);
        // The package's other modules, another Start package and a CommonJS
        // load are not covered.
        for other in [
            "/app/node_modules/@tanstack/react-start/dist/esm/plugin/shared.js",
            "/app/node_modules/@tanstack/react-start/dist/esm/client.js",
            "/app/node_modules/@tanstack/start-plugin-core/dist/esm/vite/plugin.js",
            "/app/node_modules/@tanstack/vue-start/dist/esm/plugin/vite.js",
        ] {
            assert!(
                source_for_with(other, Format::Esm, &switched).is_none(),
                "{other}"
            );
        }
        assert!(source_for_with(react, Format::CommonJs, &switched).is_none());
    }

    #[test]
    fn every_module_of_the_package_is_the_stand_in() {
        let entry = source_for(
            "/app/node_modules/@stylexjs/unplugin/lib/es/index.mjs",
            Format::Esm,
        )
        .unwrap();
        assert!(entry.ends_with("export default stylex;\n"));
        assert!(entry.contains("const __ojUnpluginDir = \"/app/node_modules/@stylexjs/unplugin\";"));
        assert!(
            entry.contains("import { createRequire as __ojCreateRequire } from \"node:module\";")
        );
        let vite = source_for(
            "/app/node_modules/.pnpm/@stylexjs+unplugin@0.19.0/node_modules/@stylexjs/unplugin/lib/vite.js",
            Format::CommonJs,
        )
        .unwrap();
        assert!(vite.contains("__esModule: true") && vite.contains("default: vite }"));
        assert!(vite.contains(
            "const __ojUnpluginDir = \"/app/node_modules/.pnpm/@stylexjs+unplugin@0.19.0/node_modules/@stylexjs/unplugin\";"
        ));
        assert!(vite.contains("= require(\"node:module\");"));
        assert!(source_for(
            "/app/node_modules/@stylexjs/unplugin/package.json",
            Format::Esm
        )
        .is_none());
        assert!(source_for(
            "/app/node_modules/@stylexjs/stylex/lib/index.js",
            Format::Esm
        )
        .is_none());
    }

    /// The modules the package's real Vite adapter requires load as they
    /// are, so the stand-in can evaluate the adapter from its file.
    #[test]
    fn the_adapters_dependencies_are_the_packages_own() {
        for file in [
            "lib/core.js",
            "lib/consts.js",
            "lib/dev-inject-middleware.js",
            "lib/es/core.mjs",
        ] {
            assert!(
                source_for(
                    &format!("/app/node_modules/@stylexjs/unplugin/{file}"),
                    Format::CommonJs
                )
                .is_none(),
                "{file}"
            );
        }
        assert!(source_for(
            "/app/node_modules/@stylexjs/unplugin/lib/rollup.js",
            Format::CommonJs
        )
        .is_some());
    }
}
