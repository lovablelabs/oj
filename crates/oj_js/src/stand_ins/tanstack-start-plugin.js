// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

// oj's stand-in for `@tanstack/<framework>-start/plugin/vite` on a dev
// server's plugin host. The package's `tanstackStart()` returns Start's Vite
// plugins: the config plugins, the router generator and code splitter, the
// server-function compiler, the import protection, the dev server and
// manifest plugins. On a dev server oj does their work itself (the route
// tree, the splitting, the server-function rewrite, the SSR, the import
// check), so the host runs none of their hooks; it keeps their names in the
// plugin list, as the list's order places the app's own plugins around
// Start's compiler (the host's compile phases) and as the host leaves
// Start's plugins out of its environment containers by name. Importing the
// real package costs the host most of its start (start-plugin-core pulls in
// Babel and the router generator), so the host loads this instead: the same
// names, enforce, apply and environments, and the hooks that shape the
// config the app's own plugins read, none other: the two config plugins'
// `config` and `configEnvironment` (see `coreConfigPlugin` and
// `frameworkConfigPlugin`) and the load-env plugin's configResolved, whose
// work is for the app's own plugins on this host (see `loadEnvPlugin`).
// Which module this stands in for, and when, is oj_js's stand_ins.rs.
import { promises as fsp, realpathSync, statSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const FRAMEWORK = "__OJ_FRAMEWORK__";
const only = (environment) => (env) => env.name === environment;
const clientOrSsr = (env) => env.name === "client" || env.name === "ssr";
function plugin(name, enforce, applyToEnvironment, apply) {
  const p = { name };
  if (enforce) p.enforce = enforce;
  // `apply: "serve"` as the package writes it: a dev server's host keeps a
  // plugin whose `apply` is its command, as Vite does.
  if (apply) p.apply = apply;
  if (applyToEnvironment) p.applyToEnvironment = applyToEnvironment;
  return p;
}

// Start's two environments (start-plugin-core constants.js): the server one
// is named `ssr` for the plugins that predate Vite's environments.
const CLIENT = "client";
const SERVER = "ssr";
// The entry aliases (constants.js ENTRY_POINTS, DEV_CLIENT_ENTRY).
const ENTRY_POINTS = {
  client: "virtual:tanstack-start-client-entry",
  server: "virtual:tanstack-start-server-entry",
  start: "#tanstack-start-entry",
  router: "#tanstack-router-entry",
};
const DEV_CLIENT_ENTRY = "virtual:tanstack-start-dev-client-entry";
// The package's `plugin/shared.js` finds its default entries from its own
// module's place: `dist/esm/plugin/vite.js` is this module's URL (the
// host loads the stand-in at the package's module path), two up from which
// is `dist/plugin/default-entry/`.
const pluginDir = dirname(fileURLToPath(import.meta.url));
const defaultEntryDir = resolve(pluginDir, "..", "..", "plugin", "default-entry");
const defaultEntryPaths = {
  client: resolve(defaultEntryDir, "client.tsx"),
  server: resolve(defaultEntryDir, "server.ts"),
  start: resolve(defaultEntryDir, "start.ts"),
};

// `tanstackStart(options)` read as start-plugin-core's schema.js reads it
// (its defaults; `spa` stays unset when not given), the keys the config
// hooks use. The schema's validation is not here: the package's own module
// ran the config once, on the extraction that decided the stand-in.
function startConfig(options) {
  const o = options ?? {};
  return {
    srcDirectory: o.srcDirectory ?? "src",
    start: { entry: o.start?.entry },
    router: { entry: o.router?.entry, basepath: o.router?.basepath },
    client: { entry: o.client?.entry },
    server: { entry: o.server?.entry },
    serverFns: {
      base: o.serverFns?.base ?? "/_serverFn",
      disableCsrfMiddlewareWarning: o.serverFns?.disableCsrfMiddlewareWarning ?? false,
    },
    dev: {
      ssrStyles: { enabled: o.dev?.ssrStyles?.enabled ?? true, basepath: o.dev?.ssrStyles?.basepath },
    },
    spa: o.spa === undefined ? undefined : { enabled: o.spa.enabled ?? true },
  };
}

// router-core's joinPaths: the parts joined, runs of slashes folded.
const joinPaths = (paths) =>
  paths
    .filter((p) => p !== undefined)
    .join("/")
    .replace(/\/{2,}/g, "/");
// start-plugin-core planning.js.
function normalizePublicBase(base) {
  const resolvedBase = base ?? "/";
  if (URL.canParse(resolvedBase)) return resolvedBase;
  return joinPaths(["/", resolvedBase, "/"]);
}
function deriveRouterBasepath(configuredBasepath, publicBase) {
  if (configuredBasepath !== undefined) return configuredBasepath;
  if (URL.canParse(publicBase)) return "/";
  return publicBase.replace(/^\/|\/$/g, "");
}
// start-plugin-core vite/output-directory.js.
function outputDirectory(viteConfig, environment, name) {
  const root = viteConfig.build?.outDir ?? "dist";
  return viteConfig.environments?.[environment]?.build?.outDir ?? join(root, name);
}
// tinyglobby's escapePath (POSIX): the glob characters of an entry path
// escaped, as `optimizeDeps.entries` are patterns.
const escapePath = (path) => path.replace(/(?<!\\)([()[\]{}*?|]|^!|[!+@](?=\()|\\(?![()[\]{}!*+?@|]))/g, "\\$&");

// start-plugin-core resolve-entries.js: the entry `./<name>` resolved from
// the source directory as exsolve resolves a module (the bare name, then
// each extension in this order; a file, its real path), undefined when
// none is there. exsolve takes the directory as the base when it is one (or
// ends in a slash), else the path's parent; when it cannot tell, both.
const ENTRY_EXTENSIONS = ["", ".ts", ".js", ".mts", ".mjs", ".tsx", ".jsx"];
function resolveModule(baseName, from) {
  const name = baseName.startsWith("./") ? baseName : `./${baseName}`;
  let bases;
  try {
    bases = from.endsWith("/") || statSync(from).isDirectory() ? [from] : [dirname(from)];
  } catch {
    bases = [from, dirname(from)];
  }
  for (const base of bases) {
    for (const extension of ENTRY_EXTENSIONS) {
      const file = join(base, name + extension);
      try {
        if (statSync(file).isFile()) return realpathSync(file);
      } catch {
        // not this one
      }
    }
  }
  return undefined;
}
function resolveEntry(type, configuredEntry, defaultEntry, srcDirectory, required) {
  const baseName = configuredEntry || defaultEntry;
  const resolved = resolveModule(baseName, srcDirectory);
  if (required && !resolved) {
    throw new Error(`Could not resolve entry for ${type}: ${baseName} in ${srcDirectory}`);
  }
  return resolved;
}
// planning.js resolveStartEntryPlan: the four entries, the framework's
// default for a client, server or start entry the app has not.
function resolveEntries(root, config) {
  const srcDirectory = join(root, config.srcDirectory);
  const start = resolveEntry("start entry", config.start.entry, "start", srcDirectory, false);
  const router = resolveEntry("router entry", config.router.entry, "router", srcDirectory, true);
  const client = resolveEntry("client entry", config.client.entry, "client", srcDirectory, false);
  const server = resolveEntry("server entry", config.server.entry, "server", srcDirectory, false);
  return {
    client: client ?? defaultEntryPaths.client,
    server: server ?? defaultEntryPaths.server,
    start: start ?? defaultEntryPaths.start,
    router,
  };
}

// vitefu's crawlFrameworkPkgs as the package calls it (no name filters, no
// workspace root, no Vite config to respect): from the closest package.json
// at `root`, its dependencies and devDependencies, and the dependencies of
// each Start library among them (a package whose peerDependencies name the
// framework's Start package or `@tanstack/start-client-core`), each library
// an `optimizeDeps.exclude` and an `ssr.noExternal` entry; both lists
// sorted. A dependency is found up the parents' `node_modules`, its
// package.json's real path read once. (vitefu's Yarn PnP path is not here.)
async function crawlFrameworkPkgs(root, startPackageName) {
  const none = { optimizeDeps: { exclude: [] }, ssr: { noExternal: [] } };
  const pkgJsonPath = await findClosestPkgJsonPath(root);
  if (!pkgJsonPath) return none;
  const pkgJson = await readJson(pkgJsonPath).catch((e) => {
    throw new Error(`Unable to read ${pkgJsonPath}`, { cause: e });
  });
  const exclude = [];
  const noExternal = [];
  const paths = new Map();
  const jsons = new Map();
  const once = (cache, key, read) => {
    if (!cache.has(key)) cache.set(key, read());
    return cache.get(key);
  };
  const isFrameworkPkg = (json) => {
    const peers = json.peerDependencies;
    return !!peers && (startPackageName in peers || "@tanstack/start-client-core" in peers);
  };
  async function crawl(pkgJsonPath, pkgJson, parentDepNames) {
    const isRoot = parentDepNames.length === 0;
    const deps = [
      ...Object.keys(pkgJson.dependencies || {}),
      ...(isRoot ? Object.keys(pkgJson.devDependencies || {}) : []),
    ].filter((dep) => !parentDepNames.includes(dep));
    await Promise.all(
      deps.map(async (dep) => {
        const depPkgJsonPath = await once(paths, `${dep}\0${pkgJsonPath}`, () => findDepPkgJsonPath(dep, pkgJsonPath));
        if (!depPkgJsonPath) return;
        const depPkgJson = await once(jsons, depPkgJsonPath, () => readJson(depPkgJsonPath).catch(() => undefined));
        if (!depPkgJson) return;
        if (noExternal.includes(dep)) return crawl(depPkgJsonPath, depPkgJson, parentDepNames.concat(dep));
        if (isFrameworkPkg(depPkgJson)) {
          exclude.push(dep);
          noExternal.push(dep);
          return crawl(depPkgJsonPath, depPkgJson, parentDepNames.concat(dep));
        }
      }),
    );
  }
  await crawl(pkgJsonPath, pkgJson, []);
  exclude.sort();
  noExternal.sort();
  return { optimizeDeps: { exclude }, ssr: { noExternal } };
}
async function readJson(path) {
  return JSON.parse(await fsp.readFile(path, "utf8"));
}
async function findClosestPkgJsonPath(dir) {
  if (dir.endsWith("package.json")) dir = dirname(dir);
  while (dir) {
    const pkg = join(dir, "package.json");
    try {
      if ((await fsp.stat(pkg)).isFile()) return pkg;
    } catch {
      // none here
    }
    const next = dirname(dir);
    if (next === dir) break;
    dir = next;
  }
  return undefined;
}
async function findDepPkgJsonPath(dep, parent) {
  let root = parent;
  while (root) {
    const pkg = join(root, "node_modules", dep, "package.json");
    try {
      await fsp.access(pkg);
      return realpathSync(pkg);
    } catch {
      // not here
    }
    const next = dirname(root);
    if (next === root) break;
    root = next;
  }
  return undefined;
}

// The installed `@tanstack/start-plugin-core`'s version, from the host that
// switched the stand-in on (plugin-host.mjs puts oj's `ojStartPluginCore`
// here before the config loads), as major, minor and patch; none where no
// host says, and the newest covered version's choices hold.
function pluginCoreVersion() {
  const version = globalThis.__ojStartPluginCore;
  if (typeof version !== "string") return undefined;
  const parts = version.split(/[.-]/, 3).map(Number);
  return parts.length === 3 && parts.every(Number.isInteger) ? parts : undefined;
}
const pluginCoreBelow = (major, minor, patch) => {
  const v = pluginCoreVersion();
  return !!v && (v[0] < major || (v[0] === major && (v[1] < minor || (v[1] === minor && v[2] < patch))));
};
// vitefu's crawl root as each plugin core's config hook passes it (its
// vite/plugin.js): the working directory, which a dev server's is, up to
// 1.171.57; the config's root, resolved and real, from 1.172.0.
function crawlRoot(viteConfig) {
  const fromRoot = viteConfig.root && !pluginCoreBelow(1, 172, 0);
  return realpathSync(fromRoot ? resolve(viteConfig.root) : process.cwd());
}

// A define of planning.js's defineReplaceEnv: the value for `process.env.X`
// and `import.meta.env.X`.
function defineReplaceEnv(key, value) {
  return { [`process.env.${key}`]: JSON.stringify(value), [`import.meta.env.${key}`]: JSON.stringify(value) };
}

// The package's `tanstack-start-core:config` (start-plugin-core
// vite/plugin.js), its `config` hook as the package's returns for the
// versions the stand-in covers: the app type, Start's two environments
// (their entries, output directories and dependency entries), the server
// libraries to bundle, the entry aliases, the `TSS_*` defines and the
// builder, from the plugin's options and the user config, so a plugin of
// the app that reads the resolved config on this host sees what it sees
// under Vite. (The package's 1.171.34 to 1.171.50 give each environment's
// build `rollupOptions` beside `rolldownOptions`, the same object; Vite 8
// resolves either to both. The crawl's root is the installed version's own,
// see `crawlRoot`.) The hook's other work, the dev base rewrite's flag, is
// for a hook the stand-in has not.
function coreConfigPlugin(options) {
  const config = startConfig(options);
  return {
    ...plugin("tanstack-start-core:config", "pre"),
    async config(viteConfig, { command }) {
      const root = viteConfig.root || process.cwd();
      const publicBase = normalizePublicBase(viteConfig.base);
      const clientOutputDirectory = outputDirectory(viteConfig, CLIENT, "client");
      const serverOutputDirectory = outputDirectory(viteConfig, SERVER, "server");
      const routerBasepath = deriveRouterBasepath(config.router.basepath, publicBase);
      const serverFnBase = joinPaths(["/", routerBasepath, config.serverFns.base, "/"]);
      const entries = resolveEntries(root, config);
      const crawled = await crawlFrameworkPkgs(crawlRoot(viteConfig), `@tanstack/${FRAMEWORK}-start`);
      const serverBuild = viteConfig.environments?.[SERVER]?.build;
      const serverInput = (serverBuild?.rolldownOptions ?? serverBuild?.rollupOptions)?.input ?? entries.server;
      const serve = command === "serve";
      return {
        appType: viteConfig.appType ?? "custom",
        environments: {
          [CLIENT]: {
            consumer: "client",
            build: {
              rolldownOptions: { input: { index: serve ? DEV_CLIENT_ENTRY : ENTRY_POINTS.client } },
              outDir: clientOutputDirectory,
            },
            optimizeDeps: {
              exclude: crawled.optimizeDeps.exclude,
              entries: [entries.client, entries.router].map(escapePath),
            },
          },
          [SERVER]: {
            consumer: "server",
            build: {
              ssr: true,
              rolldownOptions: { input: serverInput },
              outDir: serverOutputDirectory,
              commonjsOptions: { include: [/node_modules/] },
              copyPublicDir: serverBuild?.copyPublicDir ?? false,
            },
            optimizeDeps: { entries: [entries.server, entries.start, entries.router].map(escapePath) },
          },
        },
        resolve: {
          noExternal: ["@tanstack/start**", `@tanstack/${FRAMEWORK}-start**`, ...crawled.ssr.noExternal],
          alias: {
            [ENTRY_POINTS.client]: entries.client,
            [ENTRY_POINTS.server]: entries.server,
            [ENTRY_POINTS.start]: entries.start,
            [ENTRY_POINTS.router]: entries.router,
          },
        },
        define: {
          ...defineReplaceEnv("TSS_SERVER_FN_BASE", serverFnBase),
          ...defineReplaceEnv("TSS_ROUTER_BASEPATH", routerBasepath),
          ...(serve ? defineReplaceEnv("TSS_SHELL", config.spa?.enabled ? "true" : "false") : {}),
          ...defineReplaceEnv("TSS_DEV_SERVER", serve ? "true" : "false"),
          ...defineReplaceEnv("TSS_DEV_SSR_STYLES_ENABLED", config.dev.ssrStyles.enabled ? "true" : "false"),
          ...defineReplaceEnv("TSS_DEV_SSR_STYLES_BASEPATH", config.dev.ssrStyles.basepath ?? publicBase),
          ...defineReplaceEnv("TSS_INLINE_CSS_ENABLED", "false"),
          ...defineReplaceEnv(
            "TSS_DISABLE_CSRF_MIDDLEWARE_WARNING",
            config.serverFns.disableCsrfMiddlewareWarning ? "true" : "false",
          ),
        },
        builder: {
          sharedPlugins: true,
          buildApp() {
            throw new Error("oj's stand-in for the Start plugin package serves a dev server, not a build");
          },
        },
      };
    },
  };
}

// The framework's config plugin (`tanstack-react-start:config` of
// @tanstack/react-start plugin/vite.js, `tanstack-solid-start:config` of
// @tanstack/solid-start), its hooks as the package's: the framework's
// dedupe, the libraries kept out of dependency optimization and the ones
// put in, per environment, and for Solid the server libraries to bundle.
// React's `external` is for the router monorepo's own apps (the package
// four directories under a `packages` directory), none elsewhere.
function frameworkConfigPlugin() {
  const name = `tanstack-${FRAMEWORK}-start:config`;
  if (FRAMEWORK === "solid") {
    return {
      name,
      config() {
        return {
          ssr: {
            noExternal: ["@tanstack/solid-router-ssr-query", "@tanstack/solid-query", "@tanstack/solid-query-devtools"],
          },
        };
      },
      configEnvironment(environmentName, options) {
        const optimizes =
          environmentName === CLIENT || (environmentName === SERVER && options.optimizeDeps?.noDiscovery === false);
        return {
          optimizeDeps: optimizes
            ? {
                exclude: ["@tanstack/solid-start", "@tanstack/solid-router", "@tanstack/start-static-server-functions"],
              }
            : undefined,
        };
      },
    };
  }
  const insideRouterMonoRepo = basename(resolve(pluginDir, "../../../../")) === "packages";
  return {
    name,
    configEnvironment(environmentName, options) {
      const optimizes =
        environmentName === CLIENT || (environmentName === SERVER && options.optimizeDeps?.noDiscovery === false);
      const noExternal = options.resolve?.noExternal;
      const routerInNoExternal =
        Array.isArray(noExternal) &&
        noExternal.some((p) => p === "@tanstack/react-router" || (typeof p === "string" && p.includes("react-router")));
      return {
        resolve: {
          dedupe: ["react", "react-dom", "@tanstack/react-start", "@tanstack/react-router"],
          external:
            noExternal === true || !insideRouterMonoRepo || routerInNoExternal
              ? undefined
              : ["@tanstack/react-router", "@tanstack/react-router-devtools"],
        },
        optimizeDeps: optimizes
          ? {
              exclude: [
                "@tanstack/react-start",
                "@tanstack/react-router",
                "@tanstack/react-router-devtools",
                "@tanstack/start-static-server-functions",
              ],
              include: [
                "react",
                "react/jsx-runtime",
                "react/jsx-dev-runtime",
                "react-dom",
                ...(environmentName === CLIENT ? ["react-dom/client"] : ["react-dom/server"]),
                "@tanstack/react-router > @tanstack/react-store",
                ...(options.optimizeDeps?.exclude?.find((x) => x === "@tanstack/react-form")
                  ? ["@tanstack/react-form > @tanstack/react-store"]
                  : []),
              ],
            }
          : undefined,
      };
    },
  };
}

// The package's `tanstack-start-core:load-env` (start-plugin-core
// vite/load-env-plugin/plugin.js), hook and all: its configResolved puts
// every variable of the mode's `.env` files, whatever its prefix, in
// `process.env` before the configureServer, transform and other hooks of the
// app's plugins run, and a plugin reading a token or a key from
// `process.env` there counts on it. The server render gets the same values
// on oj's side; this host's realm is the one only the plugin fills. `vite`
// is imported when the hook runs, from this module's place as the package
// imports it (vite is its peer), so loading the stand-in costs no import
// and a root with no vite beside the package lists the plugins still.
function loadEnvPlugin() {
  return {
    ...plugin("tanstack-start-core:load-env", "pre"),
    async configResolved(config) {
      const { loadEnv } = await import("vite");
      Object.assign(process.env, loadEnv(config.mode, config.root, ""));
    },
  };
}
// The code splitter's three plugins, one set per environment: the package
// lists a client set and an ssr set (start-router-plugin's two
// tanStackRouterCodeSplitter calls), each plugin applying to its set's
// environment.
const splitter = (environment) => [
  plugin("tanstack-router:code-splitter:compile-reference-file", "pre", only(environment)),
  plugin("tanstack-router:code-splitter:compile-virtual-file", "pre", only(environment)),
  plugin("tanstack-router:code-splitter:compile-shared-file", "pre", only(environment)),
];
// The plugins as `tanstackStart()` of `@tanstack/react-start` 1.168.61
// over `@tanstack/start-plugin-core` lists them, evaluated (the list
// flattened, its `null` for the RSC plugin that an `rsc` option off leaves
// out dropped, as Vite drops it): the framework's config plugin, then
// start-plugin-core's, in its order. `enforce`, `apply` and the
// environments each applies to are the package's; the hooks are not here,
// the two config plugins' and the load-env plugin's apart. The plugin cores
// whose list this is are stand_ins.rs's `START_PLUGIN_CORE_VERSIONS` (every
// published one of them lists these, in this order); a host never loads
// this for another.
export function tanstackStart(options) {
  return [
    frameworkConfigPlugin(),
    coreConfigPlugin(options),
    plugin("tanstack-start-core:post-build", "post"),
    plugin("tanstack-start-core::server-fn:client", "pre", only("client")),
    plugin("tanstack-start-core::server-fn:ssr", "pre", only("ssr")),
    plugin("tanstack-start-core:capture-server-fn-module-lookup", null, clientOrSsr, "serve"),
    plugin("tanstack-start-core:compiler-virtual-module", "pre"),
    plugin("tanstack-start-core:validate-server-fn-id", null, null, "serve"),
    plugin("tanstack-start-core:server-fn-resolver", "pre", only("ssr")),
    plugin("tanstack-start-core:import-protection", "pre", clientOrSsr),
    plugin("tanstack-start-core:import-protection-transform-cache", null, clientOrSsr),
    plugin("tanstack-start:route-tree-client-plugin", "pre", only("client")),
    plugin("tanstack:router-generator", "pre"),
    ...splitter("client"),
    ...splitter("ssr"),
    loadEnvPlugin(),
    plugin("tanstack-start-core:dev-client-entry", "pre"),
    plugin("tanstack-start:start-manifest-capture-client-build", "post", only("client")),
    plugin("tanstack-start:start-manifest-plugin", "pre"),
    plugin("tanstack-start-core:dev-base-rewrite"),
    plugin("tanstack-start-core:dev-server"),
    plugin("tanstack-start-core:preview-server"),
  ];
}
