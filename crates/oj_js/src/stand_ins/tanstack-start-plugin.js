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
// names, enforce, apply and environments, and no hooks but one, the load-env
// plugin's configResolved, whose work is for the app's own plugins on this
// host (see `loadEnvPlugin`). Which module this stands in for, and when, is
// oj_js's stand_ins.rs.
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
// the load-env plugin's apart. The plugin cores whose list this is are
// stand_ins.rs's `START_PLUGIN_CORE_VERSIONS` (every published one of them
// lists these, in this order); a host never loads this for another.
export function tanstackStart() {
  return [
    plugin(`tanstack-${FRAMEWORK}-start:config`),
    plugin("tanstack-start-core:config", "pre"),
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
