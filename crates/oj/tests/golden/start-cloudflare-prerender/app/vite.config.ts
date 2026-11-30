import { cloudflare } from "@cloudflare/vite-plugin";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// The start-app golden as a Cloudflare Worker with Start's prerender on, set
// up as a large app sets it: the pages named outright, no crawl and no path
// discovery, a concurrency, and the sitemap Start writes from the pages. The
// post-build fetches each page from `vite preview`, which the Cloudflare
// plugin serves from the written Worker under workerd. Vite's default
// minifier: with `minify: "esbuild"` the Worker's `es2026` target (the
// Cloudflare plugin's) is one esbuild rejects. No source maps: their known
// gaps are the start-app golden's to record.
export default defineConfig({
  resolve: { tsconfigPaths: true },
  define: { __SIDE__: JSON.stringify("either") },
  environments: {
    client: { define: { __SIDE__: JSON.stringify("client") }, build: { manifest: true } },
    ssr: { define: { __SIDE__: JSON.stringify("server") }, build: { manifest: true } },
  },
  plugins: [
    cloudflare({ viteEnvironment: { name: "ssr" } }),
    tanstackStart({
      srcDirectory: "src",
      pages: [
        { path: "/", sitemap: { lastmod: "2026-01-02", priority: 1 } },
        { path: "/about", sitemap: { lastmod: "2026-01-03", changefreq: "monthly" } },
      ],
      prerender: {
        enabled: true,
        concurrency: 2,
        crawlLinks: false,
        autoStaticPathsDiscovery: false,
        failOnError: true,
      },
      sitemap: { enabled: true, host: "https://example.com" },
    }),
    react(),
  ],
});
