import { mkdirSync, readdirSync, writeFileSync } from "node:fs";
import path from "node:path";

import type { Plugin } from "vite";

import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// The plugin contract a large app's build relies on, with state crossing
// from the client build to the server build on shared plugin instances: a
// client generateBundle captures the bundle's graph, which a server-only
// virtual module and a transform of Start's manifest module read; hooks in
// object form with filters; a virtual module whose code differs per
// environment; `this.parse` in a transform, `this.resolve` in buildStart,
// `config` reading the mode, `configResolved` reading an environment's
// outDir, `writeBundle` reading `options.dir`, `renderError`; and a post
// plugin renaming an emitted asset and the chunk metadata naming it. Every
// observation is written into the client output as JSON, so the recording
// holds it.

interface CapturedChunk {
  file: string;
  name: string;
  isEntry: boolean;
  isDynamicEntry: boolean;
  facadeModuleId: string | null;
  imports: string[];
  dynamicImports: string[];
  importedCss: string[];
  codeLength: number;
}

interface State {
  root: string;
  base: string;
  clientOutDir: string;
  ssrOutDir: string;
  resolvedInBuildStart: Record<string, { react: string | null; marks: string | null }>;
  chunks: CapturedChunk[];
  manifestSeen: boolean;
  manifestRoutes: number;
  preloadsAdded: string[];
  renamedAsset: { from: string; to: string } | null;
  renderError: string | null;
}

const MANIFEST_ID = "tanstack-start-manifest:v";
const MANIFEST_HEAD = "export const tsrStartManifest = () => (";

function sorted(values: Iterable<string>): string[] {
  return [...values].sort();
}

function appPlugins(): Plugin[] {
  const state: State = {
    root: "",
    base: "",
    clientOutDir: "",
    ssrOutDir: "",
    resolvedInBuildStart: {},
    chunks: [],
    manifestSeen: false,
    manifestRoutes: 0,
    preloadsAdded: [],
    renamedAsset: null,
    renderError: null,
  };
  const relative = (id: string) => {
    const normalized = id.replaceAll("\\", "/");
    const root = `${state.root.replaceAll("\\", "/")}/`;
    return normalized.startsWith(root) ? normalized.slice(root.length) : normalized;
  };
  const listFiles = (dir: string) =>
    sorted(
      (readdirSync(dir, { recursive: true, withFileTypes: true }) as import("node:fs").Dirent[])
        .filter((entry) => entry.isFile())
        .map((entry) => path.relative(dir, path.join(entry.parentPath, entry.name)).replaceAll("\\", "/")),
    );
  const writeJson = (file: string, value: unknown) => {
    mkdirSync(path.dirname(file), { recursive: true });
    writeFileSync(file, `${JSON.stringify(value, null, 2)}\n`);
  };

  return [
    {
      // Reads the mode and the resolved config, resolves through the other
      // plugins in buildStart, serves a virtual module that differs per
      // environment and a `.note` file as a module, both through object-form
      // hooks with filters, and reports the client output it wrote.
      name: "app:tools",
      config(_config, { mode }) {
        return { define: { __MODE_TAG__: JSON.stringify(mode === "production" ? "prod" : "dev") } };
      },
      configResolved(config) {
        state.root = config.root;
        state.clientOutDir = path.resolve(config.root, config.environments.client.build.outDir);
        state.ssrOutDir = path.resolve(config.root, config.environments.ssr.build.outDir);
      },
      async buildStart() {
        // A bare specifier resolves without an importer; a tsconfig path
        // needs one, as the paths are read from the importer's tsconfig.
        // The client's answer is the dependency's file; a server
        // environment's is the bundler's business (Vite's ssr build leaves
        // the dependency external and answers its bare id, a server that
        // bundles its dependencies answers the file), so the server side
        // records that it resolved.
        const pkg = await this.resolve("react", undefined, { skipSelf: true });
        const aliased = await this.resolve("@app/lib/marks", path.join(state.root, "src/client.tsx"), {
          skipSelf: true,
        });
        const client = this.environment.name === "client";
        state.resolvedInBuildStart[this.environment.name] = {
          react: pkg ? (client ? pkg.id.replaceAll("\\", "/").split("/node_modules/").pop()! : "resolved") : null,
          marks: aliased ? relative(aliased.id) : null,
        };
      },
      resolveId: {
        filter: { id: /^virtual:env-name$/ },
        handler(id) {
          return `\0${id}`;
        },
      },
      load: {
        filter: { id: /^\0virtual:env-name$/ },
        handler() {
          return `export const envName = ${JSON.stringify(this.environment.name)};`;
        },
      },
      transform: {
        filter: { id: /\.note$/ },
        handler(code) {
          return { code: `export default ${JSON.stringify(code.trim())};`, map: null, moduleType: "js" };
        },
      },
      renderError(error) {
        state.renderError = error ? String(error.message) : "unknown";
      },
      writeBundle(options) {
        if (this.environment.name !== "client" || !options.dir) return;
        writeJson(path.join(options.dir, "build-report.json"), {
          environment: this.environment.name,
          dir: relative(options.dir),
          ssrOutDir: relative(state.ssrOutDir),
          resolvedInBuildStart: state.resolvedInBuildStart,
          renamedAsset: state.renamedAsset,
          renderError: state.renderError,
          files: listFiles(options.dir),
        });
      },
    },
    {
      // Parses one module and rewrites the one call in it, from the AST's
      // offsets.
      name: "app:marks",
      transform(code, id) {
        if (!/[\\/]src[\\/]lib[\\/]marks\.ts$/.test(id)) return;
        const ast = this.parse(code);
        const edits: Array<[number, number, string]> = [];
        const visit = (node: unknown) => {
          if (!node || typeof node !== "object") return;
          const n = node as Record<string, unknown> & { type?: string; start?: number; end?: number };
          if (
            n.type === "CallExpression" &&
            (n.callee as { type: string; name?: string }).type === "Identifier" &&
            (n.callee as { name?: string }).name === "__mark"
          ) {
            const [arg] = n.arguments as Array<{ type: string; value?: unknown }>;
            if (arg?.type === "Literal" && typeof arg.value === "string") {
              edits.push([n.start!, n.end!, JSON.stringify(`${arg.value}#`)]);
              return;
            }
          }
          for (const value of Object.values(n)) {
            if (Array.isArray(value)) value.forEach(visit);
            else if (value && typeof value === "object" && "type" in value) visit(value);
          }
        };
        visit(ast);
        if (edits.length === 0) this.error("no __mark call to rewrite");
        let out = code;
        for (const [start, end, text] of edits.sort((a, b) => b[0] - a[0])) {
          out = out.slice(0, start) + text + out.slice(end);
        }
        return { code: out, map: null };
      },
    },
    {
      // The client build's graph, captured for the server build and written
      // as an asset of the client bundle.
      name: "app:capture-client",
      apply: "build",
      applyToEnvironment: (environment) => environment.name === "client",
      generateBundle(_options, bundle) {
        state.base = this.environment.config.base;
        state.chunks = Object.values(bundle)
          .filter((output) => output.type === "chunk")
          .map((chunk) => ({
            file: chunk.fileName,
            name: chunk.name,
            isEntry: chunk.isEntry,
            isDynamicEntry: chunk.isDynamicEntry,
            facadeModuleId: chunk.facadeModuleId ? relative(chunk.facadeModuleId) : null,
            imports: sorted(chunk.imports.filter((file) => file.endsWith(".js"))),
            dynamicImports: sorted(chunk.dynamicImports),
            importedCss: sorted(chunk.viteMetadata?.importedCss ?? []),
            codeLength: chunk.code.length,
          }))
          .sort((a, b) => a.file.localeCompare(b.file));
        this.emitFile({
          type: "asset",
          fileName: "plugin-state.json",
          source: `${JSON.stringify({ base: state.base, chunks: state.chunks }, null, 2)}\n`,
        });
      },
    },
    {
      // The server side: a virtual module built from the client capture (an
      // error if the client has not built), Start's manifest module rewritten
      // with the preloads the capture names, and a report of both written
      // beside the client output once the server bundle is on disk.
      name: "app:server-state",
      apply: "build",
      applyToEnvironment: (environment) => environment.name === "ssr",
      resolveId(id) {
        if (id === "virtual:preload-manifest") return `\0${id}`;
      },
      load(id) {
        if (id !== "\0virtual:preload-manifest") return;
        if (state.chunks.length === 0)
          this.error("the client build's state is missing: the client environment builds first");
        const preloads = state.chunks.filter((c) => c.isEntry || c.isDynamicEntry).map((c) => `${state.base}${c.file}`);
        return `export default ${JSON.stringify(preloads)};`;
      },
      transform(code, id) {
        if (!id.endsWith(MANIFEST_ID) || !code.startsWith(MANIFEST_HEAD)) return;
        state.manifestSeen = true;
        state.manifestRoutes = code.match(/filePath:/g)?.length ?? 0;
        state.preloadsAdded = state.chunks.filter((c) => c.isDynamicEntry).map((c) => `${state.base}${c.file}`);
        const wrapped = code.replace(MANIFEST_HEAD, "const tsrStartManifestBase = () => (");
        return {
          code: `${wrapped}\nexport const tsrStartManifest = () => { const m = tsrStartManifestBase(); const root = m.routes.__root__; root.preloads = [...(root.preloads ?? []), ...${JSON.stringify(state.preloadsAdded)}]; return m; };`,
          map: null,
        };
      },
      writeBundle(options) {
        writeJson(path.join(state.clientOutDir, "server-report.json"), {
          environment: this.environment.name,
          dir: relative(options.dir ?? ""),
          resolvedInBuildStart: state.resolvedInBuildStart[this.environment.name],
          manifestSeen: state.manifestSeen,
          manifestRoutes: state.manifestRoutes,
          preloadsAdded: state.preloadsAdded,
          preloadManifest: state.chunks
            .filter((c) => c.isEntry || c.isDynamicEntry)
            .map((c) => `${state.base}${c.file}`),
        });
      },
    },
    {
      // After every other plugin: the logo asset moves under `img/`, and the
      // chunks' metadata and code follow it.
      name: "app:rename-asset",
      apply: "build",
      enforce: "post",
      applyToEnvironment: (environment) => environment.name === "client",
      generateBundle(_options, bundle) {
        const from = Object.keys(bundle).find((file) => /^assets\/logo-[\w-]+\.svg$/.test(file));
        if (!from) this.error("the logo asset was not emitted");
        const to = from.replace("assets/", "assets/img/");
        const asset = bundle[from];
        if (asset.type !== "asset") this.error(`${from} is not an asset`);
        // The bundle takes no assignment under rolldown: the asset is
        // removed and emitted again under its new name.
        delete bundle[from];
        this.emitFile({ type: "asset", fileName: to, source: asset.source });
        for (const output of Object.values(bundle)) {
          if (output.type !== "chunk") continue;
          const assets = output.viteMetadata?.importedAssets;
          if (assets?.has(from)) {
            assets.delete(from);
            assets.add(to);
          }
          if (output.code.includes(from)) output.code = output.code.replaceAll(from, to);
        }
        state.renamedAsset = { from, to };
      },
    },
  ];
}

export default defineConfig({
  resolve: { tsconfigPaths: true },
  build: { manifest: true, assetsInlineLimit: 0 },
  environments: {
    client: { build: { manifest: true } },
    ssr: { build: { manifest: true } },
  },
  plugins: [
    ...appPlugins(),
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
