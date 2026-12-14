// SPDX-License-Identifier: MIT

import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join as pathJoin, relative as pathRelative, resolve as pathResolve, sep } from "node:path";

import { importPkg } from "./resolve-pkg.mjs";
import { pathToFileURL } from "node:url";

// Runs on oj's embedded engine (`ScriptEngine`): the values that used to be
// spawn env arrive as `env`; `node <script>` still works for tests. With
// `{ shared: true }` the engine is one other code runs on (the dev server's
// plugin host engine, before its host exists): the values reach the
// generator as an argument, and the isolate's env, cwd, warning listeners
// and console are as they were once the run ends, a failure included.
export async function run(env = null, options = {}) {
  if (options.shared) return main({ ...process.env, ...(env ?? {}) }, true);
  if (env) for (const [k, v] of Object.entries(env)) process.env[k] = v;
  // The node spawn ran with cwd = the app root; cwd-relative plugin filters
  // (svgr's createFilter globs) depend on it.
  if (env && env.OJ_APP_ROOT) {
    try {
      process.chdir(env.OJ_APP_ROOT);
    } catch {}
  }
  return main(process.env, false);
}

async function main(vars = process.env, shared = false) {
  const root = vars.OJ_APP_ROOT ?? process.cwd();
  const _ojTTY = process.stderr.isTTY && !vars.NO_COLOR;
  const OJ = _ojTTY ? "\x1b[48;2;255;255;255m\x1b[1;38;2;42;51;212m oj \x1b[0m" : "oj";

  // The generator's notes on the files under the routes directory that
  // are no route are filtered on the console and the warning listeners for
  // this run alone, and both are put back as found, with whatever else was
  // installed meanwhile kept: on a shared engine (the dev server's plugin
  // host engine, whose host wraps the console as it spawns, possibly during
  // this run) a wrapper of ours that something captured stays in its chain
  // and passes everything through once the run is over.
  let active = true;
  const priorWarningListeners = process.listeners("warning");
  process.removeAllListeners("warning");
  const onWarning = (w) => {
    const m = String(w?.message ?? w);
    if (!/replaceRouteChunk|circular dependency|non-existent property/.test(m)) {
      process.stderr.write(m + "\n");
    }
  };
  process.on("warning", onWarning);
  const skipped = [];
  const ROUTE_NOISE =
    /does not export a Route|If this file is not intended|Current configuration:|routeFileIgnore|Rename the file|will not be included in the route tree|to be a route/;
  const origConsole = { warn: console.warn, error: console.error, log: console.log, info: console.info };
  const filterRouteNoise =
    (orig) =>
    (...args) => {
      if (!active) return orig(...args);
      const msg = args.map((a) => (typeof a === "string" ? a : "")).join(" ");
      const m = msg.match(/Route file "([^"]+)" does not export a Route/);
      if (m) {
        skipped.push(m[1]);
        return;
      }
      if (ROUTE_NOISE.test(msg)) return;
      orig(...args);
    };
  const wrapped = {};
  for (const k of Object.keys(origConsole)) console[k] = wrapped[k] = filterRouteNoise(origConsole[k]);
  try {
    await generate(root, vars, shared, skipped);
  } finally {
    active = false;
    for (const k of Object.keys(origConsole)) if (console[k] === wrapped[k]) console[k] = origConsole[k];
    const addedMeanwhile = process.listeners("warning").filter((l) => l !== onWarning);
    process.removeAllListeners("warning");
    for (const l of [...priorWarningListeners, ...addedMeanwhile]) process.on("warning", l);
  }
  if (skipped.length) {
    process.stderr.write(
      `${OJ}${_ojTTY ? "" : ":"} route tree generated (${skipped.length} file(s) under src/routes export no Route, skipped)\n`,
    );
  } else {
    process.stderr.write(`${OJ}${_ojTTY ? "" : ":"} route tree generated\n`);
  }
}

async function generate(root, vars, shared, skipped) {
  const { Generator, getConfig, inferFullPath } = await importPkg(root, "@tanstack/router-generator", [
    "@tanstack/react-router",
    "@tanstack/react-start",
  ]);

  // getConfig merges as { ...tsr.config.json, ...inline }, so anything passed
  // inline cannot be configured by the app. Start passes its routes directory
  // and route tree inline (start-plugin-core's parseStartConfig, from
  // tanstackStart's `srcDirectory` and `router`), so tsr.config.json never sets
  // them under Start; oj passes the same two (OJ_ROUTES_DIRECTORY,
  // OJ_GENERATED_ROUTE_TREE), and the generator options Start's generator ran
  // with (OJ_ROUTER_OPTIONS, recorded at config extraction). The rest are
  // defaults under the file.
  // `codeSplittingOptions` is the code splitter's, read by oj's.
  const {
    routeTreeFileFooter: appFooter = [],
    codeSplittingOptions: _splitter,
    ...routerOptions
  } = JSON.parse(vars.OJ_ROUTER_OPTIONS || "{}");
  const START_PATHS = {
    routesDirectory: vars.OJ_ROUTES_DIRECTORY || pathResolve(root, "src/routes"),
    generatedRouteTree: vars.OJ_GENERATED_ROUTE_TREE || pathResolve(root, "src/routeTree.gen.ts"),
    ...routerOptions,
  };
  const OJ_DEFAULTS = { autoCodeSplitting: false };
  const configured = (() => {
    try {
      return JSON.parse(readFileSync(pathJoin(root, "tsr.config.json"), "utf8"));
    } catch {
      return {};
    }
  })();

  // The footer's import is written relative to wherever the tree lives.
  const GENERATED_ROUTE_TREE = START_PATHS.generatedRouteTree;

  // The framework's own Vite plugin appends a `declare module` block naming the
  // router entry and, when there is one, the start entry (start-plugin-core's
  // route-tree-footer); the app's Register interface, and so every typed route, is
  // keyed off it. Without the same block the tree written here is a different
  // file from the one the framework's tooling produces. oj resolves both
  // entries as Start did (its `srcDirectory`, `router.entry` and
  // `start.entry`, read off the extracted aliases) and passes them in
  // (OJ_ROUTER_ENTRY; OJ_START_ENTRY, empty for the framework's default);
  // the `src/`-rooted probes below serve a bare `node generate.mjs` only.
  // Start's extension ladder (resolve-entries.ts): `.ts` before `.tsx`.
  const START_ENTRY_EXTS = [".ts", ".js", ".mts", ".mjs", ".tsx", ".jsx"];
  function probeEntry(importName, baseName) {
    try {
      const declared = JSON.parse(readFileSync(pathJoin(root, "package.json"), "utf8")).imports?.[importName];
      if (typeof declared === "string") {
        const p = pathResolve(root, declared);
        if (existsSync(p)) return p;
      }
    } catch {}
    for (const ext of START_ENTRY_EXTS) {
      const p = pathResolve(root, "src/" + baseName + ext);
      if (existsSync(p)) return p;
    }
    return null;
  }
  function routerEntry() {
    if (vars.OJ_ROUTER_ENTRY) return pathResolve(root, vars.OJ_ROUTER_ENTRY);
    return probeEntry("#tanstack-router-entry", "router") ?? pathResolve(root, "src/router.tsx");
  }
  // null = the framework's default entry.
  function startEntry() {
    if (vars.OJ_START_ENTRY !== undefined) {
      return vars.OJ_START_ENTRY ? pathResolve(root, vars.OJ_START_ENTRY) : null;
    }
    return probeEntry("#tanstack-start-entry", "start");
  }

  function importPath(abs) {
    const rel = pathRelative(dirname(pathResolve(root, GENERATED_ROUTE_TREE)), abs)
      .split(sep)
      .join("/");
    return rel.startsWith(".") ? rel : "./" + rel;
  }

  function moduleDeclaration() {
    const start = startEntry();
    return [
      `import type { getRouter } from '${importPath(routerEntry())}'`,
      start
        ? `import type { startInstance } from '${importPath(start)}'`
        : "import type { createStart } from '@tanstack/react-start'",
      "declare module '@tanstack/react-start' {",
      "  interface Register {",
      "    ssr: true",
      "    router: Awaited<ReturnType<typeof getRouter>>",
      ...(start ? ["    config: Awaited<ReturnType<typeof startInstance.getOptions>>"] : []),
      "  }",
      "}",
    ].join("\n");
  }

  const config = getConfig(
    {
      ...Object.fromEntries(Object.entries(OJ_DEFAULTS).filter(([k]) => !(k in configured))),
      ...START_PATHS,
      target: "react",
      // Start's footer: its declare-module block, then the app's own.
      routeTreeFileFooter: [moduleDeclaration(), ...appFooter],
    },
    root,
  );
  const generator = new Generator({ config, root });
  try {
    await generator.run();
  } catch (e) {
    // The app's routes cannot make a tree (two files on one path, a file
    // the generator cannot transform): said to oj apart from every other
    // way this script can fail, so a dev server stays up on it. oj prints
    // what it is told; the script ends without printing it again.
    if (vars.OJ_ROUTE_TREE_ERROR) {
      let told = false;
      try {
        writeFileSync(vars.OJ_ROUTE_TREE_ERROR, String(e?.message ?? e));
        told = true;
      } catch {}
      // A child ends here; a shared engine is told by the throw.
      if (told && !shared) process.exit(1);
    }
    throw e;
  }
  // What Start's generator plugins leave on globalThis for its build
  // plugins (start-router-plugin/generator-plugins): the routes manifest
  // the start-manifest plugin builds the server's manifest from
  // (TSS_ROUTES_MANIFEST) and the paths a prerender discovers
  // (TSS_PRERENDABLE_PATHS). Written as a file; a build's plugin host sets
  // the globals from it.
  if (vars.OJ_ROUTES_MANIFEST) {
    const crawlingResult = await generator.getCrawlingResult();
    if (crawlingResult) {
      const { rootRouteNode, acc } = crawlingResult;
      const routes = {
        __root__: { filePath: rootRouteNode.fullPath, children: acc.routeTree.map((d) => d.routePath) },
        ...Object.fromEntries(
          acc.routeNodes.map((d) => [
            d.routePath,
            { filePath: d.fullPath, children: d.children?.map((child) => child.routePath) },
          ]),
        ),
      };
      const prerenderable = new Set(["/"]);
      for (const route of acc.routeNodes) {
        if (!route.routePath || route.isNonPath === true || route.routePath.includes("$")) continue;
        if (!route.createFileRouteProps?.has("component")) continue;
        prerenderable.add(inferFullPath(route));
      }
      writeFileSync(
        vars.OJ_ROUTES_MANIFEST,
        JSON.stringify({ routes, prerenderable: [...prerenderable].map((path) => ({ path })) }),
      );
    }
  }
  // The client's tree, as Start's `tanstack-start:route-tree-client-plugin`
  // loads it for the client environment: server-only subtrees pruned, no
  // types, header or footer. The client bundles load it in place of the
  // generated tree.
  if (vars.OJ_CLIENT_ROUTE_TREE) {
    const crawlingResult = await generator.getCrawlingResult();
    if (crawlingResult) {
      const prunedAcc = pruneServerOnlySubtrees(crawlingResult);
      const acc = { ...crawlingResult.acc, ...prunedAcc };
      const { routeTreeContent } = generator.buildRouteTree({
        ...crawlingResult,
        acc,
        config: {
          disableTypes: true,
          enableRouteTreeFormatting: false,
          routeTreeFileHeader: [],
          routeTreeFileFooter: [],
        },
      });
      writeFileSync(vars.OJ_CLIENT_ROUTE_TREE, routeTreeContent);
    }
  }
}

// start-plugin-core's pruneServerOnlySubtrees (not in its exports map), as is:
// a route whose only option is `server`, with no child left, leaves the tree.
function pruneServerOnlySubtrees({ rootRouteNode, acc }) {
  const routeNodes = [];
  const routeTree = prune({ ...rootRouteNode, children: acc.routeTree }, routeNodes)?.children || [];
  routeNodes.pop();
  return { routeTree, routeNodes };
}
function prune(node, collectedRouteNodes) {
  const newChildren = [];
  let allChildrenServerOnly = true;
  for (const child of node.children || []) {
    const newChild = prune(child, collectedRouteNodes);
    if (newChild) {
      newChildren.push(newChild);
      allChildrenServerOnly = false;
    }
  }
  if (node.createFileRouteProps?.has("server") && node.createFileRouteProps.size === 1 && allChildrenServerOnly)
    return null;
  collectedRouteNodes.push(node);
  return { ...node, children: newChildren };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) await main();
