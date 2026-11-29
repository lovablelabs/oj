import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// Every emitted asset is named through `assetFileNames`: the chunks'
// stylesheets, a `?url` sheet, an imported image and a sheet's `url()`
// target, each under a directory of its extension.
export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: {
    manifest: true,
    rolldownOptions: {
      output: { assetFileNames: "assets/[ext]/[name]-[hash][extname]" },
    },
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
