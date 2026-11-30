import { createHash } from "node:crypto";
import { mkdirSync, writeFileSync } from "node:fs";
import path from "node:path";

import type { Plugin, ResolvedConfig } from "vite";

import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// Plugins that run the app's own Vite inside the build, as a service-worker
// plugin, a host-script plugin and a content plugin do: two nested
// `build()`s of a source file into a minified IIFE (one emitted as an
// unhashed root asset, one as a hashed asset whose URL a virtual module
// exports, bundled in each environment), and a nested `createServer()` in
// the client's closeBundle that `ssrLoadModule`s a server module and writes
// what it returns next to the client bundle. That module reaches, through a
// local ESM bridge, a CommonJS package that `require()`s an ESM-only package.

// `entry` bundled by a Vite of its own into one minified IIFE.
async function bundleScript(root: string, entry: string, name: string): Promise<string> {
  const { build } = await import("vite");
  const out = await build({
    configFile: false,
    logLevel: "error",
    root,
    build: {
      write: false,
      lib: { entry, formats: ["iife"], name },
      minify: true,
      rollupOptions: { output: { inlineDynamicImports: true } },
    },
  });
  const outputs = Array.isArray(out) ? out : [out];
  for (const output of outputs) {
    if ("output" in output) {
      for (const item of output.output) {
        if (item.type === "chunk") return item.code;
      }
    }
  }
  throw new Error(`no chunk bundled for ${entry}`);
}

// A service-worker plugin: the worker's script, bundled on its own, is
// emitted at the root of the client's output under a fixed name.
function pushWorker(): Plugin {
  let config: ResolvedConfig;
  return {
    name: "app:push-worker",
    apply: "build",
    configResolved(resolved) {
      config = resolved;
    },
    applyToEnvironment: (environment) => environment.config.consumer === "client",
    async generateBundle() {
      const source = await bundleScript(config.root, "src/sw/push.ts", "Push");
      this.emitFile({ type: "asset", fileName: "push-sw.js", source });
    },
  };
}

// A host-script plugin: the script embedding sites load, bundled on its own
// and named by the hash of its code; `virtual:card-host-url` exports its
// URL, bundled again in every environment that imports it so the server
// and the client agree on the name; the client's bundle emits the file.
function cardHost(): Plugin {
  let config: ResolvedConfig;
  const built = new Map<string, Promise<{ code: string; fileName: string }>>();
  const bundle = (environment: string) => {
    let pending = built.get(environment);
    if (!pending) {
      pending = bundleScript(config.root, "src/host/card.ts", "Card").then((code) => {
        const hash = createHash("sha256").update(code).digest("base64url").slice(0, 8);
        return { code, fileName: `assets/card-host-${hash}.js` };
      });
      built.set(environment, pending);
    }
    return pending;
  };
  return {
    name: "app:card-host",
    apply: "build",
    configResolved(resolved) {
      config = resolved;
    },
    resolveId(id) {
      if (id === "virtual:card-host-url") return "\0" + id;
    },
    async load(id) {
      if (id !== "\0virtual:card-host-url") return;
      const { fileName } = await bundle(this.environment.name);
      return `export default ${JSON.stringify(config.base + fileName)};\n`;
    },
    async generateBundle() {
      if (this.environment.config.consumer !== "client") return;
      const { code, fileName } = await bundle(this.environment.name);
      this.emitFile({ type: "asset", fileName, source: code });
    },
  };
}

// A content plugin: once the client is written, a dev server of the app's
// Vite loads the catalog module on the server side and its result is
// written as JSON beside the client bundle.
function catalog(): Plugin {
  let config: ResolvedConfig;
  return {
    name: "app:catalog",
    apply: "build",
    configResolved(resolved) {
      config = resolved;
    },
    applyToEnvironment: (environment) => environment.config.consumer === "client",
    async closeBundle() {
      const vite = await import("vite");
      const server = await vite.createServer({
        configFile: false,
        root: config.root,
        mode: process.env.NODE_ENV === "production" ? "production" : "development",
        logLevel: "warn",
        appType: "custom",
        server: { middlewareMode: true, hmr: false, watch: null },
        optimizeDeps: { noDiscovery: true },
        resolve: { tsconfigPaths: true },
        plugins: [],
      });
      try {
        const loaded = await server.ssrLoadModule("/src/lib/catalog.server.ts");
        const data = await loaded.loadCatalog();
        const outDir = path.resolve(config.root, this.environment.config.build.outDir);
        mkdirSync(outDir, { recursive: true });
        writeFileSync(path.join(outDir, "catalog.json"), JSON.stringify(data, null, 2) + "\n");
      } finally {
        await server.close();
      }
    },
  };
}

export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { minify: "esbuild" },
  environments: {
    client: { build: { manifest: true } },
  },
  plugins: [
    pushWorker(),
    cardHost(),
    catalog(),
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
