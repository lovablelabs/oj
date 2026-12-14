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
/// wrote, again whenever the tree changes.
#[derive(Debug)]
pub(crate) struct RouteFiles {
    tree: PathBuf,
    /// The tree's imports (extensionless), by its modification time.
    files: std::sync::Mutex<Option<(std::time::SystemTime, HashSet<PathBuf>)>>,
}

impl RouteFiles {
    pub fn new(tree: PathBuf) -> Self {
        Self {
            tree,
            files: std::sync::Mutex::new(None),
        }
    }

    /// Whether `file` is a route the generator knows: one the tree imports.
    pub fn contains(&self, file: &Path) -> bool {
        let Ok(modified) = std::fs::metadata(&self.tree).and_then(|m| m.modified()) else {
            return false;
        };
        let mut cache = self.files.lock().unwrap();
        if cache.as_ref().map(|(at, _)| *at) != Some(modified) {
            let text = std::fs::read_to_string(&self.tree).unwrap_or_default();
            *cache = Some((modified, route_tree_imports(&self.tree, &text)));
        }
        let stem = file.with_extension("");
        cache
            .as_ref()
            .is_some_and(|(_, files)| files.contains(&stem))
    }
}

/// The files a generated route tree imports (`import { Route as X } from
/// "./routes/x"`, or from `/app/src/routes/x` under
/// `importRoutesUsingAbsolutePaths`), extensionless and absolute, with no
/// `..` or `.` left in them (a tree outside the routes directory imports
/// `./../routes/x`; the bundler's ids carry none), so a route file's id
/// matches. A package import is no route.
fn route_tree_imports(tree: &Path, text: &str) -> HashSet<PathBuf> {
    let dir = tree.parent().unwrap_or(tree);
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if !line.starts_with("import ") {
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
            let path = normalize(&path);
            // An import naming its extension (`./routes/x.tsx`).
            let stem = match path.extension().and_then(|e| e.to_str()) {
                Some("ts" | "tsx" | "js" | "jsx" | "mjs") => path.with_extension(""),
                _ => path,
            };
            Some(stem)
        })
        .collect()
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

/// The code splitter options the config sets that oj's splitter does not
/// honor: a `splitBehavior` function (recorded as the word "function") and
/// `compilerPlugins`, which router-plugin runs over each split file. Start
/// sets `deleteNodes` and `addHmr` itself, so the app's never apply.
pub(crate) fn unsupported_splitter_options(config: &oj_config::OjConfig) -> Vec<&'static str> {
    let Some(options) = config
        .vite_start_router
        .as_ref()
        .and_then(|r| r.options.get("codeSplittingOptions"))
        .and_then(|o| o.as_object())
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if options.get("splitBehavior").is_some_and(|v| !v.is_null()) {
        out.push("splitBehavior");
    }
    if options
        .get("compilerPlugins")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty())
    {
        out.push("compilerPlugins");
    }
    out
}

/// Says so once, on stderr, for each of [`unsupported_splitter_options`]:
/// the routes are split by `defaultBehavior` alone, not silently.
pub(crate) fn warn_unsupported_splitter_options(config: &oj_config::OjConfig) {
    for option in unsupported_splitter_options(config) {
        eprintln!(
            "oj: codeSplittingOptions.{option} is not applied: oj's route code splitter splits by defaultBehavior alone"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A `splitBehavior` function (recorded as "function") and a non-empty
    // `compilerPlugins` list are named as not applied; `defaultBehavior`,
    // Start's own `deleteNodes` and `addHmr`, and an empty list are not.
    #[test]
    fn the_splitter_options_oj_does_not_honor_are_named() {
        let with = |options: serde_json::Value| oj_config::OjConfig {
            vite_start_router: Some(oj_config::StartRouterPaths {
                routes_directory: "src/routes".into(),
                generated_route_tree: "src/routeTree.gen.ts".into(),
                options: options.as_object().cloned().unwrap_or_default(),
            }),
            ..Default::default()
        };
        assert!(unsupported_splitter_options(&oj_config::OjConfig::default()).is_empty());
        assert!(unsupported_splitter_options(&with(serde_json::json!({
            "codeSplittingOptions": {
                "defaultBehavior": [["component"]],
                "deleteNodes": ["ssr"],
                "addHmr": true,
                "compilerPlugins": []
            }
        })))
        .is_empty());
        assert_eq!(
            unsupported_splitter_options(&with(serde_json::json!({
                "codeSplittingOptions": {
                    "splitBehavior": "function",
                    "compilerPlugins": [{ "name": "mine" }]
                }
            }))),
            ["splitBehavior", "compilerPlugins"]
        );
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
            "import type { getRouter } from './router.tsx'",
            // importRoutesUsingAbsolutePaths, and a tree outside the routes
            // directory (`./../`): what the bundler ids are, nothing more.
            "import { Route as AbsRouteImport } from '/app/src/routes/abs'",
            "import { Route as UpRouteImport } from './../src/routes/up'",
            "import { Route as DotRouteImport } from '././routes/./dot'",
            "import { createStart } from \"@tanstack/react-start\";",
            "const x = 1",
        ]
        .join("\n");
        let files = route_tree_imports(tree, &text);
        for want in [
            "/app/src/routes/__root",
            "/app/src/routes/api/public/hook",
            "/app/src/routes/[.]well-known.consent",
            "/app/src/router",
            "/app/src/routes/abs",
            "/app/src/routes/up",
            "/app/src/routes/dot",
        ] {
            assert!(files.contains(Path::new(want)), "{want}: {files:?}");
        }
        assert_eq!(files.len(), 7, "{files:?}");
    }

    // A route file is one the tree on disk imports, re-read when the tree
    // changes.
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
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            &tree,
            "import { Route as A } from './routes/a'\nimport { Route as B } from './routes/b'\n",
        )
        .unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(1);
        std::fs::File::open(&tree)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert!(
            files.contains(&dir.join("src/routes/b.tsx")),
            "the rewritten tree"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
