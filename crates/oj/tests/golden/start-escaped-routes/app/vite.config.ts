import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// A Start app whose route files escape dots in square brackets (`llms[.]txt.ts`
// is the route `/llms.txt`, `[.]well-known/assetlinks[.]json.ts` the route
// `/.well-known/assetlinks.json`, `pricing[.]legacy.tsx` the page
// `/pricing.legacy`), beside a test file the router's `routeFileIgnorePattern`
// skips and a `-helpers.ts` its ignore prefix skips, and a public directory
// with dot entries and a `_headers` file copied as they are. Both pages are
// prerendered from the `pages` list alone: no crawl, no static-path discovery,
// so the API routes stay routes and the sitemap is off.
export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { minify: "esbuild" },
  environments: {
    client: { build: { manifest: true } },
    ssr: { build: { manifest: true } },
  },
  plugins: [
    tanstackStart({
      srcDirectory: "src",
      router: { routeFileIgnorePattern: "\\.test\\." },
      pages: [{ path: "/" }, { path: "/pricing.legacy" }],
      prerender: { enabled: true, crawlLinks: false, autoStaticPathsDiscovery: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
