import path from "node:path";

import type { Plugin } from "vite";

import { transformAsync } from "@babel/core";
import stylexBabel from "@stylexjs/babel-plugin";
import stylex from "@stylexjs/unplugin";
import { tanstackStart } from "@tanstack/react-start/plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// The start-stylex app compiled by a plugin of the config's own (a large
// app's compiler plugin over `oj stylex serve`, here StyleX's Babel plugin
// run by the config): its `transform` compiles the UI library (`ui/`, class
// names prefixed `ui`) and the app (`src/`, prefixed `app`) with its own
// options per side, and its `generateBundle` appends every side's rules, in
// the side's cascade layers, to the globals sheet the root route links.
//
// The config probes an instance of @stylexjs/unplugin for hooks: an
// instance with a `transform` is the real plugin (or, under `oj build`,
// oj's stand-in composed over it), and the config's own compiler takes its
// place, listing no instance; a hookless instance is oj's native path (its
// dev server's stand-in), and the config lists it as it is. The config
// extraction that switches oj's native StyleX on sees the hookless
// instance, the build's plugin host the composed one: the build must take
// the host's word that the config lists no instance, or oj compiles every
// module natively, with the probe's options, before the config's compiler
// sees it.

const root = import.meta.dirname;
const CSS_TARGET = /(^|\/)globals-[\w-]+\.css$/;
const uiDir = `${root}/ui/`;

type Side = "ui" | "app";
type Rule = [string, { constKey?: string; constVal?: unknown }, number];

function compilerOptions(side: Side) {
  return {
    dev: false,
    runtimeInjection: false,
    styleResolution: "application-order" as const,
    enableLogicalStylesPolyfill: false,
    treeshakeCompensation: true,
    unstable_moduleResolution: { type: "commonJS" as const, rootDir: root },
    aliases: { "@ui/*": [path.join(root, "ui/*")], "@app/*": [path.join(root, "src/*")] },
    classNamePrefix: side,
  };
}

function layers(side: Side) {
  return { prefix: `components.stylex.${side}`, before: ["theme", "base"], after: ["utilities"] };
}

const isConstant = ([, rule]: Rule) => rule?.constKey != null && rule?.constVal != null;

function ownCompiler(): Plugin {
  const compiled = new Map<string, { side: Side; rules: Rule[] }>();
  return {
    name: "app:stylex-own-compiler",
    enforce: "pre",
    async transform(code, id) {
      const file = id.split("?")[0];
      if (!/\.[jt]sx?$/.test(file) || file.includes("/node_modules/") || !code.includes("@stylexjs/stylex")) {
        return null;
      }
      const side: Side = file.startsWith(uiDir) ? "ui" : "app";
      const result = await transformAsync(code, {
        filename: file,
        babelrc: false,
        configFile: false,
        sourceMaps: true,
        parserOpts: { plugins: ["typescript", "jsx"] },
        plugins: [[stylexBabel, compilerOptions(side)]],
      });
      const rules = ((result?.metadata as { stylex?: Rule[] } | undefined)?.stylex ?? []) as Rule[];
      if (rules.length > 0) compiled.set(file, { side, rules });
      else compiled.delete(file);
      return result?.code == null ? null : { code: result.code, map: result.map ?? null };
    },
    // The sides' rules join the globals sheet where it is emitted (the
    // client's bundle), each side in its own layers over every side's
    // constants, which a rule of either may read.
    generateBundle(_options, bundle) {
      const sheet = Object.values(bundle).find((o) => o.type === "asset" && CSS_TARGET.test(o.fileName));
      if (!sheet || sheet.type !== "asset") return;
      const all = [...compiled.values()];
      const css = (["ui", "app"] as const)
        .map((side) =>
          stylexBabel.processStylexRules(
            all.flatMap(({ side: own, rules }) => (own === side ? rules : rules.filter(isConstant))),
            { useLayers: layers(side) },
          ),
        )
        .filter(Boolean)
        .join("\n");
      sheet.source = `${String(sheet.source)}\n${css}\n`;
    },
  };
}

function stylexPlugins(): Plugin[] {
  const probe = stylex.vite(compilerOptions("app")) as Plugin;
  if (typeof probe.transform !== "function") return [probe];
  return [ownCompiler()];
}

export default defineConfig({
  resolve: { tsconfigPaths: true },
  // The globals sheet is small: under the default inline limit, its `?url`
  // would be a data URL, and the compiled rules would have no sheet to join.
  build: { manifest: true, assetsInlineLimit: 0 },
  plugins: [
    ...stylexPlugins(),
    tanstackStart({
      srcDirectory: "src",
      prerender: { enabled: false },
      sitemap: { enabled: false },
    }),
    react(),
  ],
});
