import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// A TanStack Start app built by a patched Vite, as a large app patches its
// Vite's preload helper: `vite-patch.json` beside this file names the
// replacement applied to `dist/node/chunks/node.js` of the Vite that
// builds (Vite serializes its `preload` function with `.toString()` into
// the client's `__vitePreload`, so the patched text lands in the entry
// chunk). Nothing is minified, so the helper is compared as Vite serializes
// it; the client's manifest records the chunk graph its preload lists
// come from.
export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { minify: false },
  environments: {
    client: { build: { manifest: true } },
  },
  plugins: [
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
