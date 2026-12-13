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
// names, enforce and environments, and no hooks. Which module this stands
// in for, and when, is oj_js's stand_ins.rs.
const FRAMEWORK = "__OJ_FRAMEWORK__";
const only = (environment) => (env) => env.name === environment;
function plugin(name, enforce, applyToEnvironment) {
  const p = { name };
  if (enforce) p.enforce = enforce;
  if (applyToEnvironment) p.applyToEnvironment = applyToEnvironment;
  return p;
}
// The plugins as the package lists them (`<framework>-start`'s
// plugin/vite.ts over start-plugin-core's vite/plugin.ts, 1.168 to 1.171),
// a serve's set: the compiler's plugins per environment, the router plugins
// of the client, the manifest's two, the dev server's.
export function tanstackStart() {
  return [
    plugin(`tanstack-${FRAMEWORK}-start:config`),
    plugin("tanstack-start-core:config", "pre"),
    plugin("tanstack-start-core:post-build", "post"),
    plugin("tanstack-start-core::server-fn:client", "pre", only("client")),
    plugin("tanstack-start-core::server-fn:ssr", "pre", only("ssr")),
    plugin("tanstack-start-core:capture-server-fn-module-lookup"),
    plugin("tanstack-start-core:compiler-virtual-module", "pre"),
    plugin("tanstack-start-core:validate-server-fn-id"),
    plugin("tanstack-start-core:server-fn-resolver", "pre", only("ssr")),
    plugin("tanstack-start-core:import-protection", "pre"),
    plugin("tanstack-start-core:import-protection-transform-cache"),
    plugin("tanstack:router-generator", "pre"),
    plugin("tanstack-router:code-splitter:compile-reference-file", "pre"),
    plugin("tanstack-router:code-splitter:compile-virtual-file", "pre"),
    plugin("tanstack-router:code-splitter:compile-shared-file", "pre"),
    plugin("tanstack-start:route-tree-client-plugin", "pre", only("client")),
    plugin("tanstack-start-core:load-env", "pre"),
    plugin("tanstack-start-core:dev-client-entry", "pre"),
    plugin("tanstack-start:start-manifest-capture-client-build", "post", only("client")),
    plugin("tanstack-start:start-manifest-plugin", "pre"),
    plugin("tanstack-start-core:dev-base-rewrite"),
    plugin("tanstack-start-core:dev-server"),
    plugin("tanstack-start-core:preview-server"),
  ];
}
