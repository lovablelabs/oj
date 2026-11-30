import { sentryVitePlugin } from "@sentry/vite-plugin";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// A TanStack Start app under the Sentry plugin in its "inject only" shape, as
// a large app builds when the upload is a separate step: the plugin prepends
// a debug id to every chunk, injects no release, uploads nothing (no auth
// token, no cli) and sends no telemetry; hidden maps on both environments,
// rolldown's minify on the client (esbuild names identifiers by the text's
// character frequencies, and the id the plugin prepends hashes the chunk's
// module paths, so such a chunk would differ by machine), a manifest. The plugin writes `//# debugId=`
// trailers only into its upload folder, so the bundler's own debug ids are
// turned on for the client to have the trailer and the map's `debugId` in
// the output as well.
export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { manifest: true },
  environments: {
    client: {
      build: {
        sourcemap: "hidden",
        rolldownOptions: { output: { sourcemapDebugIds: true } },
      },
    },
    ssr: { build: { sourcemap: "hidden" } },
  },
  plugins: [
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
    sentryVitePlugin({
      org: "acme",
      project: "web",
      authToken: undefined,
      release: { name: "0.0.0-golden", inject: false },
      telemetry: false,
      sourcemaps: { disable: "disable-upload" },
    }),
  ],
});
