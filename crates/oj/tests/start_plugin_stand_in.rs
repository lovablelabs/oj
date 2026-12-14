// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A Start dev server's plugin host loads Start's plugins by name, not the
//! package: with the config package fixture (e2e/fixtures/start-config-package,
//! read in Rust, its import protection checked by oj) and a host to run (the
//! app depends on a devtools client package, whose modules the config's
//! devtools plugins transform; without one the server boots with no host at
//! all, see start_without_host), the host stands in for
//! `@tanstack/react-start/plugin/vite`, still lists Start's plugins by name
//! (its compile phases and its environment containers go by them), and the
//! app serves, renders and splits its routes as before. A config the
//! extractor evaluated on the host's prewarmed engine, with the real
//! package, gets the same hookless list: the host takes that run over, the
//! package's instances swapped for the stand-in's shape. The config a
//! hosted plugin reads is compared with Vite's own resolve over the three
//! Start fixtures (start-config-package, start-app, start-stylex-app).
//! Skips without a fixture's install unless `OJ_REQUIRE_FIXTURES` is set.

#[allow(dead_code)]
mod start_app;

use start_app::{app, config_package_app, Server};

#[test]
fn the_host_stands_in_for_the_start_plugin_package_and_the_app_serves() {
    let Some(root) = config_package_app("stand-in") else {
        return;
    };
    // The devtools client package among the dependencies keeps the host
    // (the package need not be installed: nothing imports it).
    let package = root.join("package.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&package).unwrap()).unwrap();
    manifest["dependencies"]["@tanstack/react-devtools"] = "0.9.0".into();
    std::fs::write(&package, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    let server = Server::oj_dev_with(&root, &[("DEBUG", "oj:boot")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    assert!(html.contains("fixture-home"), "the page rendered:\n{html}");
    let output = server.output();
    assert!(
        output.contains("plugin host stands in for the Start plugin package"),
        "the boot said so:\n{output}"
    );
    // The host's plugin list is the package's by name: the compiler of the
    // client environment, the router generator, the dev server plugin.
    for name in [
        "tanstack-start-core::server-fn:client[pre]",
        "tanstack:router-generator[pre]",
        "tanstack-start-core:dev-server[-]",
        "@tanstack/devtools:config[pre]",
    ] {
        assert!(output.contains(name), "{name} listed:\n{output}");
    }
    // The client's script and a route are served from oj's own pipeline.
    let script = html
        .split("<script type=\"module\" src=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("a module script on the page:\n{html}"));
    let (status, _) = server.request("GET", script, &[]);
    assert_eq!(status, 200, "{script}\n{}", server.output());
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// The host's line listing its plugins by name and enforce.
fn active_plugins_line(output: &str) -> String {
    output
        .lines()
        .find(|line| line.contains("plugin(s) active for serve:"))
        .unwrap_or_else(|| panic!("the host listed its plugins:\n{output}"))
        .to_string()
}

/// The response's content type, lower-cased.
fn content_type(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .find(|(name, _)| name == "content-type")
        .map(|(_, value)| value.to_ascii_lowercase())
        .unwrap_or_default()
}

/// A config outside the Rust reader's shape goes to the extractor, which
/// evaluates it on the host's prewarmed engine with Start's real plugins
/// (the stand-in replaces a module as the realm first loads it, never one
/// it holds). The host stands in all the same: it takes that run over, as
/// Vite's one resolveConfig serves its whole server, with the package's
/// instances in it swapped for the stand-in's hookless shape, so the first
/// boot runs none of Start's hooks, exactly as the next boot on the cached
/// config does not: the same plugin list, and Start's dev-server plugin's
/// styles middleware (its configureServer, which answers
/// `/@tanstack-start/styles.css` with CSS) answers on neither. The config's
/// own work happens once per boot, as under Vite: the file evaluated once,
/// each plugin factory called once, `config`, `configEnvironment` and
/// `configResolved` run once each (a spy plugin counts).
///
/// The extraction read the config's values with the configResolved hooks
/// hidden; the host runs them and reads the values again, so what they
/// change reaches the values on the first boot and the cached one: a
/// plugin's configResolved adds a define, and the render has it.
#[test]
fn the_first_boot_over_an_extracted_config_stands_in_as_the_cached_one_does() {
    let Some(root) = config_package_app("stand-in-extracted") else {
        return;
    };
    let package = root.join("package.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&package).unwrap()).unwrap();
    manifest["dependencies"]["@tanstack/react-devtools"] = "0.9.0".into();
    std::fs::write(&package, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    // `nitro: false` is the package's own option, one the reader declines.
    let config = root.join("vite.config.ts");
    let text = std::fs::read_to_string(&config).unwrap();
    let spy_log = root.join("spy.log");
    let spy = format!(
        r#"import fs from "node:fs";
const spyLog = (line: string) => fs.appendFileSync({spy_log:?}, line + "\n");
spyLog("file");
const spy = () => {{
  spyLog("factory");
  return {{
    name: "spy",
    config() {{ spyLog("config"); }},
    configEnvironment(name: string) {{ spyLog(`configEnvironment ${{name}}`); }},
    configResolved() {{ spyLog("configResolved"); }},
  }};
}};
"#
    );
    let outside = text.replace(
        "export default defineConfig({",
        "export default defineConfig({\n  nitro: false,\n  vite: {\n    plugins: [\n      spy(),\n      {\n        name: \"test:config-resolved\",\n        configResolved(config) {\n          config.define.__OJ_FROM_CONFIG_RESOLVED__ = JSON.stringify(\"from configResolved\");\n          config.optimizeDeps.exclude.push(\"test-excluded-dep\");\n        },\n      },\n    ],\n  },",
    );
    assert_ne!(outside, text);
    std::fs::write(&config, format!("{spy}{outside}")).unwrap();
    let index = root.join("src/routes/index.tsx");
    let text = std::fs::read_to_string(&index).unwrap();
    let defined = text.replace(
        "start config package fixture</main>",
        "start config package fixture <span id=\"from-config-resolved\">{typeof __OJ_FROM_CONFIG_RESOLVED__ === \"string\" ? __OJ_FROM_CONFIG_RESOLVED__ : \"unset\"}</span></main>",
    );
    assert_ne!(defined, text);
    std::fs::write(
        &index,
        format!("declare const __OJ_FROM_CONFIG_RESOLVED__: string;\n{defined}"),
    )
    .unwrap();
    let mut listed = Vec::new();
    // One port for both boots: the cached extraction is keyed by it.
    let port = start_app::free_port();
    for (boot, extraction) in [
        ("the first boot", "vite-extract cache miss (engine ran)"),
        ("the cached boot", "vite-extract cache hit"),
    ] {
        let _ = std::fs::remove_file(&spy_log);
        let server = Server::oj_dev_port(&root, port, &[], &[("DEBUG", "oj:boot")]);
        let (status, html) = server.request("GET", "/", &[]);
        assert_eq!(status, 200, "{boot}: {html}\n{}", server.output());
        assert!(
            html.contains("fixture-home"),
            "{boot}: the page rendered:\n{html}"
        );
        assert!(
            html.contains("from configResolved"),
            "{boot}: the define a configResolved hook added did not reach the render:\n{html}"
        );
        let output = server.output();
        assert!(
            output.contains(extraction),
            "{boot}: {extraction}:\n{output}"
        );
        assert!(
            output.contains("plugin host stands in for the Start plugin package"),
            "{boot}: the boot said so:\n{output}"
        );
        let (_, headers, _) = server.fetch("GET", "/@tanstack-start/styles.css?routes=", &[]);
        let content_type = content_type(&headers);
        assert!(
            !content_type.starts_with("text/css"),
            "{boot}: Start's styles middleware answered ({content_type}): a hook of the \
             package ran\n{output}"
        );
        // And since nothing answers it, the render does not link it.
        assert!(
            !html.contains("@tanstack-start/styles.css"),
            "{boot}: the page links Start's dev styles, which the stand-in does not \
             serve:\n{html}"
        );
        listed.push(active_plugins_line(&output));
        drop(server);
        // The config's work once, as Vite's one resolveConfig does it: on the
        // first boot the extraction's run, taken over; on the cached boot
        // the host's own resolve.
        let mut counts = std::collections::BTreeMap::new();
        for line in std::fs::read_to_string(&spy_log)
            .unwrap_or_default()
            .lines()
        {
            *counts.entry(line.to_string()).or_insert(0) += 1;
        }
        assert_eq!(
            counts,
            [
                ("file", 1),
                ("factory", 1),
                ("config", 1),
                ("configEnvironment client", 1),
                ("configEnvironment ssr", 1),
                ("configResolved", 1),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
            "{boot}: the spy's counts\n{output}"
        );
        // The hook's in-place push reached the stored values around what the
        // Start plugin package put in the list.
        let exclude = stored_optimize_deps_exclude(&root);
        assert!(
            exclude.iter().any(|e| e == "test-excluded-dep"),
            "{boot}: the hook's push reached the stored values: {exclude:?}"
        );
        assert!(
            exclude.iter().any(|e| e == "@tanstack/react-start"),
            "{boot}: the Start plugin package's own exclude stayed beside the hook's push: {exclude:?}"
        );
    }
    assert_eq!(listed[0], listed[1], "the same plugins on both boots");
    let _ = std::fs::remove_dir_all(&root);
}

/// `optimizeDeps.exclude` of the extraction the store holds for the app
/// (its newest entry: a hash line, then the extraction's JSON, whose
/// `output` is the values' JSON text).
fn stored_optimize_deps_exclude(root: &std::path::Path) -> Vec<String> {
    let dir = root.join(".oj-cache/v1/config-extract");
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .collect();
    entries.sort_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
    let newest = entries.last().expect("a stored extraction").path();
    let text = std::fs::read_to_string(&newest).unwrap();
    let json = &text[text.find('{').expect("the extraction's JSON")..];
    let entry: serde_json::Value = serde_json::from_str(json).unwrap();
    let output = entry["output"].as_str().expect("the values' JSON text");
    let values: serde_json::Value = serde_json::from_str(output).unwrap();
    values["optimizeDeps"]["exclude"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// The fixture app's `tanstackStart(...)` call, as its config writes it.
const FIXTURE_START: &str = r#"tanstackStart({ server: { entry: "ssr-entry" } }),"#;

/// The line the host prints when it leaves the package's plugins to run.
const PACKAGE_RUNS: &str = "the Start plugin package's plugins run";

/// Whether the host's run of Start's dev-server plugin answered: its styles
/// middleware (configureServer) serves `/@tanstack-start/styles.css` as CSS,
/// and no hook of the stand-in does.
fn start_styles_answer(server: &Server) -> bool {
    let (_, headers, _) = server.fetch("GET", "/@tanstack-start/styles.css?routes=", &[]);
    content_type(&headers).starts_with("text/css")
}

/// The Start fixture app (e2e/fixtures/start-app, whose config the reader
/// declines, so the host takes the extraction's run over on the first boot
/// and resolves the config itself on a cached one) with `plugin` in its
/// plugin list, declared ahead of the config's `export default`, and
/// `start` in place of the fixture's `tanstackStart(..)` entry.
fn fixture_app_with(name: &str, plugin: &str, start: &str) -> Option<start_app::App> {
    let app = app(name)?;
    let config = app.0.join("vite.config.ts");
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains(FIXTURE_START), "{text}");
    let edited = text.replace(FIXTURE_START, start).replace(
        "export default defineConfig({",
        &format!("{plugin}\nexport default defineConfig({{"),
    );
    std::fs::write(&config, edited).unwrap();
    Some(app)
}

/// Start's `tanstack-start-core:load-env` plugin puts every variable of the
/// mode's `.env` files in `process.env` from its configResolved, whatever
/// the variable's prefix, and a plugin of the app reads a token or a key
/// there in its later hooks. The stand-in keeps that one hook, so a hosted
/// plugin's transform sees the fixture's `UNPREFIXED_SECRET` (its
/// `.env.development`, a variable no `envPrefix` admits to
/// `import.meta.env`) on the first boot, whose run the host takes over with
/// the package's instances swapped for the stand-in's, and on the cached
/// boot, whose fresh engine loads the stand-in module itself.
#[test]
fn hosted_plugins_read_the_apps_env_values_on_the_first_and_the_cached_boot() {
    const PLUGIN: &str = r#"
function secretProbePlugin(): Plugin {
  return {
    name: "fixture-secret-probe",
    transform(code, id) {
      if (!id.replace(/\\/g, "/").endsWith("/src/lib/secret-probe.js")) return;
      return code.replace('"__OJ_SECRET_PROBE__"', JSON.stringify(process.env.UNPREFIXED_SECRET ?? "unset"));
    },
  };
}
"#;
    let Some(app) = fixture_app_with(
        "stand-in-env",
        PLUGIN,
        &format!("secretProbePlugin(),\n    {FIXTURE_START}"),
    ) else {
        return;
    };
    let root = &app.0;
    let env = std::fs::read_to_string(root.join(".env.development")).unwrap();
    assert!(
        env.lines().any(|l| l == "UNPREFIXED_SECRET=must-not-leak"),
        "the fixture's .env.development:\n{env}"
    );
    std::fs::write(
        root.join("src/lib/secret-probe.js"),
        "export const secretProbe = \"__OJ_SECRET_PROBE__\";\n",
    )
    .unwrap();
    let index = root.join("src/routes/index.tsx");
    let text = std::fs::read_to_string(&index).unwrap();
    let probe_line = r#"      <p data-testid="js-env" suppressHydrationWarning>{envProbe}</p>"#;
    assert!(text.contains(probe_line), "{text}");
    let edited = text
        .replace(
            probe_line,
            &format!(
                "{probe_line}\n      <p data-testid=\"secret-probe\">{{secretProbe}}</p>"
            ),
        )
        .replace(
            "import { envProbe } from \"../lib/env-probe.js\";",
            "import { envProbe } from \"../lib/env-probe.js\";\nimport { secretProbe } from \"../lib/secret-probe.js\";",
        );
    assert_ne!(edited, text);
    std::fs::write(&index, edited).unwrap();
    let port = start_app::free_port();
    for (boot, extraction) in [
        ("the first boot", "vite-extract cache miss (engine ran)"),
        ("the cached boot", "vite-extract cache hit"),
    ] {
        let server = Server::oj_dev_port(root, port, &[], &[("DEBUG", "oj:boot")]);
        let (status, html) = server.request("GET", "/", &[]);
        assert_eq!(status, 200, "{boot}: {html}\n{}", server.output());
        let output = server.output();
        assert!(
            output.contains(extraction),
            "{boot}: {extraction}:\n{output}"
        );
        assert!(
            output.contains("plugin host stands in for the Start plugin package"),
            "{boot}: the boot said so:\n{output}"
        );
        assert!(
            !output.contains(PACKAGE_RUNS),
            "{boot}: the host left the package's plugins to run:\n{output}"
        );
        assert!(
            html.contains("data-testid=\"secret-probe\">must-not-leak<"),
            "{boot}: the hosted plugin's transform did not read the .env value from \
             process.env:\n{html}\n{output}"
        );
        // The module served to the browser carries the value too.
        let (status, module) = server.request("GET", "/src/lib/secret-probe.js", &[]);
        assert_eq!(status, 200, "{boot}: {module}");
        assert!(
            module.contains("must-not-leak"),
            "{boot}: the served module:\n{module}"
        );
        assert!(
            !start_styles_answer(&server),
            "{boot}: Start's styles middleware answered: a hook of the package ran\n{output}"
        );
        drop(server);
    }
}

/// A config that spreads the package's plugins into its own list
/// (`plugins: [...tanstackStart(), react()]`) puts the framework's config
/// plugin and the plugin core's array beside each other as entries of
/// `plugins`. The host finds the package's instances where they sit and
/// stands in all the same: the boot says so, the host lists Start's plugins
/// by name, and no hook of the package runs (its dev-server plugin's styles
/// middleware answers nothing), as for a config holding the array whole.
#[test]
fn the_host_stands_in_for_a_start_plugin_package_spread_into_the_plugins_list() {
    let Some(app) = fixture_app_with(
        "stand-in-spread",
        "",
        r#"...tanstackStart({ server: { entry: "ssr-entry" } }),"#,
    ) else {
        return;
    };
    let server = Server::oj_dev_with(&app.0, &[("DEBUG", "oj:boot")]);
    let (status, html) = server.request("GET", "/", &[]);
    assert_eq!(status, 200, "{html}\n{}", server.output());
    assert!(
        html.contains("fixture-heading"),
        "the page rendered:\n{html}"
    );
    let output = server.output();
    assert!(
        output.contains("vite-extract cache miss (engine ran)"),
        "the first boot took the extraction's run over:\n{output}"
    );
    assert!(
        output.contains("plugin host stands in for the Start plugin package"),
        "the boot said so:\n{output}"
    );
    assert!(
        !output.contains(PACKAGE_RUNS),
        "the host left the package's plugins to run:\n{output}"
    );
    // The config container's list, which holds the package's plugins whole
    // (an environment container leaves them out by name).
    let listed = output
        .lines()
        .find(|l| {
            l.contains("plugin(s) active for serve:") && l.contains("tanstack-start-core:config")
        })
        .unwrap_or_else(|| panic!("the host listed its plugins:\n{output}"));
    for name in [
        "tanstack-react-start:config[-]",
        "tanstack-start-core::server-fn:client[pre]",
        "tanstack-start-core:dev-server[-]",
        "fixture-build-info[-]",
    ] {
        assert!(listed.contains(name), "{name} listed: {listed}");
    }
    assert!(
        !start_styles_answer(&server),
        "Start's styles middleware answered: a hook of the package ran\n{output}"
    );
    assert!(
        !html.contains("@tanstack-start/styles.css"),
        "the page links Start's dev styles, which the stand-in does not serve:\n{html}"
    );
}

/// A plugin that writes what it reads of the resolved config in its
/// configResolved: the values Start's config plugins shape (the app type,
/// the two environments' entries, output directories, dependency lists,
/// conditions and defines, the server libraries bundled, the entry aliases,
/// the builder) and Vite's around them (the base, the public and output
/// directories, the app's own defines and env), keys sorted and the aliases
/// in the order of their text (an alias finds by its text, not its place),
/// to `__OUT__`. Not the plugin list (Vite's own plugins are in its resolve,
/// oj's in the host's) and not the server options (the port is each boot's;
/// Start's config hooks touch none of them, `server.fs.allow` included).
/// Each environment's build input is read under `rolldownOptions` and
/// `rollupOptions` both: the stand-in answers `rolldownOptions` alone, the
/// package's 1.171.34 to 1.171.50 both (the same object; 1.171.55 one), and
/// Vite 8 resolves either to both.
const CONFIG_VIEW_PLUGIN: &str = r#"
import fs from "node:fs";
const sorted = (v) =>
  Array.isArray(v)
    ? v.map(sorted)
    : v && typeof v === "object" && !(v instanceof RegExp)
      ? Object.fromEntries(Object.keys(v).sort().map((k) => [k, sorted(v[k])]))
      : v instanceof RegExp
        ? String(v)
        : v;
const configView = () => ({
  name: "fixture-config-view",
  configResolved(config) {
    const environment = (e) => ({
      consumer: e.consumer,
      resolve: {
        dedupe: e.resolve?.dedupe,
        noExternal: e.resolve?.noExternal,
        external: e.resolve?.external,
        conditions: e.resolve?.conditions,
      },
      optimizeDeps: {
        include: e.optimizeDeps?.include,
        exclude: e.optimizeDeps?.exclude,
        entries: e.optimizeDeps?.entries,
        noDiscovery: e.optimizeDeps?.noDiscovery,
      },
      define: e.define,
      build: {
        input: e.build?.rolldownOptions?.input,
        rollupInput: e.build?.rollupOptions?.input,
        ssr: e.build?.ssr,
        outDir: e.build?.outDir,
        copyPublicDir: e.build?.copyPublicDir,
        commonjsInclude: e.build?.commonjsOptions?.include,
      },
    });
    const view = {
      command: config.command,
      mode: config.mode,
      appType: config.appType,
      base: config.base,
      root: config.root,
      publicDir: config.publicDir,
      build: { outDir: config.build?.outDir },
      env: config.env,
      define: config.define,
      alias: (config.resolve?.alias ?? [])
        .map((a) => [String(a.find), a.replacement])
        .sort((a, b) => (a.join("\0") < b.join("\0") ? -1 : 1)),
      dedupe: config.resolve?.dedupe,
      ssr: { noExternal: config.ssr?.noExternal, external: config.ssr?.external },
      optimizeDeps: {
        include: config.optimizeDeps?.include,
        exclude: config.optimizeDeps?.exclude,
        entries: config.optimizeDeps?.entries,
      },
      builder: config.builder ? { sharedPlugins: config.builder.sharedPlugins } : null,
      environments: Object.fromEntries(
        Object.entries(config.environments ?? {}).map(([name, e]) => [name, environment(e)]),
      ),
    };
    fs.writeFileSync("__OUT__", JSON.stringify(sorted(view), null, 2));
  },
});
"#;

/// What a plugin of the app reads of the resolved config on the host, once
/// written by [`CONFIG_VIEW_PLUGIN`] and taken (the next boot writes its
/// own).
fn take_config_view(root: &std::path::Path) -> serde_json::Value {
    let path = root.join("config-view.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("the plugin's configResolved wrote {}: {e}", path.display()));
    std::fs::remove_file(&path).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// The view Vite's own resolve gives the plugin: the fixture's Vite run under
/// `node` over the same config, as `vite dev` resolves it. None, after
/// saying so, where no `node` runs.
fn vite_config_view(root: &std::path::Path) -> Option<serde_json::Value> {
    let script = root.join("vite-config-view.mjs");
    std::fs::write(
        &script,
        "import { resolveConfig } from \"vite\";\n\
         await resolveConfig({ root: process.cwd(), logLevel: \"silent\" }, \"serve\", \
         \"development\", \"development\");\n",
    )
    .unwrap();
    let output = match std::process::Command::new("node")
        .arg(&script)
        .current_dir(root)
        .output()
    {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping the comparison with Vite's own resolve: no node on PATH");
            return None;
        }
        Err(e) => panic!("node: {e}"),
    };
    assert!(
        output.status.success(),
        "node {}: {}\n{}",
        script.display(),
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    Some(take_config_view(root))
}

/// A private copy of a Start fixture's sources (e2e/fixtures/`fixture`: the
/// app with the plugin called plain, the config package's, the StyleX one)
/// sharing its installed `node_modules`, or None (after saying why) when it
/// is not installed (`npm ci --prefix e2e/fixtures/<fixture>`), unless
/// `OJ_REQUIRE_FIXTURES` is set. Removed on drop.
fn fixture_copy(fixture: &str, name: &str) -> Option<start_app::App> {
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures")
        .join(fixture)
        .canonicalize()
        .unwrap();
    if !source.join("node_modules/@tanstack/react-start").is_dir() {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "OJ_REQUIRE_FIXTURES is set but the {fixture} fixture is not installed"
        );
        eprintln!("skipping: npm ci --prefix e2e/fixtures/{fixture}");
        return None;
    }
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("oj-{fixture}-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    fn copy(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap().flatten() {
            if matches!(
                entry.file_name().to_str(),
                Some("node_modules" | "dist" | ".oj-cache" | ".tanstack")
            ) {
                continue;
            }
            let path = entry.path();
            let target = to.join(entry.file_name());
            if path.is_dir() {
                copy(&path, &target);
            } else {
                std::fs::copy(&path, &target).unwrap();
            }
        }
    }
    copy(&source, &root);
    std::os::unix::fs::symlink(source.join("node_modules"), root.join("node_modules")).unwrap();
    Some(start_app::App(root))
}

/// The app's `vite.config.ts` with [`CONFIG_VIEW_PLUGIN`] (writing to the
/// app's `config-view.json`) declared ahead of its `export default` and
/// `plugins_edit` applied, which puts `configView()` in the plugin list.
fn with_config_view(root: &std::path::Path, plugins_edit: (&str, &str)) {
    let config = root.join("vite.config.ts");
    let text = std::fs::read_to_string(&config).unwrap();
    let (from, to) = plugins_edit;
    assert!(text.contains(from), "{text}");
    let edited = text.replace(from, to);
    std::fs::write(&config, format!("{}{edited}", config_view_plugin(root))).unwrap();
}

/// [`CONFIG_VIEW_PLUGIN`] writing to the app's `config-view.json`.
fn config_view_plugin(root: &std::path::Path) -> String {
    CONFIG_VIEW_PLUGIN.replace("__OUT__", root.join("config-view.json").to_str().unwrap())
}

/// Start's two config plugins shape the resolved config every plugin of the
/// app reads (`tanstack-start-core:config` sets the app type, the client and
/// ssr environments with their entries and output directories, the server
/// libraries to bundle, the entry aliases, the `TSS_*` defines and the
/// builder; the framework's adds its dedupe and dependency lists). On the
/// first boot the host takes the extraction's run over, resolved with the
/// package's hooks; on the cached boot the host resolves the config itself,
/// with the stand-in's plugins, whose config hooks answer as the package's
/// do. Boots the app at `root` twice on one port, `page` served on each, and
/// asserts a plugin reading the resolved config sees the same on both
/// boots, and what Vite's own resolve shows it (where `node` runs): the
/// cached boot's view, for a case's own checks of the values in it.
fn config_view_across_boots(root: &std::path::Path, page: &str) -> serde_json::Value {
    // One port for both boots: the cached extraction is keyed by it.
    let port = start_app::free_port();
    let mut views = Vec::new();
    for (boot, extraction) in [
        ("the first boot", "vite-extract cache miss (engine ran)"),
        ("the cached boot", "vite-extract cache hit"),
    ] {
        let server = Server::oj_dev_port(root, port, &[], &[("DEBUG", "oj:boot")]);
        let (status, html) = server.request("GET", page, &[]);
        assert_eq!(status, 200, "{boot}: {page}: {html}\n{}", server.output());
        let output = server.output();
        assert!(
            output.contains(extraction),
            "{boot}: {extraction}:\n{output}"
        );
        assert!(
            output.contains("plugin host stands in for the Start plugin package"),
            "{boot}: the boot said so:\n{output}"
        );
        assert!(
            !output.contains(PACKAGE_RUNS),
            "{boot}: the host left the package's plugins to run:\n{output}"
        );
        drop(server);
        views.push(take_config_view(root));
    }
    let (first, cached) = (&views[0], &views[1]);
    // The Start values are there, and not twice.
    assert_eq!(cached["appType"], "custom");
    assert_eq!(
        cached["environments"]["client"]["define"]["import.meta.env.TSS_DEV_SERVER"],
        "\"true\""
    );
    assert_eq!(
        cached["environments"]["ssr"]["resolve"]["noExternal"][0],
        "@tanstack/start**"
    );
    assert_eq!(
        cached["environments"]["client"]["build"]["outDir"],
        "dist/client"
    );
    assert_eq!(
        first, cached,
        "the view of the resolved config on the cached boot differs from the first boot's"
    );
    if let Some(vite) = vite_config_view(root) {
        // The host's main container serves the client environment, and the
        // `build` a plugin reads in its configResolved there is that
        // environment's (plugin-host.mjs `hostConfig`: "`resolved.build` is
        // the built environment's build"), its outDir `dist/client`; Vite's
        // top level keeps the root's, `dist`. The host's doing whatever
        // plugins it runs (the first boot, resolved with the package's
        // hooks, reads the same), not the stand-in's: the one key compared
        // against the host's own client environment instead.
        let mut host = cached.clone();
        assert_eq!(
            host["build"]["outDir"], host["environments"]["client"]["build"]["outDir"],
            "the top-level build.outDir the host shows is the client environment's"
        );
        host["build"]["outDir"] = vite["build"]["outDir"].clone();
        assert_eq!(
            &host, &vite,
            "the view of the resolved config on the cached boot differs from Vite's own"
        );
    }
    views.pop().unwrap()
}

/// The alias `find` in a view, its replacement.
fn alias<'a>(view: &'a serde_json::Value, find: &str) -> &'a serde_json::Value {
    let pairs = view["alias"].as_array().expect("the aliases");
    pairs
        .iter()
        .find(|pair| pair[0] == find)
        .map(|pair| &pair[1])
        .unwrap_or_else(|| panic!("the alias {find} in {pairs:?}"))
}

/// The config package fixture, its config as is: the package's
/// `defineConfig` gives the Start plugin a `server.entry`, a path alias and
/// its own dedupe around it.
#[test]
fn hosted_plugins_read_the_same_resolved_config_on_the_cached_boot_as_on_the_first() {
    let Some(app) = fixture_copy("start-config-package", "stand-in-config-view") else {
        return;
    };
    let root = &app.0;
    with_config_view(
        root,
        (
            "export default defineConfig({",
            "export default defineConfig({\n  vite: { plugins: [configView()] },",
        ),
    );
    let view = config_view_across_boots(root, "/");
    assert_eq!(
        alias(&view, "virtual:tanstack-start-server-entry"),
        root.join("src/server.ts").to_str().unwrap()
    );
    assert_eq!(
        view["define"]["import.meta.env.TSS_ROUTER_BASEPATH"],
        "\"\""
    );
}

/// The Start fixture app, its config as is: the plugin called plain with a
/// `server.entry`, Vite's `publicDir`, `define`, `envPrefix` and an
/// environment define each, among the app's own plugins (start-plugin-core
/// 1.171.34 nested under react-start 1.168.44, Vite 8.4.0).
#[test]
fn hosted_plugins_read_the_same_resolved_config_on_the_fixture_app_as_vite_resolves_it() {
    let Some(app) = fixture_copy("start-app", "stand-in-config-view") else {
        return;
    };
    let root = &app.0;
    with_config_view(
        root,
        (
            "plugins: [\n    buildInfoPlugin(),",
            "plugins: [\n    configView(),\n    buildInfoPlugin(),",
        ),
    );
    let view = config_view_across_boots(root, "/");
    assert_eq!(
        alias(&view, "virtual:tanstack-start-server-entry"),
        root.join("src/ssr-entry.ts").to_str().unwrap()
    );
    assert_eq!(view["publicDir"], root.join("public").to_str().unwrap());
    assert_eq!(
        view["define"]["__FIXTURE_DEFINE__"],
        "\"fixture-define-marker\""
    );
    assert_eq!(
        view["environments"]["ssr"]["define"]["__FIXTURE_SIDE__"],
        "\"server-side\""
    );
    assert_eq!(view["env"]["FIXTURE_EDITION"], "custom-prefix-edition");
}

/// The StyleX Start fixture app, its config as is: the plugin called with no
/// options, the StyleX plugin ahead of it (start-plugin-core 1.171.55 under
/// react-start 1.169.4, Vite 8.3.5), every entry the package's default.
#[test]
fn hosted_plugins_read_the_same_resolved_config_on_the_stylex_app_as_vite_resolves_it() {
    let Some(app) = fixture_copy("start-stylex-app", "stand-in-config-view") else {
        return;
    };
    let root = &app.0;
    with_config_view(
        root,
        (
            "plugins: [stylex.vite(), tanstackStart(), react()],",
            "plugins: [configView(), stylex.vite(), tanstackStart(), react()],",
        ),
    );
    let view = config_view_across_boots(root, "/");
    let default_entry = alias(&view, "virtual:tanstack-start-client-entry")
        .as_str()
        .unwrap();
    assert!(
        default_entry.ends_with("/@tanstack/react-start/dist/plugin/default-entry/client.tsx"),
        "{default_entry}"
    );
    assert_eq!(
        alias(&view, "#tanstack-router-entry"),
        root.join("src/router.tsx").to_str().unwrap()
    );
}

/// The plugin given its options (start-plugin-core 1.171.34's schema: the
/// SPA shell on, a server and a client entry, the client build base, the
/// router's basepath, routes directory and route tree, the source
/// directory) in the fixture app's config, under a Vite `root`, `base` and
/// `publicDir` beside the `define` it has. Start resolves an entry, the
/// routes directory and the route tree against the source directory, so
/// the entries are `./server.ts` and `./client.tsx` in `src`. What the
/// options reach: the two aliases, the `TSS_ROUTER_BASEPATH`,
/// `TSS_SERVER_FN_BASE` and `TSS_SHELL` defines, the dev styles basepath
/// (the public base); the client base, the routes directory and the route
/// tree reach no value of the serve config.
#[test]
fn hosted_plugins_read_the_same_resolved_config_for_the_start_plugin_given_its_options() {
    let Some(app) = fixture_copy("start-app", "stand-in-config-view-options") else {
        return;
    };
    let root = &app.0;
    std::fs::copy(root.join("src/ssr-entry.ts"), root.join("src/server.ts")).unwrap();
    std::fs::copy(
        root.join("node_modules/@tanstack/react-start/dist/plugin/default-entry/client.tsx"),
        root.join("src/client.tsx"),
    )
    .unwrap();
    std::fs::create_dir_all(root.join("static")).unwrap();
    std::fs::write(root.join("static/robots.txt"), "User-agent: *\n").unwrap();
    with_config_view(
        root,
        (
            "plugins: [\n    buildInfoPlugin(),",
            "plugins: [\n    configView(),\n    buildInfoPlugin(),",
        ),
    );
    let config = root.join("vite.config.ts");
    let text = std::fs::read_to_string(&config).unwrap();
    for needle in [FIXTURE_START, "  publicDir: \"public\",\n"] {
        assert!(text.contains(needle), "{needle}\n{text}");
    }
    let edited = text
        .replace(
            FIXTURE_START,
            r#"tanstackStart({
      spa: { enabled: true, prerender: { outputPath: "/_shell" } },
      server: { entry: "./server.ts" },
      client: { entry: "./client.tsx", base: "/_build" },
      router: {
        basepath: "/app",
        routesDirectory: "routes",
        generatedRouteTree: "routeTree.gen.ts",
      },
      srcDirectory: "src",
    }),"#,
        )
        .replace("  publicDir: \"public\",\n", "  publicDir: \"static\",\n")
        .replace(
            "\nexport default defineConfig({\n",
            &format!(
                "\nexport default defineConfig({{\n  root: {:?},\n  base: \"/app/\",\n",
                root.to_str().unwrap()
            ),
        );
    assert_ne!(edited, text);
    std::fs::write(&config, edited).unwrap();
    let view = config_view_across_boots(root, "/app/");
    assert_eq!(view["base"], "/app/");
    assert_eq!(view["publicDir"], root.join("static").to_str().unwrap());
    assert_eq!(
        view["define"]["__FIXTURE_DEFINE__"],
        "\"fixture-define-marker\""
    );
    assert_eq!(
        alias(&view, "virtual:tanstack-start-server-entry"),
        root.join("src/server.ts").to_str().unwrap()
    );
    assert_eq!(
        alias(&view, "virtual:tanstack-start-client-entry"),
        root.join("src/client.tsx").to_str().unwrap()
    );
    let define = &view["environments"]["client"]["define"];
    assert_eq!(define["import.meta.env.TSS_ROUTER_BASEPATH"], "\"/app\"");
    assert_eq!(
        define["import.meta.env.TSS_SERVER_FN_BASE"],
        "\"/app/_serverFn/\""
    );
    assert_eq!(define["import.meta.env.TSS_SHELL"], "\"true\"");
    assert_eq!(
        define["import.meta.env.TSS_DEV_SSR_STYLES_BASEPATH"],
        "\"/app/\""
    );
    assert_eq!(define["process.env.TSS_ROUTER_BASEPATH"], "\"/app\"");
}
