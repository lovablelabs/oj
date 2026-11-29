import { cloudflare } from "@cloudflare/vite-plugin";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { defineConfig, type Plugin, type ResolvedConfig } from "vite";

// A TanStack Start app on the Cloudflare plugin as a large app sets it up: the
// Worker is the app's own `server-entry.ts` (wrangler's `main`), a var added
// through the plugin's config customizer, a manifest and hidden maps for both
// environments, a browser target list, a flag `define` sets per environment
// that gates a browser-only import out of the Worker, a `public/` with an
// `.assetsignore` the plugin extends, and the app's own build plugins: one
// renaming a blocked word in every output name of both environments, one
// guarding the Worker's chunk sizes and its written wrangler.json, one walking
// the Worker's chunk graph to keep browser-only modules out of it. No
// prerender; Vite's default minifier (esbuild rejects the Worker's target).

/** The Start chunk's name with a word URL filters block renamed. */
const neutral = (name: string) => name.replace(/tracking/g, "x");

/** `[name]` in a file-name pattern (a string or a function) renamed. */
function renamed<T extends { name?: string; names?: string[] }>(
  pattern: string | ((info: T) => string) | undefined,
  fallback: string,
): (info: T) => string {
  return (info) => {
    const text = typeof pattern === "function" ? pattern(info) : (pattern ?? fallback);
    // An asset's `[name]` is its first name without the extension.
    const name = info.names ? (info.names[0] ?? "").replace(/\.[^.]+$/, "") : (info.name ?? "");
    return text.includes("[name]") ? text.replace("[name]", neutral(name)) : text;
  };
}

function appPlugins(): Plugin[] {
  let serverOutDir = "";
  const workerCeiling = 4 * 1024 * 1024;
  return [
    {
      name: "app:guards",
      apply: "build",
      enforce: "post",
      applyToEnvironment: (environment) => environment.name === "client" || environment.name === "ssr",
      configResolved(config: ResolvedConfig) {
        serverOutDir = path.resolve(config.root, config.environments.ssr.build.outDir);
      },
      outputOptions(options) {
        return {
          ...options,
          assetFileNames: renamed(options.assetFileNames, "assets/[name]-[hash][extname]"),
          chunkFileNames: renamed(options.chunkFileNames, "assets/[name]-[hash].js"),
          entryFileNames: renamed(options.entryFileNames, "assets/[name]-[hash].js"),
        };
      },
      generateBundle(_options, bundle) {
        if (this.environment.name !== "ssr") return;
        for (const output of Object.values(bundle)) {
          if (output.type === "chunk" && output.code.length > workerCeiling) {
            throw new Error(`${output.fileName} is ${output.code.length} bytes, over the Worker ceiling`);
          }
        }
      },
      closeBundle() {
        // A failed write leaves no wrangler.json; its own error is the one to
        // surface (closeBundle runs from the write's finally).
        const file = path.join(serverOutDir, "wrangler.json");
        if (this.environment.name !== "ssr" || !existsSync(file)) return;
        const config = JSON.parse(readFileSync(file, "utf8")) as { vars?: Record<string, unknown> };
        for (const key of ["EDITION", "VITE_PUBLIC_FLAG"]) {
          if (!(key in (config.vars ?? {}))) throw new Error(`wrangler.json lacks vars.${key}`);
        }
      },
    },
    {
      name: "app:worker-graph",
      apply: "build",
      applyToEnvironment: (environment) => environment.name === "ssr",
      generateBundle(_options, bundle) {
        const chunks = Object.values(bundle).filter((o) => o.type === "chunk");
        const byFile = new Map(chunks.map((c) => [c.fileName, c]));
        const seen = new Set<string>();
        const stack = chunks.filter((c) => c.isEntry).map((c) => c.fileName);
        while (stack.length) {
          const file = stack.pop()!;
          if (seen.has(file)) continue;
          seen.add(file);
          const chunk = byFile.get(file);
          if (chunk) stack.push(...chunk.imports, ...chunk.dynamicImports);
        }
        // `imports` names externals too (`cloudflare:workers`): only chunks are read.
        for (const file of seen) {
          for (const id of byFile.get(file)?.moduleIds ?? []) {
            if (id.endsWith("/src/lib/client-only.ts")) {
              throw new Error(`${file} reaches the browser-only module ${id}`);
            }
          }
        }
      },
    },
  ];
}

export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { sourcemap: "hidden" },
  define: { "globalThis.__SSR__": "false" },
  environments: {
    client: {
      build: {
        manifest: true,
        target: ["chrome111", "edge111", "firefox114", "safari16.4", "ios16.4"],
      },
    },
    ssr: { define: { "globalThis.__SSR__": "true" }, build: { manifest: true } },
  },
  plugins: [
    cloudflare({
      viteEnvironment: { name: "ssr" },
      config: (c) => ({ vars: { ...c.vars, VITE_PUBLIC_FLAG: "1" } }),
    }),
    ...appPlugins(),
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
