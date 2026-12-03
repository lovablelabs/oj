// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim
//
// The source-tagging plugin's Tailwind theme (oj_server's source_tagging):
// the resolved theme of the app at `root`, written to
// src/tailwind.config.lov.json as the plugin writes it. Tailwind v4 first: a
// CSS entry that imports tailwindcss, read by the app's @tailwindcss/node,
// the theme namespaces with their `var()`s resolved from `:root`. Else v3:
// tailwind.config.ts bundled by esbuild, resolved by tailwindcss/resolveConfig,
// both from the plugin's `package` (its dependencies) or the app. `run`
// returns { wrote } (null when the app has neither) or { error }.
import { existsSync } from "node:fs";
import fs from "node:fs/promises";
import { createRequire } from "node:module";
import path from "node:path";
import { pathToFileURL } from "node:url";

const V4_CSS_CANDIDATES = ["src/styles.css", "src/index.css", "src/globals.css", "src/app.css"];

const V4_NAMESPACES = {
  colors: "--color",
  screens: "--breakpoint",
  spacing: "--spacing",
  borderRadius: "--radius",
  fontFamily: "--font",
  opacity: "--opacity",
};

// The plugin resolves its tools from its own package (esbuild and tailwindcss
// are its dependencies; @tailwindcss/node an optional peer), so that comes
// first, then the app itself.
let anchors = [];
function setAnchors(root, pkg) {
  const candidates = [pkg && path.join(root, "node_modules", pkg, "package.json"), path.join(root, "package.json")];
  anchors = candidates.filter((anchor) => anchor && existsSync(anchor)).map((anchor) => createRequire(anchor));
}

function requirers() {
  return anchors;
}

function resolveFrom(root, spec) {
  for (const req of requirers(root)) {
    try {
      return req.resolve(spec);
    } catch {
      // Not from here; the next anchor may have it.
    }
  }
  return null;
}

async function importFrom(root, spec) {
  const resolved = resolveFrom(root, spec);
  return resolved ? import(pathToFileURL(resolved).href) : null;
}

function requireFrom(root, spec) {
  for (const req of requirers(root)) {
    try {
      return req(spec);
    } catch (e) {
      if (e && e.code !== "MODULE_NOT_FOUND") throw e;
    }
  }
  return null;
}

async function findV4CssEntry(root) {
  for (const candidate of V4_CSS_CANDIDATES) {
    const abs = path.resolve(root, candidate);
    try {
      const contents = await fs.readFile(abs, "utf8");
      if (/@import\s+["']tailwindcss/.test(contents)) return abs;
    } catch {
      // Not there; the next candidate may be.
    }
  }
  return null;
}

// v4's `@theme inline { --color-primary: var(--primary) }` with
// `:root { --primary: oklch(...) }` leaves the namespace values as var()
// references; an editor's color picker wants the values, so `:root` is read
// and substituted. Scoped to the common shape, as the plugin's is.
export function parseRootVars(css) {
  const vars = {};
  const rootMatch = css.match(/:root\s*\{([^}]*)\}/s);
  if (!rootMatch) return vars;
  for (const decl of rootMatch[1].split(";")) {
    const trimmed = decl.trim();
    if (!trimmed.startsWith("--")) continue;
    const colon = trimmed.indexOf(":");
    if (colon === -1) continue;
    const key = trimmed.slice(0, colon).trim();
    const value = trimmed.slice(colon + 1).trim();
    if (key && value) vars[key] = value;
  }
  return vars;
}

export function resolveVars(value, rootVars, depth = 0) {
  if (depth > 8) return value;
  return value.replace(/var\(\s*(--[\w-]+)(?:\s*,\s*([^)]+))?\s*\)/g, (match, name, fallback) => {
    const resolved = rootVars[name];
    if (resolved !== undefined) return resolveVars(resolved, rootVars, depth + 1);
    return fallback ?? match;
  });
}

async function generateV4Config(cssEntry, outfile, load) {
  const css = await fs.readFile(cssEntry, "utf8");
  const ds = await load(css, { base: path.dirname(cssEntry) });
  const rootVars = parseRootVars(css);
  const theme = {};
  for (const [configKey, namespace] of Object.entries(V4_NAMESPACES)) {
    const entries = {};
    for (const [key, rawValue] of ds.theme.namespace(namespace)) {
      if (key === null) continue;
      entries[key] = resolveVars(rawValue, rootVars);
    }
    theme[configKey] = entries;
  }
  await fs.mkdir(path.dirname(outfile), { recursive: true });
  await fs.writeFile(outfile, JSON.stringify({ theme }, null, 2));
}

async function generateV3Config(root, configFile, outfile) {
  const esbuild = await importFrom(root, "esbuild");
  if (!esbuild) throw new Error("esbuild is not installed (the plugin's dependency)");
  // Bundled beside the config, so its relative imports resolve as they do for
  // the plugin; removed once imported.
  const intermediate = path.resolve(root, "./.lov.tailwind.config.js");
  await esbuild.build({
    entryPoints: [configFile],
    outfile: intermediate,
    bundle: true,
    format: "esm",
    banner: {
      js: 'import { createRequire } from "module"; const require = createRequire(import.meta.url);',
    },
  });
  try {
    const userConfig = await import(pathToFileURL(intermediate).href + "?update=" + Date.now());
    if (!userConfig || !userConfig.default) throw new Error("Invalid Tailwind config structure");
    const resolveConfigModule = requireFrom(root, "tailwindcss/resolveConfig.js");
    if (!resolveConfigModule) throw new Error("tailwindcss/resolveConfig.js is not installed");
    const resolveConfig = resolveConfigModule.default ?? resolveConfigModule;
    await fs.mkdir(path.dirname(outfile), { recursive: true });
    await fs.writeFile(outfile, JSON.stringify(resolveConfig(userConfig.default), null, 2));
  } finally {
    await fs.unlink(intermediate).catch(() => {});
  }
}

export async function run({ root, package: pkg }) {
  const outfile = path.resolve(root, "./src/tailwind.config.lov.json");
  setAnchors(root, pkg);
  try {
    const cssEntry = await findV4CssEntry(root);
    if (cssEntry) {
      const tailwindNode = await importFrom(root, "@tailwindcss/node");
      const load = tailwindNode && tailwindNode.__unstable__loadDesignSystem;
      if (typeof load === "function") {
        await generateV4Config(cssEntry, outfile, load);
        return { wrote: outfile };
      }
    }
    const v3ConfigFile = path.resolve(root, "./tailwind.config.ts");
    if (!existsSync(v3ConfigFile)) return { wrote: null };
    await generateV3Config(root, v3ConfigFile, outfile);
    return { wrote: outfile };
  } catch (e) {
    return { error: String((e && e.stack) || e) };
  }
}
