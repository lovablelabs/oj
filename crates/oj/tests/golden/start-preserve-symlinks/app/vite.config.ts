import { cloudflare } from "@cloudflare/vite-plugin";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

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
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
