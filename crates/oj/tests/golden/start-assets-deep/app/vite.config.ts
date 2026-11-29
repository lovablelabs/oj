import mdx from "@mdx-js/rollup";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// The asset and module shapes of a large content-heavy app: MDX compiled
// ahead of the JSX lowering (markdown files too, so a glob over both
// extensions resolves), a global flag defined per environment that gates a
// lazy import, a manifest; the default inline limit, so a tiny binary
// becomes a data URL where a font is emitted.
export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { manifest: true },
  define: { "globalThis.__FLAG__": "false" },
  environments: {
    ssr: { define: { "globalThis.__FLAG__": "true" } },
  },
  plugins: [
    { enforce: "pre", ...mdx() },
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
