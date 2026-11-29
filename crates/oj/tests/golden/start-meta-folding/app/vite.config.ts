import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// The `import.meta` and env forms a build folds: HMR guards, a DEV-gated
// glob, optional-chained env reads, MODE/BASE_URL/PROD/SSR, NODE_ENV, a
// per-environment global around a lazy import, an asset URL, a top-level
// await behind SSR. Unminified, so what each fold leaves is readable.
export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { minify: false, manifest: true },
  define: { "globalThis.__SERVER_ONLY__": "false" },
  environments: {
    ssr: { define: { "globalThis.__SERVER_ONLY__": "true" } },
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
