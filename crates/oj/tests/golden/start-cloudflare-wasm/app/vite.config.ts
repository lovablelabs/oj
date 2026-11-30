import { cloudflare } from "@cloudflare/vite-plugin";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// A TanStack Start app on the Cloudflare plugin whose dependency reaches a
// WebAssembly module through an exports condition: `hl-wasm` (a package under
// vendor/consumer's own node_modules, imported as `#hl`) exports `workerd`
// (`import wasmModule from "./core.wasm"`, a module the Worker instantiates
// synchronously) and `default` (the same bytes inlined as base64). The Worker
// build resolves the `workerd` condition the Cloudflare plugin adds, so the
// server bundle imports the emitted `.wasm` as a Worker module; the browser
// build takes the inline variant. The client also imports a second `.wasm`
// as `?url` and `?init` (Vite's helper), which the Worker's render of the
// same route carries too. Manifests on both sides name every emitted file.
// Vite's default minifier (esbuild rejects the Worker's `es2026` target).
export default defineConfig({
  resolve: { tsconfigPaths: true },
  environments: {
    client: { build: { manifest: true } },
    ssr: { build: { manifest: true } },
  },
  plugins: [
    cloudflare({ viteEnvironment: { name: "ssr" } }),
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
