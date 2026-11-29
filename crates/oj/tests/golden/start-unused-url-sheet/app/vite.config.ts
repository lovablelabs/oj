import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// `?url` imports nothing uses: Vite emits a `?url` stylesheet only for a
// placeholder left in a rendered chunk, so the two sheets are not written
// (no manifest row, no `assets` entry), while the svg, emitted as it
// loads, is; nothing is inlined, so the svg's file is there to see.
export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { manifest: true, assetsInlineLimit: 0 },
  plugins: [
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
