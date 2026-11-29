import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// Tailwind through postcss.config.js, as a large app wires it (the postcss
// plugin and a plugin of the app's own after it), with a manifest.
export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { manifest: true },
  plugins: [
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
