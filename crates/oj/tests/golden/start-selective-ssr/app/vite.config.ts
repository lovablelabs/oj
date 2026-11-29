import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// A TanStack Start app that opts out of SSR by default (`createStart` in
// src/start.ts, with a request and a function middleware) and back in per
// route: one route rendered on the server, one a shell the browser fills,
// one whose loader runs on the server and whose component does not; an API
// route with a GET handler beside them. The three pages are prerendered, so
// the documents each SSR mode writes are compared. A manifest for both
// environments; no source maps (their known gaps are the start-app golden's
// to record).
export default defineConfig({
  resolve: { tsconfigPaths: true },
  environments: {
    client: { build: { manifest: true } },
    ssr: { build: { manifest: true } },
  },
  plugins: [
    tanstackStart({
      srcDirectory: "src",
      pages: [{ path: "/" }, { path: "/shell" }, { path: "/data" }],
      prerender: {
        enabled: true,
        crawlLinks: false,
        autoStaticPathsDiscovery: false,
        failOnError: true,
      },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
