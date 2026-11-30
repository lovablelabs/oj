import { cloudflare } from "@cloudflare/vite-plugin";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vite";

// A Cloudflare Start app built with `resolve.preserveSymlinks: true`, the
// one top-level resolve option Vite copies into every environment's resolve
// options: its resolver stops realpathing the files it finds, and rolldown's
// `resolve.symlinks` is its negation. Every module of a dependency reached
// through a symlinked `node_modules` then keeps the id under the app's root,
// so the manifest's keys, the maps' sources and the module-path comments of
// both environments and of the `?worker` bundle name the root's spelling.
// A manifest and hidden maps in both environments, a web worker, a server
// function, a dynamic import, a `?url` asset and a tsconfig path: the
// facts a Start build reads from its environments, pinned under the option.
// A plugin of the app records what the Worker environment's generateBundle
// sees in its bundle (the files, maps aside), as an asset of that bundle:
// the Worker's chunks, its sheets and the web worker's bundle, which
// Vite's worker plugin emits in every environment whose bundle keeps the
// module referencing it.

function serverBundleReport(): Plugin {
  return {
    name: "app:server-bundle-report",
    apply: "build",
    applyToEnvironment: (environment) => environment.name === "ssr",
    generateBundle(_options, bundle) {
      const files = Object.keys(bundle)
        .filter((file) => !file.endsWith(".map"))
        .sort();
      this.emitFile({
        type: "asset",
        fileName: "bundle-report.json",
        source: `${JSON.stringify(files, null, 2)}\n`,
      });
    },
  };
}

export default defineConfig({
  resolve: { tsconfigPaths: true, preserveSymlinks: true },
  build: { sourcemap: "hidden" },
  define: { __SIDE__: JSON.stringify("either") },
  environments: {
    client: { define: { __SIDE__: JSON.stringify("client") }, build: { manifest: true } },
    ssr: { define: { __SIDE__: JSON.stringify("server") }, build: { manifest: true } },
  },
  plugins: [
    cloudflare({ viteEnvironment: { name: "ssr" } }),
    serverBundleReport(),
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
