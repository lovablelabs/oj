import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// `build.sourcemap` per environment: the client's maps are files, the
// server's hidden, with no top-level setting.
export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { manifest: true },
  environments: {
    client: { build: { sourcemap: true } },
    ssr: { build: { sourcemap: "hidden" } },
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
