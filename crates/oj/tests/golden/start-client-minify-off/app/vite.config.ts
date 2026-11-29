import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// The client environment's own `build.minify: false` under a top-level
// esbuild minify: the client's chunks and sheets stay unminified.
export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { minify: "esbuild", sourcemap: "hidden" },
  define: { __SIDE__: JSON.stringify("either") },
  environments: {
    client: {
      define: { __SIDE__: JSON.stringify("client") },
      build: { manifest: true, minify: false },
    },
    ssr: { define: { __SIDE__: JSON.stringify("server") }, build: { manifest: true } },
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
