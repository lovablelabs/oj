import path from "node:path";

import type { Plugin } from "vite";

import { cloudflare } from "@cloudflare/vite-plugin";
import stylex from "@stylexjs/unplugin";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// The StyleX Start app as a Cloudflare Worker (start-stylex is its Node
// server, whose client alone is compared): the whole dist, so the Worker
// environment's sheets, its manifest and its server-function resolver are
// pinned too. Beside StyleX: a dependency's stylesheet whose `url()`s
// name files outside the root (the manifest keys them relative to the
// root, climbing), five server functions in two modules (the resolver
// lists them by id, not by file), and a stylesheet-only module two library
// components share (a pure CSS chunk, dropped, whose sheet the chunks that
// imported it list in the manifest beside what their hooks left).
//
// A Start app styled with StyleX as a large app compiles it: a UI library
// (`ui/`, class names prefixed `ui`) and the app (`src/`) as two instances
// of the StyleX plugin, each transforming its own files and appending its
// own rules, in its own cascade layers, to one stylesheet: the globals
// sheet the root route links by URL. The split wraps the instances: a
// gated `transform`, a `generateBundle` over the side's share of the
// plugin's rule store (plus every side's constants, which a rule of either
// may read), no `writeBundle`. After them, a plugin repoints the chunk
// metadata (the manifest's `assets`) from the sheet the instances re-emit
// under a new hash to the final one, and one that fails the build when the
// sheet reads a custom property nothing declares.
//
// A build that compiles StyleX elsewhere lists the plugin with its options
// and no hooks (no `transform`): the config then lists one instance as it
// is, with the repointing plugin, as a real app does.

const root = import.meta.dirname;
const CSS_TARGET = /(^|\/)globals-[\w-]+\.css$/;

type StylexPlugin = Plugin & {
  __stylexGetSharedStore?: () => { rulesById: Map<string, unknown[]>; version: number };
};

type Rule = [string, { constKey?: string; constVal?: unknown }, number];

function stylexOptions(side: "ui" | "app") {
  return {
    dev: false,
    runtimeInjection: false,
    styleResolution: "application-order" as const,
    enableLogicalStylesPolyfill: false,
    propertyValidationMode: "throw" as const,
    treeshakeCompensation: true,
    sxPropName: false as const,
    unstable_moduleResolution: { type: "commonJS" as const, rootDir: root },
    aliases: { "@ui/*": [path.join(root, "ui/*")], "@app/*": [path.join(root, "src/*")] },
    cssInjectionTarget: (file: string) => CSS_TARGET.test(file),
    ...(side === "ui"
      ? {
          classNamePrefix: "ui",
          useCSSLayers: { prefix: "components.stylex.ui", before: ["theme", "base"], after: ["utilities"] },
        }
      : {
          useCSSLayers: { prefix: "components.stylex.app", before: ["theme", "base"], after: ["utilities"] },
        }),
  };
}

// One side of the split: the instance's hooks, its `transform` run only
// for the side's files and its `generateBundle` over the side's rules.
function side(instance: StylexPlugin, name: string, owns: (id: string) => boolean): Plugin {
  const mine = new Set<string>();
  const {
    writeBundle: _write,
    configureServer: _serve,
    handleHotUpdate: _hmr,
    transformIndexHtml: _html,
    ...hooks
  } = instance;
  const transform = instance.transform as (this: unknown, code: string, id: string) => unknown;
  const generateBundle = instance.generateBundle as (this: unknown, options: unknown, bundle: unknown) => unknown;
  return {
    ...hooks,
    name,
    transform(code, id) {
      if (!owns(id)) return null;
      mine.add(id);
      return transform.call(this, code, id);
    },
    async generateBundle(options, bundle) {
      const shared = instance.__stylexGetSharedStore!();
      const all = shared.rulesById;
      const own = new Map<string, unknown[]>();
      for (const [id, rules] of all) {
        if (mine.has(id)) own.set(id, rules);
        else {
          const consts = (rules as Rule[]).filter(([, rule]) => rule?.constKey != null && rule?.constVal != null);
          if (consts.length > 0) own.set(id, consts);
        }
      }
      shared.rulesById = own;
      try {
        await generateBundle.call(this, options, bundle);
      } finally {
        shared.rulesById = all;
      }
    },
  };
}

// The sheet the instances appended to was re-emitted under a new hash; the
// chunks' `importedAssets` (the manifest's `assets` rows) still name the
// one that is gone.
function repointSheet(): Plugin {
  return {
    name: "app:stylex-repoint",
    apply: "build",
    enforce: "post",
    applyToEnvironment: (environment) => environment.name === "client",
    generateBundle(_options, bundle) {
      const sheets = Object.keys(bundle).filter((file) => CSS_TARGET.test(file));
      if (sheets.length !== 1) {
        const assets = Object.keys(bundle).filter((file) => bundle[file].type === "asset");
        this.error(`expected one globals sheet, found ${JSON.stringify(sheets)} among ${JSON.stringify(assets)}`);
      }
      const [sheet] = sheets;
      for (const output of Object.values(bundle)) {
        if (output.type !== "chunk") continue;
        const assets = output.viteMetadata?.importedAssets;
        if (!assets) continue;
        for (const file of [...assets]) {
          if (file !== sheet && CSS_TARGET.test(file)) {
            assets.delete(file);
            assets.add(sheet);
          }
        }
      }
    },
  };
}

// Every `var(--name)` the final sheet reads is declared by a rule of the
// sheet, or set inline by a dynamic style (a `"--name"` key in a chunk).
function checkSheet(): Plugin {
  return {
    name: "app:stylex-check",
    apply: "build",
    enforce: "post",
    applyToEnvironment: (environment) => environment.name === "client",
    generateBundle(_options, bundle) {
      const sheet = Object.values(bundle).find((o) => o.type === "asset" && CSS_TARGET.test(o.fileName));
      if (!sheet || sheet.type !== "asset") this.error("the globals sheet was not emitted");
      const css = String(sheet.source);
      const declared = new Set([...css.matchAll(/(--[\w-]+)\s*:/g)].map((m) => m[1]));
      for (const output of Object.values(bundle)) {
        if (output.type !== "chunk") continue;
        for (const m of output.code.matchAll(/"(--[\w-]+)"/g)) declared.add(m[1]);
      }
      const undeclared = [...new Set([...css.matchAll(/var\((--[\w-]+)/g)].map((m) => m[1]))]
        .filter((name) => !declared.has(name))
        .sort();
      if (undeclared.length > 0) this.error(`the sheet reads undeclared custom properties: ${undeclared.join(", ")}`);
    },
  };
}

function stylexPlugins(): Plugin[] {
  const ui = stylex.vite(stylexOptions("ui")) as StylexPlugin;
  if (typeof ui.transform !== "function" || typeof ui.__stylexGetSharedStore !== "function") {
    return [stylex.vite(stylexOptions("app")) as Plugin, repointSheet()];
  }
  const app = stylex.vite(stylexOptions("app")) as StylexPlugin;
  const uiDir = `${root}/ui/`;
  return [
    side(ui, "app:stylex-ui", (id) => id.startsWith(uiDir)),
    side(app, "app:stylex-app", (id) => !id.startsWith(uiDir) && !id.includes("/node_modules/")),
    repointSheet(),
    checkSheet(),
  ];
}

export default defineConfig({
  resolve: { tsconfigPaths: true },
  // The globals sheet is small: under the default inline limit, its `?url`
  // would be a data URL, and the compiled rules would have no sheet to join.
  build: { manifest: true, assetsInlineLimit: 0 },
  environments: {
    client: { build: { manifest: true } },
    ssr: { build: { manifest: true } },
  },
  plugins: [
    cloudflare({ viteEnvironment: { name: "ssr" } }),
    ...stylexPlugins(),
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
