// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

// The installed `@tanstack/router-generator` over a list of apps, for
// crates/oj/tests/start_route_tree_installed_parity.rs: one node process
// for every app, each run the way Start's plugin runs the generator
// (start-plugin-core's parseStartConfig: the `tanstackStart()` options'
// `srcDirectory` and `router`, the routes directory and the tree resolved
// under the source directory, `target: "react"`) and the way oj's generate
// script runs it (`autoCodeSplitting` off unless tsr.config.json says,
// `codeSplittingOptions` left to the splitter).
//
//   node generate.mjs <jobs.json> <results.json>
//
// jobs.json: [{ "id", "root", "install" }], the app's root (its vite config
// and sources, `node_modules` linked to the install) and the install's
// root (whose node_modules holds the generator). results.json: one entry
// per job with the inline config the generator was given (its two paths
// relative to the root, so the Rust side can give oj's generator the same
// over its own copy), the version that ran, what the generator logged, and
// the error when it threw.

import { existsSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const { importPkg, makeResolver } = await import(
  path.join(here, "../../../oj_server/src/assets/start/resolve-pkg.mjs")
);

const [jobsPath, resultsPath] = process.argv.slice(2);
const jobs = JSON.parse(readFileSync(jobsPath, "utf8"));

// The object literal `tanstackStart(` is called with, or the one under a
// `tanstackStart:` key (a config package's `defineConfig`): the text from
// its `{` to the matching `}`, strings and comments skipped, evaluated as
// an expression. The apps under test write these options as plain
// literals; one that does not is reported, never guessed at.
function startOptions(configText) {
  const lines = configText.split("\n").filter((l) => !/^\s*\/\//.test(l));
  const text = lines.join("\n");
  const re = /tanstackStart\s*[(:]\s*/g;
  let m;
  while ((m = re.exec(text))) {
    const open = m.index + m[0].length;
    if (text[open] !== "{") continue;
    const close = matchingBrace(text, open);
    if (close < 0) throw new Error("tanstackStart options: unbalanced braces");
    const literal = text.slice(open, close + 1);
    return new Function(`"use strict"; return (${literal});`)();
  }
  return {};
}

function matchingBrace(text, open) {
  let depth = 0;
  for (let i = open; i < text.length; i++) {
    const c = text[i];
    if (c === "'" || c === '"' || c === "`") {
      i = skipString(text, i);
      continue;
    }
    if (c === "/" && text[i + 1] === "/") {
      i = text.indexOf("\n", i);
      if (i < 0) return -1;
      continue;
    }
    if (c === "/" && text[i + 1] === "*") {
      i = text.indexOf("*/", i + 2) + 1;
      if (i < 1) return -1;
      continue;
    }
    if (c === "{" || c === "[" || c === "(") depth++;
    if (c === "}" || c === "]" || c === ")") {
      depth--;
      if (depth === 0) return i;
    }
  }
  return -1;
}

function skipString(text, at) {
  const quote = text[at];
  for (let i = at + 1; i < text.length; i++) {
    if (text[i] === "\\") {
      i++;
      continue;
    }
    if (text[i] === quote) return i;
  }
  return text.length;
}

function viteConfigText(root) {
  for (const name of ["vite.config.ts", "vite.config.mts", "vite.config.js", "vite.config.mjs"]) {
    const p = path.join(root, name);
    if (existsSync(p)) return readFileSync(p, "utf8");
  }
  return "";
}

const generators = new Map();
async function generatorOf(install) {
  if (!generators.has(install)) {
    const pkg = await importPkg(install, "@tanstack/router-generator", [
      "@tanstack/react-router",
      "@tanstack/react-start",
    ]);
    const pkgJson = makeResolver(install)("@tanstack/router-generator/package.json");
    const version = JSON.parse(readFileSync(pkgJson, "utf8")).version;
    generators.set(install, { pkg, version });
  }
  return generators.get(install);
}

// Node's own process warnings (the package's circular import of its chunk
// helper) are not the generator's: kept off the console, as oj's generate
// script keeps them.
process.removeAllListeners("warning");
process.on("warning", (w) => {
  const m = String(w?.message ?? w);
  if (!/replaceRouteChunk|circular dependency|non-existent property/.test(m)) process.stderr.write(m + "\n");
});

const results = [];
for (const job of jobs) {
  const { id, root, install } = job;
  const result = { id, logged: [] };
  results.push(result);
  try {
    const options = startOptions(viteConfigText(root));
    const srcDirectory = options.srcDirectory ?? "src";
    const { codeSplittingOptions: _splitter, ...routerOptions } = options.router ?? {};
    const routesDirectory = path.resolve(root, srcDirectory, routerOptions.routesDirectory ?? "routes");
    const generatedRouteTree = path.resolve(root, srcDirectory, routerOptions.generatedRouteTree ?? "routeTree.gen.ts");
    if (!existsSync(routesDirectory)) {
      result.skipped = `no routes directory at ${path.relative(root, routesDirectory)}`;
      continue;
    }
    let configured = {};
    try {
      configured = JSON.parse(readFileSync(path.join(root, "tsr.config.json"), "utf8"));
    } catch {}
    const inline = {
      ...("autoCodeSplitting" in configured ? {} : { autoCodeSplitting: false }),
      ...routerOptions,
      routesDirectory,
      generatedRouteTree,
      target: "react",
    };
    result.inline = {
      ...inline,
      routesDirectory: path.relative(root, routesDirectory),
      generatedRouteTree: path.relative(root, generatedRouteTree),
    };
    const { pkg, version } = await generatorOf(install);
    result.version = version;
    const logged = result.logged;
    const original = {};
    for (const k of ["log", "debug", "info", "warn", "error"]) {
      original[k] = console[k];
      console[k] = (...args) => {
        logged.push({ level: k, message: args.map((a) => String(a)).join(" ") });
      };
    }
    // The package's config reader ends the process over a retired option
    // (`experimental.enableCodeSplitting`) after saying why on the console:
    // here that is the job's error, the other jobs go on.
    const exit = process.exit;
    process.exit = (code) => {
      const said = logged.filter((l) => l.level === "error").map((l) => l.message);
      throw new Error(said.join("\n") || `the package exited with ${code}`);
    };
    try {
      const config = pkg.getConfig(inline, root);
      const generator = new pkg.Generator({ config, root });
      await generator.run();
    } finally {
      process.exit = exit;
      for (const k of Object.keys(original)) console[k] = original[k];
    }
  } catch (e) {
    result.error = String(e?.message ?? e);
  }
}
writeFileSync(resultsPath, JSON.stringify(results, null, 2));
