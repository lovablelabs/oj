import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// The start-app golden with Start's prerender on: one page named, the rest
// found by crawling its links and by the router's static paths, each written
// as `<path>/index.html` under the client by Start's post-build through
// `vite preview` over the server bundle. No source maps: their known gaps
// are the start-app golden's to record.
export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { minify: "esbuild" },
  define: { __SIDE__: JSON.stringify("either") },
  environments: {
    client: { define: { __SIDE__: JSON.stringify("client") }, build: { manifest: true } },
    ssr: { define: { __SIDE__: JSON.stringify("server") }, build: { manifest: true } },
  },
  plugins: [
    tanstackStart({
      srcDirectory: "src",
      pages: [{ path: "/" }],
      prerender: { enabled: true },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
