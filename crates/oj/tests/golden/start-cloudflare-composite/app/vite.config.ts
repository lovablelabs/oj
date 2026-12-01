import { spawn } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";

import type { Plugin, PluginOption, ResolvedConfig } from "vite";

import { transformAsync } from "@babel/core";
import { cloudflare } from "@cloudflare/vite-plugin";
import mdx from "@mdx-js/rollup";
import stylexBabel from "@stylexjs/babel-plugin";
import stylex from "@stylexjs/unplugin";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";
import svgr from "vite-plugin-svgr";

// The shape of a large app's build in one Start app on a Worker, each piece
// a mechanism of the app's own config that a change to oj could break with
// no golden to notice. Beside the start-cloudflare-stylex app's StyleX library
// and app sides, its dependency fonts, server functions and pure CSS chunk:
//
// - StyleX compiled by a plugin of the config's own, in place of the package's
//   plugin, whose generateBundle appends the rules to the globals sheet and
//   re-emits it under a new hash (`emitFile` with a name, `getFileName`),
//   rewrites every chunk's code and `importedCss`/`importedAssets` (a Set or
//   an array), other assets' text and deletes the old entry, as a compiler
//   plugin over an external compiler does; a post plugin repoints what still
//   names the vanished sheet, in every environment. The config probes an
//   instance of the package for hooks and lists it as it is when it has none.
// - A pre resolveId with an object filter replacing an installed package by a
//   virtual module, in both bundles; ssr-only post transforms replacing a
//   dependency (resolved in buildStart with skipSelf) and a browser-only
//   module by stubs built from `this.parse`, and an `ssr: false` route's split
//   payload (`?tsr-split`) by a throwing stub, with a buildEnd tripwire; a
//   generateBundle pruning the Worker's orphan `.js` assets (a worker bundle
//   emitted as an asset) with their maps, and nothing else.
// - Serve-only plugins (by `apply: "serve"`, by a function of the command,
//   by a preview hook alone) that must not run, a `false` entry and a nested
//   plugin array the config lists unspread.
// - Virtual data modules a name function groups, twin chunk groups over one
//   directory where the first carries the `$initial` tag, and the data
//   plugin's outputOptions wrapper naming the chunks that hold its modules.
// - A pre transform whose output differs per environment (MDX frontmatter),
//   a client generateBundle listing every chunk's module ids, and the server's
//   transform of Start's manifest module writing the routes' preloads and
//   asset counts beside the client output: the manifest module's content,
//   otherwise compared by presence.
// - A child process of buildStart (`node` on PATH, as the e2e jobs have it)
//   writing a module the routes import, a
//   PostCSS config with a plugin of its own and no Tailwind, an `?inline`
//   sheet with an `@import`, an SVG as a component (svgr over a directory),
//   a URL and text, a renamed public directory with an `.assetsignore`, a
//   regex alias to a file inside a dependency, a Worker with a service
//   binding and vars the guard reads from wrangler.json at writeBundle.

const root = import.meta.dirname;
const require = createRequire(import.meta.url);
const CSS_TARGET = /(^|\/)globals-[\w-]+\.css$/;
const MANIFEST_ID = "tanstack-start-manifest:v";
const MANIFEST_HEAD = "export const tsrStartManifest = () => (";
const uiDir = `${root}/ui/`;

type Side = "ui" | "app";
type Rule = [string, { constKey?: string; constVal?: unknown }, number];

// ── StyleX: the config's own compiler over the globals sheet ────────────────

function compilerOptions(side: Side) {
  return {
    dev: false,
    runtimeInjection: false,
    styleResolution: "application-order" as const,
    enableLogicalStylesPolyfill: false,
    treeshakeCompensation: true,
    unstable_moduleResolution: { type: "commonJS" as const, rootDir: root },
    aliases: { "@ui/*": [path.join(root, "ui/*")], "@app/*": [path.join(root, "src/*")] },
    classNamePrefix: side,
  };
}

function layers(side: Side) {
  return { prefix: `components.stylex.${side}`, before: ["theme", "base"], after: ["utilities"] };
}

const isConstant = ([, rule]: Rule) => rule?.constKey != null && rule?.constVal != null;

function ownCompiler(): Plugin {
  const compiled = new Map<string, { side: Side; rules: Rule[] }>();
  return {
    name: "app:stylex-compiler",
    enforce: "pre",
    async transform(code, id) {
      const file = id.split("?")[0];
      if (!/\.[jt]sx?$/.test(file) || file.includes("/node_modules/") || !code.includes("@stylexjs/stylex")) {
        return null;
      }
      const side: Side = file.startsWith(uiDir) ? "ui" : "app";
      const result = await transformAsync(code, {
        filename: file,
        babelrc: false,
        configFile: false,
        sourceMaps: true,
        parserOpts: { plugins: ["typescript", "jsx"] },
        plugins: [[stylexBabel, compilerOptions(side)]],
      });
      const rules = ((result?.metadata as { stylex?: Rule[] } | undefined)?.stylex ?? []) as Rule[];
      if (rules.length > 0) compiled.set(file, { side, rules });
      else compiled.delete(file);
      return result?.code == null ? null : { code: result.code, map: result.map ?? null };
    },
    // The sides' rules join the globals sheet where the bundle holds it, and
    // the sheet is re-emitted under its new content's hash: every chunk that
    // named the old file, its metadata and the other assets' text follow,
    // and the old entry goes.
    generateBundle(_options, bundle) {
      const old = Object.keys(bundle).find((file) => CSS_TARGET.test(file) && bundle[file].type === "asset");
      if (!old) return;
      const sheet = bundle[old];
      if (sheet.type !== "asset") return;
      const all = [...compiled.values()];
      const css = (["ui", "app"] as const)
        .map((side) =>
          stylexBabel.processStylexRules(
            all.flatMap(({ side: own, rules }) => (own === side ? rules : rules.filter(isConstant))),
            { useLayers: layers(side) },
          ),
        )
        .filter(Boolean)
        .join("\n");
      const source = `${String(sheet.source)}\n${css}\n`;
      // Every custom property the sheet reads is declared by it or set inline
      // by a dynamic style (a `"--name"` key in a chunk).
      const declared = new Set([...source.matchAll(/(--[\w-]+)\s*:/g)].map((m) => m[1]));
      for (const output of Object.values(bundle)) {
        if (output.type === "chunk") for (const m of output.code.matchAll(/"(--[\w-]+)"/g)) declared.add(m[1]);
      }
      const undeclared = [...new Set([...source.matchAll(/var\((--[\w-]+)/g)].map((m) => m[1]))]
        .filter((name) => !declared.has(name))
        .sort();
      if (undeclared.length > 0)
        throw new Error(`the sheet reads undeclared custom properties: ${undeclared.join(", ")}`);
      const next = this.getFileName(this.emitFile({ type: "asset", name: "globals.css", source }));
      for (const output of Object.values(bundle)) {
        if (output.type === "chunk") {
          if (output.code.includes(old)) output.code = output.code.split(old).join(next);
          const meta = output.viteMetadata as
            | { importedCss?: Set<string> | string[]; importedAssets?: Set<string> | string[] }
            | undefined;
          for (const key of ["importedCss", "importedAssets"] as const) {
            const names = meta?.[key];
            if (!names) continue;
            if (names instanceof Set) {
              if (names.delete(old)) names.add(next);
            } else {
              const at = names.indexOf(old);
              if (at >= 0) names[at] = next;
            }
          }
        } else if (output.fileName !== next && typeof output.source === "string" && output.source.includes(old)) {
          output.source = output.source.split(old).join(next);
        }
      }
      delete bundle[old];
    },
    // The hooks a compiler plugin over an external process has for its
    // lifetime, here with nothing to end.
    buildEnd() {},
    closeBundle() {},
    closeWatcher() {},
  };
}

// A post plugin in every environment: a chunk still naming a globals sheet
// the bundle no longer holds (re-emitted under a new hash) is repointed to
// the one it does.
function repointSheetAssets(): Plugin {
  return {
    name: "app:stylex-asset-imports",
    apply: "build",
    enforce: "post",
    generateBundle(_options, bundle) {
      const sheet = Object.keys(bundle).find((file) => CSS_TARGET.test(file));
      if (!sheet) return;
      for (const output of Object.values(bundle)) {
        if (output.type !== "chunk") continue;
        for (const key of ["importedCss", "importedAssets"] as const) {
          const names = output.viteMetadata?.[key];
          if (!names) continue;
          for (const file of [...names]) {
            if (file !== sheet && CSS_TARGET.test(file) && !(file in bundle)) {
              names.delete(file);
              names.add(sheet);
            }
          }
        }
      }
    },
  };
}

function stylexPlugins(): Plugin[] {
  const probe = stylex.vite(compilerOptions("app")) as Plugin;
  if (typeof probe.transform !== "function") return [probe, repointSheetAssets()];
  return [ownCompiler(), repointSheetAssets()];
}

// ── Stubs: a package replaced in both bundles, dependencies in the server's ──

const recorderStub: Plugin = {
  name: "app:recorder-stub",
  apply: "build",
  enforce: "pre",
  resolveId: {
    filter: { id: /^clsx$/ },
    handler() {
      return "\0clsx-stub";
    },
  },
  load: {
    filter: { id: /^\0clsx-stub$/ },
    handler() {
      return [
        "export function clsx(...args) { return args.flat().filter(Boolean).join(' '); }",
        "export default clsx;",
      ].join("\n");
    },
  },
};

/** The export names of a module, from its AST. */
function exportNames(ast: ReturnType<Plugin["parse"] extends (...a: never[]) => infer R ? () => R : never>) {
  const names = new Set<string>();
  let hasDefault = false;
  for (const node of (ast as { body: Array<Record<string, unknown>> }).body) {
    if (node.type === "ExportDefaultDeclaration") hasDefault = true;
    if (node.type !== "ExportNamedDeclaration") continue;
    const declaration = node.declaration as Record<string, unknown> | null;
    if (declaration) {
      const id = declaration.id as { name: string } | undefined;
      if (id) names.add(id.name);
      for (const d of (declaration.declarations as Array<{ id: { type: string; name: string } }> | undefined) ?? []) {
        if (d.id.type === "Identifier") names.add(d.id.name);
      }
    }
    for (const s of (node.specifiers as Array<{ exported: { type: string; name?: string; value?: string } }>) ?? []) {
      const exported = s.exported.type === "Identifier" ? s.exported.name : s.exported.value;
      if (exported && exported !== "default") names.add(exported);
      if (exported === "default") hasDefault = true;
    }
  }
  return { names: [...names].sort(), hasDefault };
}

function stubModule(label: string, names: string[], hasDefault: boolean): string {
  return [
    `const stub = () => { throw new Error(${JSON.stringify(`browser-only: ${label}`)}); };`,
    ...names.map((name) => `export const ${name} = stub;`),
    hasDefault ? "export default stub;" : "",
  ].join("\n");
}

function ssrStubScopes(): Plugin {
  const files = new Set<string>();
  return {
    name: "app:ssr-stub-scopes",
    enforce: "post",
    applyToEnvironment: (environment) => environment.name === "ssr",
    async buildStart() {
      const resolved = await this.resolve("zod", undefined, { skipSelf: true });
      if (resolved) files.add(resolved.id.split("?")[0]);
    },
    transform(code, id) {
      const file = id.split("?")[0];
      if (!files.has(file) && !file.startsWith(`${root}/src/lib/browser-only/`)) return;
      const { names, hasDefault } = exportNames(this.parse(code));
      return { code: stubModule(path.basename(file), names, hasDefault), map: null };
    },
    // A worker bundle an asset-emitting server environment holds as an
    // asset (a `.js` file, with its map) has no use in the Worker; a chunk's
    // own map is a chunk's, not an asset's, and stays.
    generateBundle(_options, bundle) {
      for (const [fileName, output] of Object.entries(bundle)) {
        if (output.type !== "asset" || !fileName.endsWith(".js")) continue;
        delete bundle[fileName];
        delete bundle[`${fileName}.map`];
      }
    },
  };
}

function ssrRoutePayloadStubs(): Plugin {
  const payloads = new Set(["component", "errorComponent", "notFoundComponent", "pendingComponent"]);
  let count = 0;
  return {
    name: "app:ssr-route-payload-stubs",
    apply: "build",
    enforce: "post",
    applyToEnvironment: (environment) => environment.name === "ssr",
    transform(code, id) {
      if (!id.includes("tsr-split")) return;
      const [file, query = ""] = id.split("?");
      if (!file.endsWith("/src/routes/widget.tsx")) return;
      const nodes = new URLSearchParams(query).get("tsr-split")?.split("---") ?? [];
      if (nodes.length === 0 || !nodes.every((node) => payloads.has(node))) return;
      const { names, hasDefault } = exportNames(this.parse(code));
      count++;
      return { code: stubModule(`${path.basename(file)} ${nodes.join("+")}`, names, hasDefault), map: null };
    },
    buildEnd(error) {
      if (!error && count === 0) throw new Error("no split payload of the client-only route reached the server build");
    },
  };
}

// ── Plugins the build must not run, a nested list, a `false` entry ──────────

const serveOnly: PluginOption[] = [
  {
    name: "app:dev-flag",
    apply: "serve",
    config() {
      process.env.VITE_DEV_SERVER = "true";
      return { define: { __SERVE_ONLY__: '"serve"' } };
    },
  },
  {
    name: "app:by-command",
    apply: (_config, env) => env.command === "serve",
    transform(code) {
      return code.includes("__BUILD_TAG__") ? { code: code.replace("__BUILD_TAG__", '"serve"'), map: null } : null;
    },
  },
  {
    name: "app:preview-only",
    configurePreviewServer() {},
  },
];

const buildTag: Plugin = {
  name: "app:build-tag",
  apply: "build",
  transform(code, id) {
    if (!id.includes("/src/") || !code.includes("__BUILD_TAG__")) return;
    return { code: code.replaceAll("__BUILD_TAG__", '"build"'), map: null };
  },
};

// ── Virtual data modules, grouped by a name function ────────────────────────

const LOCALES = ["en", "fr"] as const;
const DATA: Record<string, Record<(typeof LOCALES)[number], Record<string, string>>> = {
  strings: { en: { hello: "Hello", bye: "Bye" }, fr: { hello: "Bonjour", bye: "Au revoir" } },
  dates: { en: { short: "MM/DD/YYYY" }, fr: { short: "DD/MM/YYYY" } },
};

function dataPlugin(): Plugin {
  const prefix = "virtual:data/";
  return {
    name: "app:data",
    resolveId(id) {
      if (id.startsWith(prefix)) return `\0${id}`;
    },
    load(id) {
      if (!id.startsWith(`\0${prefix}`)) return;
      const [group, locale] = id.slice(prefix.length + 1).split("/");
      const entries = DATA[group]?.[locale as (typeof LOCALES)[number]];
      if (!entries) this.error(`no data for ${group}/${locale}`);
      return `export default ${JSON.stringify({ group, locale, entries })};`;
    },
    outputOptions(options) {
      if (this.environment.config.consumer !== "client") return;
      const inner = options.chunkFileNames ?? "assets/[name]-[hash].js";
      return {
        ...options,
        // The chunks holding its modules (a group's chunk has no facade),
        // named under `assets/data/` after the groups they hold.
        chunkFileNames: (chunk) => {
          const groups = chunk.moduleIds
            .filter((id) => id.startsWith(`\0${prefix}`))
            .map((id) => id.slice(prefix.length + 1).split("/")[0]);
          if (groups.length > 0) return `assets/data/${[...new Set(groups)].sort().join("+")}-[hash].js`;
          return typeof inner === "function" ? inner(chunk) : inner;
        },
      };
    },
  };
}

// ── Per-environment transform, the client's module ids, the manifest's shape ─

const mdxFrontmatter: Plugin = {
  name: "app:mdx-frontmatter",
  enforce: "pre",
  transform(code, id) {
    if (!id.endsWith(".mdx")) return;
    const side = this.environment.name === "client" ? "client" : "server";
    const words = code.split(/\s+/).filter(Boolean).length;
    return { code: `${code}\nexport const frontmatter = ${JSON.stringify({ side, words })};\n`, map: null };
  },
};

const modulesReport: Plugin = {
  name: "app:modules-report",
  apply: "build",
  applyToEnvironment: (environment) => environment.name === "client",
  generateBundle(_options, bundle) {
    const chunks = Object.values(bundle)
      .filter((output) => output.type === "chunk")
      .map((chunk) => ({ file: chunk.fileName, modules: Object.keys(chunk.modules).sort() }))
      .sort((a, b) => a.file.localeCompare(b.file));
    this.emitFile({ type: "asset", fileName: "modules.json", source: `${JSON.stringify(chunks, null, 2)}\n` });
  },
};

function manifestShape(): Plugin {
  let clientOutDir = "";
  let shape: Record<string, { preloads: string[]; assets: number }> | null = null;
  return {
    name: "app:manifest-shape",
    apply: "build",
    applyToEnvironment: (environment) => environment.name === "ssr",
    configResolved(config: ResolvedConfig) {
      clientOutDir = path.resolve(config.root, config.environments.client.build.outDir);
    },
    transform(code, id) {
      if (!id.endsWith(MANIFEST_ID) || !code.startsWith(MANIFEST_HEAD)) return;
      const body = code.replace(MANIFEST_HEAD, "return (").replace(/;\s*$/, "");
      const manifest = new Function(body)() as {
        routes: Record<string, { preloads?: string[]; assets?: unknown[] }>;
      };
      shape = Object.fromEntries(
        Object.entries(manifest.routes)
          .sort(([a], [b]) => a.localeCompare(b))
          .map(([routeId, route]) => [
            routeId,
            { preloads: [...(route.preloads ?? [])].sort(), assets: (route.assets ?? []).length },
          ]),
      );
      return null;
    },
    writeBundle() {
      if (!shape) throw new Error("the server build transformed no Start manifest module");
      writeFileSync(path.join(clientOutDir, "manifest-shape.json"), `${JSON.stringify(shape, null, 2)}\n`);
    },
  };
}

// ── A child process of the build, the Worker's guards ───────────────────────

function catalogPlugin(): Plugin {
  const file = path.join(root, "src/generated/catalog.json");
  const script =
    'require("node:fs").writeFileSync(process.argv[1], JSON.stringify({ items: ["alpha", "beta", "gamma"], by: "a child process" }) + "\\n")';
  return {
    name: "app:catalog",
    apply: "build",
    enforce: "pre",
    async buildStart() {
      mkdirSync(path.dirname(file), { recursive: true });
      await new Promise<void>((resolve, reject) => {
        const child = spawn("node", ["-e", script, file], { stdio: "inherit" });
        child.once("error", reject);
        child.once("close", (code) =>
          code === 0 ? resolve() : reject(new Error(`the catalog's child exited ${code}`)),
        );
      });
    },
  };
}

function guards(): Plugin {
  let serverOutDir = "";
  return {
    name: "app:guards",
    apply: "build",
    enforce: "post",
    applyToEnvironment: (environment) => environment.name === "ssr",
    configResolved(config: ResolvedConfig) {
      serverOutDir = path.resolve(config.root, config.environments.ssr.build.outDir);
    },
    writeBundle() {
      const file = path.join(serverOutDir, "wrangler.json");
      const config = JSON.parse(readFileSync(file, "utf8")) as {
        vars?: Record<string, unknown>;
        services?: Array<{ binding: string }>;
      };
      for (const key of ["EDITION", "VITE_PUBLIC_FLAG"]) {
        if (!(key in (config.vars ?? {}))) throw new Error(`wrangler.json lacks vars.${key}`);
      }
      if (!config.services?.some((service) => service.binding === "PRIMARY")) {
        throw new Error("wrangler.json lacks the PRIMARY service binding");
      }
      if (!existsSync(path.join(serverOutDir, ".dev.vars"))) throw new Error("no .dev.vars beside the Worker");
    },
  };
}

export default defineConfig({
  publicDir: "static",
  resolve: {
    tsconfigPaths: true,
    alias: [{ find: /^debug$/, replacement: require.resolve("debug/src/browser.js") }],
  },
  // The globals sheet is small: under the default inline limit, its `?url`
  // would be a data URL, and the compiled rules would have no sheet to join.
  build: { manifest: true, assetsInlineLimit: 0 },
  environments: {
    client: {
      build: {
        manifest: true,
        rolldownOptions: {
          experimental: { chunkOptimization: { mergeCommonChunks: false } },
          output: {
            codeSplitting: {
              groups: [
                {
                  name: (id: string) => {
                    const match = /^\0virtual:data\/(\w+)\//.exec(id);
                    return match ? `data-fn/${match[1]}` : undefined;
                  },
                  priority: 200,
                },
                { name: "vendor", test: /[\\/]node_modules[\\/](?!@tanstack[\\/])/, priority: 100 },
                { name: "vendor-ui-eager", test: /[\\/]vendor[\\/]ui[\\/]/, tags: ["$initial"], priority: 85 },
                { name: "vendor-ui-lazy", test: /[\\/]vendor[\\/]ui[\\/]/, priority: 84 },
                { name: "app-shared", tags: ["$initial"], minShareCount: 2, priority: 50 },
              ],
            },
          },
        },
      },
    },
    ssr: { build: { manifest: true } },
  },
  plugins: [
    cloudflare({
      viteEnvironment: { name: "ssr" },
      config: (c) => ({ vars: { ...c.vars, VITE_PUBLIC_FLAG: "1" } }),
    }),
    ...stylexPlugins(),
    recorderStub,
    process.env.APP_NEVER_SET === "1" && dataPlugin(),
    [ssrStubScopes(), ssrRoutePayloadStubs()],
    ...serveOnly,
    buildTag,
    dataPlugin(),
    mdxFrontmatter,
    { enforce: "pre", ...mdx() },
    modulesReport,
    manifestShape(),
    catalogPlugin(),
    guards(),
    svgr({ include: ["src/**/*.svg"], svgrOptions: { exportType: "default" } }),
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
