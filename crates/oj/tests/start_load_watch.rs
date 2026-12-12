// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

#[allow(dead_code)]
mod start_app;

use std::path::Path;
use std::time::{Duration, Instant};

use start_app::{app_from, App, Server, WAIT};

fn app(name: &str) -> Option<App> {
    app_from(
        name,
        &[
            (
                "package.json",
                r#"{"private":true,"type":"module","dependencies":{"@tanstack/react-start":"*","@tanstack/react-router":"*","react":"*","react-dom":"*"}}"#.into(),
            ),
            (
                "src/router.tsx",
                "import { createRouter } from '@tanstack/react-router'; import { Route } from './routes/__root'; export function getRouter() { return createRouter({ routeTree: Route }); }".into(),
            ),
            (
                "src/routes/__root.tsx",
                "import { createRootRoute } from '@tanstack/react-router'; export const Route = createRootRoute();".into(),
            ),
            ("src/client-entry.ts", "export {};".into()),
        ],
    )
}

fn write_app(root: &Path, watched: &Path, spec: &str, after_read: &str) {
    std::fs::write(
        root.join("vite.config.ts"),
        r#"import { defineConfig } from "vite";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import { readFile } from "node:fs/promises";
import { existsSync } from "node:fs";
const file = __WATCHED__;
let server;
export default defineConfig({
  plugins: [
    {
      name: "load-watch",
      resolveId(id) {
        if (id === "virtual:label" || id === "virtual:label.module.css" || id === "virtual:other") return "\0" + id;
      },
      configureServer(devServer) {
        server = devServer;
        server.watcher.on("change", (changed) => {
          if (changed === file) console.log("load-watch-changed");
        });
      },
      watchChange(changed) {
        if (changed === file) console.log("load-watch-hook");
      },
      async load(id) {
        if (!id.endsWith("?view") && id !== "\0virtual:label" && id !== "\0virtual:label.module.css") return null;
        this.addWatchFile(file);
        const label = await readFile(file, "utf8");
        __AFTER_READ__
        if (id.endsWith(".module.css")) return "." + label + " { color: red; }";
        return "export default " + JSON.stringify(label);
      },
    },
    tanstackStart({ server: { entry: "ssr-entry" }, client: { entry: "client-entry" } }),
  ],
});
"#
        .replace("__WATCHED__", &serde_json::to_string(watched).unwrap())
        .replace("__AFTER_READ__", after_read),
    )
    .unwrap();
    std::fs::write(
        root.join("src/ssr-entry.ts"),
        format!(
            "export default {{ async fetch(request) {{ if (new URL(request.url).pathname === '/') return new Response('ready'); const {{ default: label }} = await import({}); return new Response(typeof label === 'string' ? label : Object.keys(label).join(',')); }} }};",
            serde_json::to_string(spec).unwrap()
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("src/generated.ts"),
        "export default 'uncompiled';",
    )
    .unwrap();
    std::fs::write(watched, "first-load").unwrap();
}

fn refreshes(root: &Path, watched: &Path) {
    let server = Server::oj_dev(root);
    for value in ["first-load", "second-load", "third-load"] {
        std::fs::write(watched, value).unwrap();
        let deadline = Instant::now() + WAIT;
        loop {
            let (status, body) = server.request("GET", "/label", &[]);
            if status == 200 && body == value {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "load output stayed stale: {status} {body:?}, wanted {value:?}\n{}",
                server.output()
            );
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

#[test]
fn a_load_hook_watch_file_refreshes_the_server_module() {
    let Some(app) = app("load-watch") else {
        return;
    };
    let watched = app.0.join("src/label.txt");
    write_app(&app.0, &watched, "./generated.ts?view", "");
    refreshes(&app.0, &watched);
}

#[test]
fn a_relative_load_hook_watch_file_refreshes_the_server_module() {
    let Some(app) = app("relative-load-watch") else {
        return;
    };
    let watched = app.0.join("src/label.txt");
    write_app(&app.0, &watched, "./generated.ts?view", "");
    let config = app.0.join("vite.config.ts");
    let source = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        source.replace(
            "this.addWatchFile(file);",
            "this.addWatchFile('src/label.txt');",
        ),
    )
    .unwrap();
    refreshes(&app.0, &watched);
}

#[test]
fn a_virtual_load_hook_watch_file_refreshes_the_server_module() {
    let Some(app) = app("virtual-load-watch") else {
        return;
    };
    let watched = app.0.join("src/label.txt");
    write_app(&app.0, &watched, "virtual:label", "");
    refreshes(&app.0, &watched);
}

#[test]
fn a_virtual_stylesheet_keeps_its_css_module_exports_when_its_watch_file_changes() {
    let Some(app) = app("virtual-style-load-watch") else {
        return;
    };
    let watched = app.0.join("src/label.txt");
    write_app(&app.0, &watched, "virtual:label.module.css", "");
    refreshes(&app.0, &watched);
}

fn write_file_style_app(root: &Path, watched: &Path, inline: bool, after_read: &str) {
    let file = if inline {
        "generated.css"
    } else {
        "generated.module.css"
    };
    let suffix = if inline { "?inline" } else { "" };
    let plugin_id = format!("{file}{suffix}");
    write_app(root, watched, &format!("./{plugin_id}"), after_read);
    let config = root.join("vite.config.ts");
    let source = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        source
            .replace(
                "!id.endsWith(\"?view\")",
                &format!(
                    "!id.endsWith({})",
                    serde_json::to_string(&plugin_id).unwrap()
                ),
            )
            .replace(
                "if (id.endsWith(\".module.css\"))",
                "if (id.includes(\".css\"))",
            ),
    )
    .unwrap();
    std::fs::write(root.join("src").join(file), ".uncompiled { color: blue; }").unwrap();
}

#[test]
fn file_backed_stylesheets_refresh_when_a_load_watch_file_changes() {
    for inline in [false, true] {
        let Some(app) = app(if inline {
            "inline-style-load-watch"
        } else {
            "file-style-load-watch"
        }) else {
            return;
        };
        let watched = app.0.join("src/label.txt");
        write_file_style_app(&app.0, &watched, inline, "console.log('load-watch-call');");
        let server = Server::oj_dev(&app.0);
        let (status, body) = server.request("GET", "/label", &[]);
        assert!(
            status == 200 && body.contains("first-load"),
            "{status} {body}\n{}",
            server.output()
        );
        assert_eq!(
            server.output().matches("load-watch-call").count(),
            1,
            "{}",
            server.output()
        );
        for value in ["second-load", "third-load"] {
            std::fs::write(&watched, value).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let (status, body) = server.request("GET", "/label", &[]);
                if status == 200 && body.contains(value) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "stylesheet stayed stale: {status} {body:?}, wanted {value:?}\n{}",
                    server.output()
                );
                std::thread::sleep(Duration::from_millis(30));
            }
        }
    }
}

#[test]
fn an_unclaimed_stylesheet_load_runs_once_before_reading_the_file() {
    for inline in [false, true] {
        let Some(app) = app(if inline {
            "unclaimed-inline-style"
        } else {
            "unclaimed-file-style"
        }) else {
            return;
        };
        let watched = app.0.join("src/label.txt");
        write_file_style_app(
            &app.0,
            &watched,
            inline,
            "console.log('load-watch-call'); return null;",
        );
        let server = Server::oj_dev(&app.0);
        let (status, body) = server.request("GET", "/label", &[]);
        assert!(
            status == 200 && body.contains("uncompiled"),
            "{status} {body}\n{}",
            server.output()
        );
        assert_eq!(
            server.output().matches("load-watch-call").count(),
            1,
            "{}",
            server.output()
        );
    }
}

#[test]
fn a_load_hook_watch_file_outside_the_root_refreshes_the_server_module() {
    let Some(app) = app("external-load-watch") else {
        return;
    };
    let outside = tempfile::tempdir().unwrap();
    let watched = outside.path().canonicalize().unwrap().join("label.txt");
    write_app(&app.0, &watched, "./generated.ts?view", "");
    refreshes(&app.0, &watched);
}

fn change_during_load(external: bool, cached: bool, late: bool) {
    let name = if late && external {
        "late-external-racing-load-watch"
    } else if late {
        "late-racing-load-watch"
    } else if cached {
        "cached-external-racing-load-watch"
    } else if external {
        "external-racing-load-watch"
    } else {
        "racing-load-watch"
    };
    let Some(app) = app(name) else {
        return;
    };
    let outside = tempfile::tempdir().unwrap();
    let release = outside.path().join("release");
    let watched = if external {
        outside.path().canonicalize().unwrap().join("label.txt")
    } else {
        app.0.join("src/label.txt")
    };
    let after_read = format!(
        r#"if (label === "first-load") {{
          console.log("load-watch-read");
          while (!existsSync({})) await new Promise((resolve) => setTimeout(resolve, 10));
        }}"#,
        serde_json::to_string(&release).unwrap()
    );
    write_app(&app.0, &watched, "./generated.ts?view", &after_read);
    if cached {
        let config = app.0.join("vite.config.ts");
        let source = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            source
                .replace("let server;", "let server; let cached;")
                .replace(
                    "const label = await readFile(file, \"utf8\");",
                    "const label = cached ??= await readFile(file, \"utf8\");",
                )
                .replace(
                    "console.log(\"load-watch-hook\");",
                    "{ cached = undefined; console.log('load-watch-hook'); console.log('load-watch-cache-cleared'); }",
                ),
        )
        .unwrap();
    }
    if late {
        let config = app.0.join("vite.config.ts");
        let source = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            source.replace("this.addWatchFile(file);", "").replace(
                "if (id.endsWith(\".module.css\"))",
                "this.addWatchFile(file);\n        if (id.endsWith(\".module.css\"))",
            ),
        )
        .unwrap();
    }
    let server = Server::oj_dev(&app.0);
    std::thread::scope(|scope| {
        let request = scope.spawn(|| server.request("GET", "/label", &[]));
        let read = server.logs("load-watch-read");
        let from = server.output().len();
        std::fs::write(&watched, "second-load").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        if !external {
            while !server.output()[from..].contains("no rebundle") && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(30));
            }
        }
        let changed = (external && late)
            || server.logs(if cached {
                "load-watch-cache-cleared"
            } else {
                "load-watch-changed"
            });
        std::fs::write(&release, "go").unwrap();
        let (status, body) = request.join().unwrap();
        assert!(
            read && changed,
            "the load did not overlap an edit\n{}",
            server.output()
        );
        assert!(
            Instant::now() < deadline,
            "the watcher did not finish\n{}",
            server.output()
        );
        assert_eq!(
            (status, body.as_str()),
            (200, "first-load"),
            "{}",
            server.output()
        );
    });
    assert_eq!(
        server.request("GET", "/label", &[]),
        (200, "second-load".into())
    );
    if cached {
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            server.output().matches("load-watch-hook").count(),
            1,
            "{}",
            server.output()
        );
    }
}

#[test]
fn a_change_during_a_load_hook_does_not_cache_its_stale_result() {
    change_during_load(false, false, false);
}

#[test]
fn a_change_to_an_external_file_during_its_first_load_is_not_cached() {
    change_during_load(true, false, false);
}

#[test]
fn an_external_edit_during_first_load_clears_the_plugins_cached_output() {
    change_during_load(true, true, false);
}

#[test]
fn a_change_before_the_load_hook_declares_its_dependency_is_not_cached() {
    change_during_load(false, false, true);
    change_during_load(true, false, true);
}

#[test]
fn a_stable_load_with_a_watch_file_runs_once() {
    for relative in [false, true] {
        let Some(app) = app(if relative {
            "stable-relative-load-watch"
        } else {
            "stable-external-load-watch"
        }) else {
            return;
        };
        let outside = tempfile::tempdir().unwrap();
        let watched = if relative {
            app.0.join("src/label.txt")
        } else {
            outside.path().canonicalize().unwrap().join("label.txt")
        };
        write_app(
            &app.0,
            &watched,
            "virtual:label",
            "console.log('load-watch-call');",
        );
        if relative {
            let config = app.0.join("vite.config.ts");
            let source = std::fs::read_to_string(&config).unwrap();
            std::fs::write(
                &config,
                source.replace(
                    "this.addWatchFile(file);",
                    "this.addWatchFile('src/label.txt');",
                ),
            )
            .unwrap();
        }
        let server = Server::oj_dev(&app.0);
        for _ in 0..2 {
            assert_eq!(
                server.request("GET", "/label", &[]),
                (200, "first-load".into())
            );
        }
        assert_eq!(
            server.output().matches("load-watch-call").count(),
            1,
            "{}",
            server.output()
        );
    }
}

#[test]
fn a_load_hook_can_invalidate_an_unrelated_module() {
    for watches in [false, true] {
        let name = if watches {
            "invalidate-with-watch"
        } else {
            "invalidate-no-watch"
        };
        let Some(app) = app(name) else {
            return;
        };
        let watched = app.0.join("src/label.txt");
        write_app(
            &app.0,
            &watched,
            "virtual:label",
            r#"
        const calls = globalThis.loadWatchCalls = (globalThis.loadWatchCalls ?? 0) + 1;
        if (calls > 4) throw new Error("load repeated after unrelated invalidation");
        console.log("load-watch-call");
        server.moduleGraph.invalidateModule(await server.moduleGraph.ensureEntryFromUrl("virtual:other"));
        await new Promise((resolve) => setTimeout(resolve, 20));
        "#,
        );
        if !watches {
            let config = app.0.join("vite.config.ts");
            let source = std::fs::read_to_string(&config).unwrap();
            std::fs::write(&config, source.replace("this.addWatchFile(file);", "")).unwrap();
        }
        let server = Server::oj_dev(&app.0);
        assert_eq!(
            server.request("GET", "/label", &[]),
            (200, "first-load".into()),
            "{}",
            server.output()
        );
        assert_eq!(
            server.output().matches("load-watch-call").count(),
            1,
            "{}",
            server.output()
        );
    }
}

#[test]
fn a_load_hook_error_is_not_swallowed() {
    for spec in [
        "virtual:label",
        "./generated.ts?view",
        "./generated.svg?react",
    ] {
        let Some(app) = app("load-watch-error") else {
            return;
        };
        let outside = tempfile::tempdir().unwrap();
        let watched = outside.path().canonicalize().unwrap().join("label.txt");
        write_app(
            &app.0,
            &watched,
            spec,
            r#"
        console.log("load-watch-call");
        throw new Error("load-watch-failed");
        "#,
        );
        if spec.ends_with("?react") {
            let config = app.0.join("vite.config.ts");
            let source = std::fs::read_to_string(&config).unwrap();
            std::fs::write(
                &config,
                source.replace("!id.endsWith(\"?view\")", "!id.endsWith(\"?react\")"),
            )
            .unwrap();
            std::fs::write(app.0.join("src/generated.svg"), "<svg></svg>").unwrap();
        }
        let server = Server::oj_dev(&app.0);
        let (status, body) = server.request("GET", "/label", &[]);
        assert_eq!(status, 500, "{body}\n{}", server.output());
        assert!(
            body.contains("load-watch-failed"),
            "{body}\n{}",
            server.output()
        );
        assert_eq!(
            server.output().matches("load-watch-call").count(),
            1,
            "{}",
            server.output()
        );
    }
}

/// `GET /label` until it answers `want`, or the deadline.
fn serves(server: &Server, want: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        let (status, body) = server.request("GET", "/label", &[]);
        if status == 200 && body == want {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "load output stayed stale: {status} {body:?}, wanted {want:?}\n{}",
            server.output()
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

// A generator writes its output during the load and declares it. Vite sees
// that write through the watcher once the load is done (`_addedImports` puts
// the file in the graph, chokidar's event invalidates the importer), so the
// importer is re-imported once and a generator that writes once is stable
// from there. The load-time check must read the write the same way: one
// reload at most, never one per request.
#[test]
fn a_load_hook_that_generates_its_watch_file_settles_after_one_reload() {
    let Some(app) = app("generated-load-watch") else {
        return;
    };
    let watched = app.0.join("src/generated.txt");
    write_app(
        &app.0,
        &watched,
        "virtual:label",
        "console.log('load-watch-call');",
    );
    std::fs::remove_file(&watched).unwrap();
    let config = app.0.join("vite.config.ts");
    let source = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        source
            .replace(
                "import { existsSync } from \"node:fs\";",
                "import { existsSync, writeFileSync } from \"node:fs\";",
            )
            .replace(
                "this.addWatchFile(file);",
                "if (!existsSync(file)) writeFileSync(file, \"generated-once\");\n        this.addWatchFile(file);",
            ),
    )
    .unwrap();
    let server = Server::oj_dev(&app.0);
    assert_eq!(
        server.request("GET", "/label", &[]),
        (200, "generated-once".into()),
        "{}",
        server.output()
    );
    // The watcher's own event for the write, if it is still to come.
    let _ = server.logs("no rebundle");
    assert_eq!(
        server.request("GET", "/label", &[]),
        (200, "generated-once".into()),
        "{}",
        server.output()
    );
    let settled = server.output().matches("load-watch-call").count();
    assert!(
        settled <= 2,
        "the generator ran {settled} times for two requests\n{}",
        server.output()
    );
    for _ in 0..3 {
        assert_eq!(
            server.request("GET", "/label", &[]),
            (200, "generated-once".into()),
            "{}",
            server.output()
        );
    }
    assert_eq!(
        server.output().matches("load-watch-call").count(),
        settled,
        "a request after the generator settled ran it again\n{}",
        server.output()
    );
}

// One watch file, two importers (a virtual module and a `?view` module, as
// Vite's graph keeps `importers` per file): an edit refreshes both.
#[test]
fn a_watch_file_shared_by_two_modules_refreshes_both() {
    let Some(app) = app("shared-load-watch") else {
        return;
    };
    let watched = app.0.join("src/label.txt");
    write_app(&app.0, &watched, "virtual:label", "");
    std::fs::write(
        app.0.join("src/ssr-entry.ts"),
        "export default { async fetch(request) { if (new URL(request.url).pathname === '/') return new Response('ready'); const [{ default: a }, { default: b }] = await Promise.all([import('virtual:label'), import('./generated.ts?view')]); return new Response(a + '|' + b); } };",
    )
    .unwrap();
    let server = Server::oj_dev(&app.0);
    for value in ["first-load", "second-load", "third-load"] {
        std::fs::write(&watched, value).unwrap();
        serves(&server, &format!("{value}|{value}"));
    }
}

// A watch file that disappears is a change (Vite's `unlink` invalidates the
// importer): the next load runs and fails as the plugin fails, and the file's
// return is a change again, inside and outside the root.
#[test]
fn a_deleted_watch_file_invalidates_its_importer_and_its_return_refreshes() {
    for external in [false, true] {
        let Some(app) = app(if external {
            "deleted-external-load-watch"
        } else {
            "deleted-load-watch"
        }) else {
            return;
        };
        let outside = tempfile::tempdir().unwrap();
        let watched = if external {
            outside.path().canonicalize().unwrap().join("label.txt")
        } else {
            app.0.join("src/label.txt")
        };
        write_app(
            &app.0,
            &watched,
            "virtual:label",
            "console.log('load-watch-call');",
        );
        let server = Server::oj_dev(&app.0);
        serves(&server, "first-load");
        std::fs::remove_file(&watched).unwrap();
        let deadline = Instant::now() + WAIT;
        loop {
            let (status, body) = server.request("GET", "/label", &[]);
            if status == 500 {
                assert!(body.contains("ENOENT"), "{body}\n{}", server.output());
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the deleted watch file's importer stayed current: {status} {body:?}\n{}",
                server.output()
            );
            std::thread::sleep(Duration::from_millis(30));
        }
        std::fs::write(&watched, "second-load").unwrap();
        serves(&server, "second-load");
        // The load that found no file threw at its read, before its log line.
        assert_eq!(
            server.output().matches("load-watch-call").count(),
            2,
            "the load ran other than once per state of the file\n{}",
            server.output()
        );
    }
}

// A relative watch path resolves against the root, which the plugin's `this`
// knows, not the process's cwd (Vite's `ensureWatchedFile` resolves it against
// the cwd; the root is the contract here, and `oj dev <root>` from elsewhere
// is where the two part).
#[test]
fn a_relative_watch_file_resolves_against_the_root_when_the_cwd_differs() {
    let Some(app) = app("cwd-relative-load-watch") else {
        return;
    };
    let watched = app.0.join("src/label.txt");
    write_app(&app.0, &watched, "virtual:label", "");
    let config = app.0.join("vite.config.ts");
    let source = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        source.replace(
            "this.addWatchFile(file);",
            "this.addWatchFile('src/label.txt');",
        ),
    )
    .unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = Server::oj_dev_in(cwd.path(), &[app.0.to_str().unwrap()]);
    for value in ["first-load", "second-load", "third-load"] {
        std::fs::write(&watched, value).unwrap();
        serves(&server, value);
    }
}

/// Whether the server's output shows `times` runs that reloaded the page
/// within `within`.
fn reloaded(server: &Server, times: usize, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while server.output().matches(", reloading").count() < times {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

// A watch file whose mtime stays ahead of the clock (a stamp a generator
// set, a file system's clock ahead of the server's): the first load finds it
// written in its own span and drops the importer once; the next load knows
// the mtime, and no request after it runs the load again. Each request used
// to, and the stale instances the loads left respawned the engine.
#[test]
fn a_watch_file_with_an_mtime_ahead_of_the_clock_loads_once() {
    let Some(app) = app("future-mtime-load-watch") else {
        return;
    };
    let watched = app.0.join("src/label.txt");
    write_app(
        &app.0,
        &watched,
        "virtual:label",
        "console.log('load-watch-call');",
    );
    let ahead = std::time::SystemTime::now() + Duration::from_secs(120);
    std::fs::File::open(&watched)
        .unwrap()
        .set_modified(ahead)
        .unwrap();
    let server = Server::oj_dev(&app.0);
    serves(&server, "first-load");
    for _ in 0..4 {
        assert_eq!(
            server.request("GET", "/label", &[]),
            (200, "first-load".into()),
            "{}",
            server.output()
        );
    }
    let loads = server.output().matches("load-watch-call").count();
    assert!(
        loads <= 2,
        "the load ran {loads} times for five requests\n{}",
        server.output()
    );
    assert!(
        !server.output().contains("engine respawned"),
        "{}",
        server.output()
    );
    // An edit brings the mtime back to the clock: a change like any other.
    std::fs::write(&watched, "second-load").unwrap();
    serves(&server, "second-load");
}

// An edit of the watch file while the load that declares it runs: the
// watcher's batch comes before the file is recorded as the module's and
// bumps nothing, so no run reloads the page; the load, finding the file
// changed under it, sends the reload the batch owed through the watcher,
// and the page reloads to the edit.
#[test]
fn an_edit_during_the_load_reloads_the_page_after_the_load() {
    let Some(app) = app("overlapped-load-watch") else {
        return;
    };
    let watched = app.0.join("src/label.txt");
    write_app(
        &app.0,
        &watched,
        "virtual:label",
        "await new Promise((r) => setTimeout(r, 1500));",
    );
    let server = Server::oj_dev(&app.0);
    serves(&server, "first-load");
    std::fs::write(&watched, "second-load").unwrap();
    assert!(
        reloaded(&server, 1, WAIT),
        "the edit's batch reloaded nothing\n{}",
        server.output()
    );
    // The next load reads the file, then waits: the edit lands meanwhile.
    let editor = {
        let watched = watched.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            std::fs::write(&watched, "third-load").unwrap();
        })
    };
    let (status, body) = server.request("GET", "/label", &[]);
    editor.join().unwrap();
    assert_eq!(status, 200, "{body}\n{}", server.output());
    assert!(
        reloaded(&server, 2, Duration::from_secs(20)),
        "no reload for the edit during the load\n{}",
        server.output()
    );
    serves(&server, "third-load");
}
