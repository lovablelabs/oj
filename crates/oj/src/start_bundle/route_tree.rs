// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The client's route tree. Start's `tanstack-start:route-tree-client-plugin`
//! (`enforce: "pre"`, client environment only) loads the generated tree's id
//! with the tree rebuilt from the generator's crawl, server-only subtrees
//! pruned (`pruneServerOnlySubtrees`): a route whose only option is `server`
//! never reaches the browser. generate.mjs writes that tree beside the
//! generated one; this plugin loads it in its place.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use oj_compiler::route_split::Groupings;
use rolldown_common::ModuleType;
use rolldown_plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, Plugin, SharedLoadPluginContext,
};

#[derive(Debug)]
pub(crate) struct ClientRouteTree {
    /// The generated tree the app imports (`generatedRouteTree`).
    pub tree: PathBuf,
    /// The client's tree generate.mjs wrote.
    pub client: PathBuf,
}

impl ClientRouteTree {
    pub fn new(start: &super::StartConfig) -> Self {
        Self {
            tree: start.route_tree(),
            client: start.cache.join(super::CLIENT_ROUTE_TREE),
        }
    }
}

impl Plugin for ClientRouteTree {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("oj:start-client-route-tree")
    }

    fn register_hook_usage(&self) -> rolldown_plugin::HookUsage {
        rolldown_plugin::HookUsage::Load
    }

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        let file = args.id.split(['?', '#']).next().unwrap_or(args.id);
        if std::path::Path::new(file) != self.tree {
            return Ok(None);
        }
        // No client tree (a generator that could not crawl): the generated
        // tree serves, as before.
        let Ok(code) = std::fs::read_to_string(&self.client) else {
            return Ok(None);
        };
        Ok(Some(HookLoadOutput {
            code: code.into(),
            module_type: Some(ModuleType::Js),
            ..Default::default()
        }))
    }
}

/// The route files the generated tree imports: the code splitter's
/// `routesByFile`, which its generator fills; oj reads it off the tree it
/// wrote, again whenever the tree's text changes. The text, not its
/// modification time, tells a rewrite: two writes can land in one tick of
/// the file clock, and the second's routes would wait for the next.
#[derive(Debug)]
pub(crate) struct RouteFiles {
    tree: PathBuf,
    /// How the generator spells a route file's import (`addExtensions`):
    /// its stem, its name, or its stem with the configured extension.
    add_extensions: oj_route_tree::AddExtensions,
    /// The tree's imports (as written), by the text they were read from.
    files: std::sync::Mutex<Option<(String, HashSet<PathBuf>)>>,
}

impl RouteFiles {
    pub fn new(tree: PathBuf) -> Self {
        Self {
            tree,
            add_extensions: oj_route_tree::AddExtensions::Strip,
            files: std::sync::Mutex::new(None),
        }
    }

    /// With the config's `addExtensions` (`configured_add_extensions`).
    pub fn with_add_extensions(mut self, add_extensions: oj_route_tree::AddExtensions) -> Self {
        self.add_extensions = add_extensions;
        self
    }

    /// Whether `file` is a route the generator knows: one the tree imports.
    /// Asked for each app module the splitter sees, so the tree is read
    /// each time (a page-cached file of some kilobytes) and parsed again
    /// only when its text changed.
    pub fn contains(&self, file: &Path) -> bool {
        let Ok(text) = std::fs::read_to_string(&self.tree) else {
            return false;
        };
        let mut cache = self.files.lock().unwrap();
        if cache.as_ref().is_none_or(|(read, _)| *read != text) {
            let files = route_tree_imports(&self.tree, &text);
            *cache = Some((text, files));
        }
        // The import the generator writes for this file (its `removeExt`):
        // the name less its last extension (`./routes/docs.js` for
        // docs.js.tsx), the name whole under `addExtensions: true`, or the
        // name with the configured extension in place of its own
        // (`./routes/posts.js` for posts.tsx under `addExtensions: ".js"`).
        let import = oj_route_tree::remove_ext(&file.to_string_lossy(), &self.add_extensions);
        cache
            .as_ref()
            .is_some_and(|(_, files)| files.contains(Path::new(&import)))
    }
}

/// The files a generated route tree imports (`import { Route as X } from
/// "./routes/x"`, or from `/app/src/routes/x` under
/// `importRoutesUsingAbsolutePaths`), as written, made absolute, with no
/// `..` or `.` left in them (a tree outside the routes directory imports
/// `./../routes/x`; the bundler's ids carry none), so a route file's id
/// matches by the import the generator writes for it (`RouteFiles::contains`).
/// What looks like an extension is not stripped: `./routes/docs.js` is
/// docs.js.tsx's stem, not docs.tsx's. A package import is no route, nor a
/// type import (the footer's `import type { getRouter }`): a route is a
/// value the tree imports.
fn route_tree_imports(tree: &Path, text: &str) -> HashSet<PathBuf> {
    let dir = tree.parent().unwrap_or(tree);
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if !line.starts_with("import ") || line.starts_with("import type ") {
                return None;
            }
            let (_, rest) = line.rsplit_once(" from ")?;
            let spec = rest.trim().trim_end_matches(';').trim_matches(['\'', '"']);
            let path = if spec.starts_with("./") || spec.starts_with("../") {
                dir.join(spec)
            } else if Path::new(spec).is_absolute() {
                PathBuf::from(spec)
            } else {
                return None;
            };
            Some(normalize(&path))
        })
        .collect()
}

/// The config's `addExtensions` (`tanstackStart({ router: { addExtensions } })`,
/// read as the generator's config schema reads it: `false` or unset strips
/// a route file's extension from its import in the tree, `true` keeps it,
/// a string replaces it, with a leading dot added when it has none).
pub(crate) fn configured_add_extensions(
    config: &oj_config::OjConfig,
) -> oj_route_tree::AddExtensions {
    use oj_route_tree::AddExtensions;
    match config
        .vite_start_router
        .as_ref()
        .and_then(|r| r.options.get("addExtensions"))
    {
        None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false)) => {
            AddExtensions::Strip
        }
        Some(serde_json::Value::String(s)) => AddExtensions::Ext(if s.starts_with('.') {
            s.clone()
        } else {
            format!(".{s}")
        }),
        Some(_) => AddExtensions::Keep,
    }
}

/// `path` with its `..` and `.` components resolved lexically.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// The groupings `tanstackStart({ router: { codeSplittingOptions: {
/// defaultBehavior } } })` configures, as the config extraction recorded
/// them with the generator's options (Start spreads the app's
/// `codeSplittingOptions` into both of its splitters'); None for the
/// splitter's default. The schema checked the value when the config
/// resolved, so a malformed one reads as none.
pub(crate) fn configured_groupings(config: &oj_config::OjConfig) -> Option<Groupings> {
    let behavior = config
        .vite_start_router
        .as_ref()?
        .options
        .get("codeSplittingOptions")?
        .get("defaultBehavior")?;
    let keys: Vec<Vec<&str>> = behavior
        .as_array()?
        .iter()
        .map(|group| {
            group
                .as_array()?
                .iter()
                .map(serde_json::Value::as_str)
                .collect::<Option<Vec<_>>>()
        })
        .collect::<Option<_>>()?;
    oj_compiler::route_split::groupings_from_keys(&keys).ok()
}

/// Says so, once per boot or build, when the route code splitting stays on
/// the plugin host (`oj_server::plugins::start_routes_split_in_host`: the
/// config's splitter options, or the installed router-plugin's version):
/// Start's own splitter plugins and its router generator run there, as
/// under Vite, and oj's splitter stands aside. The line names the reason,
/// so a slower boot has it on the terminal.
pub(crate) fn note_routes_split_in_host(root: &Path, config: &oj_config::OjConfig) {
    if let Some(why) = oj_server::plugins::start_routes_split_in_host(root, config) {
        eprintln!(
            "oj: {why}: the routes are split by Start's own code splitter on the plugin host"
        );
    }
}

/// oj's route code splitter for the environments the plugin host creates
/// from the app's Vite (`oj_server::plugins::RouteSplitter`, plugin-host.mjs
/// `runnerRouteSplit`): the compiles the Start host runs on its own route
/// modules (`start_host.rs`), over the same generated tree and configured
/// groupings, for the modules a worker environment's module runner loads
/// through the host.
pub(crate) struct RunnerRouteSplitter {
    route_files: RouteFiles,
    groupings: Option<Groupings>,
}

impl RunnerRouteSplitter {
    pub(crate) fn new(route_files: RouteFiles, groupings: Option<Groupings>) -> Self {
        Self {
            route_files,
            groupings,
        }
    }
}

impl oj_server::plugins::RouteSplitter for RunnerRouteSplitter {
    fn split(&self, id: &str, code: &str, client: bool) -> Result<Option<String>, String> {
        use oj_compiler::route_split::{split_module, Module, Side};
        let (file, query) = match id.split_once('?') {
            Some((file, query)) => (file, Some(query)),
            None => (id, None),
        };
        // The tree is read only for a module that can be a route (one
        // naming a route factory): the split needs both.
        let is_route = query.is_none()
            && oj_compiler::route_options::names_a_route_factory(code)
            && self.route_files.contains(Path::new(file));
        let module = Module {
            side: if client { Side::Client } else { Side::Server },
            dev: true,
            is_route,
            groupings: self.groupings.as_ref(),
        };
        split_module(code, id, module).map_err(|e| format!("{id}: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The runner splitter answers as the Start host's compile does: a route
    // the tree imports has its component moved out for the server, a split
    // id compiles into the component's module, and a module the tree does
    // not import is left alone.
    #[test]
    fn the_runner_splitter_splits_the_routes_the_tree_imports() {
        use oj_server::plugins::RouteSplitter;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("routes")).unwrap();
        let tree = src.join("routeTree.gen.ts");
        std::fs::write(
            &tree,
            "import { Route as rootRouteImport } from './routes/__root'\nimport { Route as IndexRouteImport } from './routes/index'\n",
        )
        .unwrap();
        let route = src.join("routes/index.tsx");
        let code = concat!(
            "import { createFileRoute } from \"@tanstack/react-router\";\n",
            "export const Route = createFileRoute(\"/\")({\n",
            "  component: Home,\n",
            "});\n",
            "function Home() {\n",
            "  return <p>home</p>;\n",
            "}\n",
        );
        let splitter = RunnerRouteSplitter::new(RouteFiles::new(tree), None);
        let id = route.to_string_lossy().into_owned();
        let server = splitter.split(&id, code, false).unwrap().unwrap();
        assert!(
            server.contains("lazyRouteComponent($$splitComponentImporter, 'component')"),
            "{server}"
        );
        assert!(
            server.contains(&format!("import('{id}?tsr-split=component')")),
            "{server}"
        );
        assert!(!server.contains("function Home"), "{server}");
        let split = splitter
            .split(&format!("{id}?tsr-split=component"), code, false)
            .unwrap()
            .unwrap();
        assert!(split.contains("function Home"), "{split}");
        assert!(split.contains("export { Home as component }"), "{split}");
        // A client environment's compile adds the refresh pieces.
        let client = splitter.split(&id, code, true).unwrap().unwrap();
        assert!(client.contains("import.meta.hot"), "{client}");
        // Not a route the tree imports: nothing to split.
        let other = src.join("routes/other.tsx").to_string_lossy().into_owned();
        assert_eq!(splitter.split(&other, code, false).unwrap(), None);
    }

    // `codeSplittingOptions.defaultBehavior`, recorded with the generator's
    // options, is the splitter's groupings; a config without one, or one
    // naming an unknown option (which Start's schema would have refused),
    // leaves the default.
    #[test]
    fn the_configured_groupings_are_the_recorded_default_behavior() {
        use oj_compiler::route_split::SplitNode;
        let with = |options: serde_json::Value| oj_config::OjConfig {
            vite_start_router: Some(oj_config::StartRouterPaths {
                routes_directory: "/app/src/routes".into(),
                generated_route_tree: "/app/src/routeTree.gen.ts".into(),
                options: options.as_object().cloned().unwrap_or_default(),
            }),
            ..Default::default()
        };
        assert_eq!(configured_groupings(&oj_config::OjConfig::default()), None);
        assert_eq!(
            configured_groupings(&with(serde_json::json!({ "quoteStyle": "single" }))),
            None
        );
        assert_eq!(
            configured_groupings(&with(serde_json::json!({
                "codeSplittingOptions": {
                    "defaultBehavior": [["component", "loader"], ["pendingComponent", "errorComponent", "notFoundComponent"]]
                }
            }))),
            Some(vec![
                vec![SplitNode::Component, SplitNode::Loader],
                vec![
                    SplitNode::PendingComponent,
                    SplitNode::ErrorComponent,
                    SplitNode::NotFoundComponent
                ],
            ])
        );
        assert_eq!(
            configured_groupings(&with(serde_json::json!({
                "codeSplittingOptions": { "defaultBehavior": [["component"], ["ssr"]] }
            }))),
            None
        );
    }

    // The code splitter's routesByFile, read off the generated tree: every
    // route import, a dotted file name and a footer import naming its
    // extension included.
    #[test]
    fn the_route_files_are_the_trees_imports() {
        let tree = Path::new("/app/src/routeTree.gen.ts");
        let text = [
            "import { Route as rootRouteImport } from './routes/__root'",
            "import { Route as ApiHookRouteImport } from './routes/api/public/hook'",
            "import { Route as ConsentRouteImport } from './routes/[.]well-known.consent'",
            // The footer's type import is no route.
            "import type { getRouter } from './router.tsx'",
            // importRoutesUsingAbsolutePaths, and a tree outside the routes
            // directory (`./../`): what the bundler ids are, nothing more.
            "import { Route as AbsRouteImport } from '/app/src/routes/abs'",
            "import { Route as UpRouteImport } from './../src/routes/up'",
            "import { Route as DotRouteImport } from '././routes/./dot'",
            // A route file named docs.js.tsx, imported by its stem; and one
            // imported with its extension kept.
            "import { Route as DocsJsRouteImport } from './routes/docs.js'",
            "import { Route as PostsRouteImport } from './routes/posts.tsx'",
            "import { createStart } from \"@tanstack/react-start\";",
            "const x = 1",
        ]
        .join("\n");
        let files = route_tree_imports(tree, &text);
        for want in [
            "/app/src/routes/__root",
            "/app/src/routes/api/public/hook",
            "/app/src/routes/[.]well-known.consent",
            "/app/src/routes/abs",
            "/app/src/routes/up",
            "/app/src/routes/dot",
            "/app/src/routes/docs.js",
            "/app/src/routes/posts.tsx",
        ] {
            assert!(files.contains(Path::new(want)), "{want}: {files:?}");
        }
        assert!(
            !files.contains(Path::new("/app/src/router.tsx")),
            "{files:?}"
        );
        assert_eq!(files.len(), 8, "{files:?}");
    }

    // A route file is one the tree on disk imports, re-read when the tree
    // changes, within one tick of the file clock included.
    #[test]
    fn route_files_follow_the_tree_on_disk() {
        let dir = std::env::temp_dir().join(format!("oj-route-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/routes")).unwrap();
        let tree = dir.join("src/routeTree.gen.ts");
        let files = RouteFiles::new(tree.clone());
        assert!(
            !files.contains(&dir.join("src/routes/a.tsx")),
            "no tree yet"
        );
        std::fs::write(&tree, "import { Route as A } from './routes/a'\n").unwrap();
        assert!(files.contains(&dir.join("src/routes/a.tsx")));
        assert!(!files.contains(&dir.join("src/routes/b.tsx")));
        let first = std::fs::metadata(&tree).unwrap().modified().unwrap();
        std::fs::write(
            &tree,
            "import { Route as A } from './routes/a'\nimport { Route as B } from './routes/b'\n",
        )
        .unwrap();
        // The rewrite is pinned to the first write's time: what the clock
        // gives two writes close enough together.
        std::fs::File::open(&tree)
            .unwrap()
            .set_modified(first)
            .unwrap();
        assert!(
            files.contains(&dir.join("src/routes/b.tsx")),
            "the rewritten tree"
        );
        std::fs::write(&tree, "import { Route as B } from './routes/b'\n").unwrap();
        std::fs::File::open(&tree)
            .unwrap()
            .set_modified(first)
            .unwrap();
        assert!(
            !files.contains(&dir.join("src/routes/a.tsx")),
            "a route the rewritten tree dropped"
        );
        // A route file with a dot in its name is imported by its stem
        // (`docs.js` for docs.js.tsx): a route, and docs.tsx is not one.
        std::fs::write(&tree, "import { Route as D } from './routes/docs.js'\n").unwrap();
        assert!(
            files.contains(&dir.join("src/routes/docs.js.tsx")),
            "a dotted name"
        );
        assert!(!files.contains(&dir.join("src/routes/docs.tsx")));
        assert!(
            !files.contains(&dir.join("src/routes/docs.js")),
            "no such import either"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A route file is matched by the import the generator writes for it
    // under the config's `addExtensions`: the name whole under `true`, the
    // stem with the configured extension under a string (`posts.js` for
    // posts.tsx, `docs.js.js` for docs.js.tsx).
    #[test]
    fn route_files_follow_add_extensions() {
        use oj_route_tree::AddExtensions;
        let dir = std::env::temp_dir().join(format!("oj-route-files-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/routes")).unwrap();
        let tree = dir.join("src/routeTree.gen.ts");
        std::fs::write(
            &tree,
            "import { Route as P } from './routes/posts.js'\nimport { Route as D } from './routes/docs.js.js'\n",
        )
        .unwrap();
        let js =
            RouteFiles::new(tree.clone()).with_add_extensions(AddExtensions::Ext(".js".into()));
        assert!(
            js.contains(&dir.join("src/routes/posts.tsx")),
            "posts.tsx is posts.js"
        );
        assert!(
            js.contains(&dir.join("src/routes/docs.js.tsx")),
            "docs.js.tsx is docs.js.js"
        );
        assert!(
            !js.contains(&dir.join("src/routes/docs.tsx")),
            "docs.tsx would be docs.js"
        );
        assert!(
            !js.contains(&dir.join("src/routes/posts")),
            "no extension to replace"
        );
        let strip = RouteFiles::new(tree.clone());
        assert!(
            !strip.contains(&dir.join("src/routes/posts.tsx")),
            "posts.tsx is posts"
        );
        std::fs::write(&tree, "import { Route as P } from './routes/posts.tsx'\n").unwrap();
        let keep = RouteFiles::new(tree.clone()).with_add_extensions(AddExtensions::Keep);
        assert!(keep.contains(&dir.join("src/routes/posts.tsx")));
        assert!(!keep.contains(&dir.join("src/routes/posts.ts")));
        assert!(
            !strip.contains(&dir.join("src/routes/posts.tsx")),
            "the name is no stem"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The config's `addExtensions` as the generator's schema reads it.
    #[test]
    fn the_configured_add_extensions_follow_the_generators_schema() {
        use oj_route_tree::AddExtensions;
        let with = |options: serde_json::Value| {
            configured_add_extensions(&oj_config::OjConfig {
                vite_start_router: Some(oj_config::StartRouterPaths {
                    routes_directory: "src/routes".into(),
                    generated_route_tree: "src/routeTree.gen.ts".into(),
                    options: options.as_object().cloned().unwrap_or_default(),
                }),
                ..Default::default()
            })
        };
        assert_eq!(
            configured_add_extensions(&oj_config::OjConfig::default()),
            AddExtensions::Strip
        );
        assert_eq!(with(serde_json::json!({})), AddExtensions::Strip);
        assert_eq!(
            with(serde_json::json!({ "addExtensions": null })),
            AddExtensions::Strip
        );
        assert_eq!(
            with(serde_json::json!({ "addExtensions": false })),
            AddExtensions::Strip
        );
        assert_eq!(
            with(serde_json::json!({ "addExtensions": true })),
            AddExtensions::Keep
        );
        assert_eq!(
            with(serde_json::json!({ "addExtensions": ".js" })),
            AddExtensions::Ext(".js".into())
        );
        assert_eq!(
            with(serde_json::json!({ "addExtensions": "jsx" })),
            AddExtensions::Ext(".jsx".into()),
            "the schema adds the dot"
        );
    }
}
