import { createHash } from "node:crypto";

import type { Plugin } from "vite";

import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// The client chunk policy of a large app, every rolldown codeSplitting knob
// at once: groups by tag and share count, by minimum size (one met, one not),
// without recursive dependencies, entries-aware with a merge threshold, named
// by a function (most ids declined), tested by a lookahead regexp, ordered by
// priority, and one whose name function reads a closure a plugin's buildEnd
// computed over the module graph (chunk assignment depends on buildEnd having
// run before chunking). Names as functions fold a `~` suffix away; a second
// plugin's outputOptions wrapper names the i18n plugin's virtual data modules
// by group and locale; generateBundle emits nested, unhashed and self-hashed
// assets on the client and removes an orphan worker asset on the server.

const CLOSURE = Symbol.for("closure");

/// The editor body's import closure, keyed by module id, as the closure
/// plugin's buildEnd records it on the client: a static member's depth, or
/// -1 for a module the closure only reaches through a dynamic import.
function closure(): Map<string, number> {
  const g = globalThis as unknown as Record<symbol, Map<string, number>>;
  return (g[CLOSURE] ??= new Map());
}

function inClosure(id: string): boolean {
  return (closure().get(id) ?? -1) >= 0;
}

function closurePlugin(): Plugin {
  return {
    name: "app:closure",
    apply: "build",
    buildStart() {
      closure().clear();
    },
    buildEnd() {
      if (this.environment.config.consumer !== "client") return;
      const ids = [...this.getModuleIds()];
      const seed = ids.find((id) => id.replaceAll("\\", "/").endsWith("/src/editor/body.tsx"));
      if (!seed) this.error("the editor body is not in the client graph");
      const seen = closure();
      const queue: Array<[string, number]> = [[seed, 0]];
      while (queue.length > 0) {
        const [id, depth] = queue.shift()!;
        if ((seen.get(id) ?? -1) >= 0) continue;
        seen.set(id, depth);
        const info = this.getModuleInfo(id);
        for (const next of info?.importedIds ?? []) queue.push([next, depth + 1]);
        // A dynamic edge starts a chunk of its own: recorded, not followed.
        for (const lazy of info?.dynamicallyImportedIds ?? []) if (!seen.has(lazy)) seen.set(lazy, -1);
      }
    },
  };
}

const LOCALES = ["en", "fr"] as const;
const DATA: Record<string, Record<(typeof LOCALES)[number], Record<string, string>>> = {
  strings: { en: { hello: "Hello", bye: "Bye" }, fr: { hello: "Bonjour", bye: "Au revoir" } },
  dates: { en: { short: "MM/DD/YYYY" }, fr: { short: "DD/MM/YYYY" } },
};

/// An i18n plugin: `virtual:data/<group>/<locale>` modules, each written as
/// `assets/data/<group>.<locale>-[hash].js` by wrapping the configured
/// chunkFileNames on the chunk's facade.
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
        chunkFileNames: (chunk) => {
          const facade = chunk.facadeModuleId ?? "";
          if (facade.startsWith(`\0${prefix}`)) {
            const [group, locale] = facade.slice(prefix.length + 1).split("/");
            return `assets/data/${group}.${locale}-[hash].js`;
          }
          return typeof inner === "function" ? inner(chunk) : inner;
        },
      };
    },
  };
}

const GUIDES: Record<string, string> = {
  a: "# Guide A\n\nFirst guide.\n",
  b: "# Guide B\n\nSecond guide.\n",
};
const TEMPLATES: Record<string, object> = {
  welcome: { subject: "Welcome", body: "Hello {{name}}" },
  digest: { subject: "Your digest", body: "{{count}} new items" },
};

/// A content plugin: on the client, assets under nested paths, an unhashed
/// root asset (a service worker) and assets whose names carry a hash the
/// plugin computed; on the server, the worker bundle Vite's worker plugin
/// emits into an asset-emitting environment that reaches a `?worker` import
/// is dropped from the bundle (a server has no use for it), with its map if
/// any.
function contentPlugin(): Plugin {
  return {
    name: "app:content",
    apply: "build",
    generateBundle(_options, bundle) {
      if (this.environment.config.consumer === "server") {
        for (const [fileName, output] of Object.entries(bundle)) {
          if (output.type !== "asset" || !fileName.endsWith(".js")) continue;
          delete bundle[fileName];
          delete bundle[`${fileName}.map`];
        }
        return;
      }
      for (const [slug, text] of Object.entries(GUIDES)) {
        this.emitFile({ type: "asset", fileName: `__content/guides/${slug}.md`, source: text });
      }
      this.emitFile({
        type: "asset",
        fileName: "sw.js",
        source: 'self.addEventListener("install", () => self.skipWaiting());\n',
      });
      for (const [slug, template] of Object.entries(TEMPLATES)) {
        const source = `${JSON.stringify(template, null, 2)}\n`;
        const hash = createHash("sha256").update(source).digest("hex").slice(0, 8);
        this.emitFile({ type: "asset", fileName: `assets/tpl-${slug}-${hash}.json`, source });
      }
    },
  };
}

export default defineConfig({
  resolve: { tsconfigPaths: true },
  environments: {
    client: {
      build: {
        manifest: true,
        rolldownOptions: {
          experimental: { chunkOptimization: { mergeCommonChunks: false } },
          output: {
            chunkFileNames: (chunk) =>
              chunk.name.includes("~") ? `assets/${chunk.name.split("~")[0]}-[hash].js` : "assets/[name]-[hash].js",
            assetFileNames: (asset) => {
              const name = asset.names[0] ?? "";
              return name.endsWith(".css") && name.includes("~")
                ? `assets/${name.split("~")[0]}-[hash][extname]`
                : "assets/[name]-[hash][extname]";
            },
            codeSplitting: {
              groups: [
                // Every package but the router's, by a lookahead.
                { name: "vendor", test: /[\\/]node_modules[\\/](?!@tanstack[\\/])/, priority: 100 },
                // The router's packages alone: the app modules its client
                // entry reaches stay with the app.
                {
                  name: "framework",
                  test: /[\\/]node_modules[\\/]@tanstack[\\/]/,
                  includeDependenciesRecursively: false,
                  priority: 90,
                },
                // A vendored directory large enough for its minimum size,
                // and one that never reaches its own.
                { name: "vendor-parsing", test: /[\\/]vendor[\\/]parsing[\\/]/, minSize: 200, priority: 80 },
                { name: "vendor-shapes", test: /[\\/]vendor[\\/]shapes[\\/]/, minSize: 1 << 20, priority: 80 },
                // The editor's plugins without what they import.
                {
                  name: "editor-plugins",
                  test: /[\\/]editor[\\/]plugins[\\/]/,
                  includeDependenciesRecursively: false,
                  priority: 70,
                },
                // A name function declining every id but the text helpers
                // (and the sheet one of them imports).
                {
                  name: (id: string) =>
                    /[\\/]src[\\/]lib[\\/](format|markdown)\.(ts|css)$/.test(id) ? "lib~text" : undefined,
                  debugName: "lib-text",
                  priority: 65,
                },
                // UI components split by the set of entries using them.
                {
                  name: "ui",
                  test: /[\\/]src[\\/]ui[\\/]/,
                  entriesAware: true,
                  entriesAwareMergeThreshold: 256,
                  priority: 60,
                },
                { name: "app-shared", tags: ["$initial"], minShareCount: 2, priority: 50 },
                // What the editor body's static closure reaches outside the
                // editor's own directory and the groups above (the vendored
                // shapes, the id helper and its worker): a group the closure
                // plugin's buildEnd defines, ahead of the editor's group,
                // whose recursive dependencies would otherwise take them.
                {
                  name: (id: string) =>
                    inClosure(id) && !id.startsWith("\0") && !/[\\/]src[\\/]editor[\\/]/.test(id)
                      ? "lazy~editor"
                      : undefined,
                  debugName: "lazy-editor",
                  priority: 45,
                },
                // The editor's own modules, its plugins excepted.
                { name: "editor-core", test: /[\\/]editor[\\/](?!plugins[\\/])/, priority: 40 },
              ],
            },
          },
        },
      },
    },
    // The server emits its assets too, as an app serving them from one
    // place sets it: that is what puts the client's worker bundle into the
    // server bundle, for the content plugin to drop.
    ssr: { build: { manifest: true, emitAssets: true } },
  },
  plugins: [
    closurePlugin(),
    dataPlugin(),
    contentPlugin(),
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
