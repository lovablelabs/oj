import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// Every JSON import form of a large data-driven app, under Vite's `json`
// defaults (`namedExports: true`, `stringify: "auto"`: a file over 10 kB
// becomes `JSON.parse("…")`, a smaller one an object literal with a named
// export per identifier key). A manifest on the client; no prerender.
export default defineConfig({
  resolve: { tsconfigPaths: true },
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
