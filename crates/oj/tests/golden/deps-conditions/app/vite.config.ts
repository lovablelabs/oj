import { defineConfig } from "vite";

// Dependencies as the browser build resolves them, unminified so the chosen
// file's string shows: exports conditions, a dual-format package of
// CommonJS type with an ESM entry and a plugin subpath imported lazily, an
// optional peer required in a try/catch, a `browser` field map, a package
// reading process.env behind a typeof guard (one key Vite defines, one the
// config defines, one left alone), a dependency found only in a package's
// own node_modules, and a worker resolving the same conditions.
export default defineConfig({
  build: { minify: false, manifest: true },
  define: { "process.env.NEXT_PUBLIC_X": JSON.stringify("public-x") },
});
