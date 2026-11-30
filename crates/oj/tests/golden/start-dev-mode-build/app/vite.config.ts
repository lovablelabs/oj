import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// The start-env app built with `--mode development`: `.env.development`
// (its NODE_ENV, its VITE_ keys) loads over `.env.local` over `.env`, the
// mode shows in import.meta.env and in process.env.NODE_ENV inlined into a
// dependency-like module, and a `DEV`-guarded import keeps its chunk.
export default defineConfig({
  build: { manifest: true },
  define: {
    "globalThis.__APP_SSR__": "false",
  },
  environments: {
    ssr: { define: { "globalThis.__APP_SSR__": "true" } },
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
