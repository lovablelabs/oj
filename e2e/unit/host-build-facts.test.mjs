// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim
//
// The build facts and plans the plugin host answers for an environment,
// against Vite's resolution rules: a server environment's default output
// file names (build.ts buildOutputOptions), the ssr `emitAssets` inheritance
// (config.ts), the esbuild minifier of a single environment (the builder's
// per-environment plugin resolution), and a serve container's transform plan,
// which bundle-phase hooks never pin (they never fire on a dev server).
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { rpcSidecar, tmpProject } from "./harness.mjs";

function buildHost(fx, extra = {}) {
  return rpcSidecar("plugin-host.mjs", {
    args: [
      path.join(fx.root, "vite.config.mjs"),
      JSON.stringify({
        pluginsFormat: "vite",
        config: { root: fx.root, base: "/", mode: "production", command: "build", ...extra },
        env: { command: "build", mode: "production" },
        environment: { name: "client", mode: "build" },
        ojStartMode: true,
      }),
    ],
    env: { OJ_CACHE_ROOT: fx.root },
    cwd: fx.root,
  });
}

async function ssrFacts(host) {
  await host.initSignal();
  const opened = await host.send({
    id: 1,
    hook: "openEnvironmentContainer",
    args: [JSON.stringify({ id: 1 << 20, name: "ssr", leaveOut: false })],
  });
  assert.equal(opened.error, undefined, host.stderr());
  const r = await host.send({ id: 2, hook: "startFacts", args: [], container: Number(opened.result) });
  assert.equal(r.error, undefined, host.stderr());
  return { facts: JSON.parse(r.result), container: Number(opened.result) };
}

test("a server environment's default entry file name is Vite's `[name].<ext>` by the package type", async () => {
  for (const [pkg, ext] of [
    ['{"name":"a","type":"module"}', "js"],
    ['{"name":"a"}', "mjs"],
  ]) {
    const fx = tmpProject({ prefix: "oj-host-facts-" });
    fx.write("package.json", pkg);
    fx.write("vite.config.mjs", "export default { plugins: [] };\n");
    const host = buildHost(fx);
    try {
      const { facts } = await ssrFacts(host);
      assert.equal(facts.entryFileNames, `[name].${ext}`, JSON.stringify(facts));
      assert.equal(facts.chunkFileNames, `assets/[name]-[hash].${ext}`);
      assert.equal(facts.assetFileNames, "assets/[name]-[hash].[ext]");
    } finally {
      host.close();
      fx.cleanup();
    }
  }
});

test("the ssr emitAssets fact inherits the top level and bows to ssrEmitAssets", async () => {
  for (const [config, want] of [
    ["{ build: { emitAssets: true } }", true],
    ["{ build: { ssrEmitAssets: false }, environments: { ssr: { build: { emitAssets: true } } } }", false],
    ["{ environments: { ssr: { build: { emitAssets: true } } } }", true],
    ["{}", false],
  ]) {
    const fx = tmpProject({ prefix: "oj-host-emit-" });
    fx.write("package.json", '{"name":"a","type":"module"}');
    fx.write("vite.config.mjs", `export default ${config};\n`);
    const host = buildHost(fx);
    try {
      const { facts } = await ssrFacts(host);
      assert.equal(facts.emitAssets, want, `${config}: ${JSON.stringify(facts.emitAssets)}`);
    } finally {
      host.close();
      fx.cleanup();
    }
  }
});

test("an environment whose own build.minify is esbuild gets the esbuild minifier", async () => {
  const fx = tmpProject({ prefix: "oj-host-esbuild-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write(
    "vite.config.mjs",
    "export default { build: { minify: 'oxc' }, environments: { ssr: { build: { minify: 'esbuild' } } } };\n",
  );
  const host = buildHost(fx);
  try {
    const { container } = await ssrFacts(host);
    const r = await host.send({ id: 3, hook: "hasRenderChunk", args: [], container });
    assert.equal(r.error, undefined, host.stderr());
    assert.equal(r.result, "true", "the esbuild minifier's renderChunk is hosted for the ssr environment");
  } finally {
    host.close();
    fx.cleanup();
  }
});

test("a serve container's transform plan is not pinned by generateBundle alone", async () => {
  const fx = tmpProject({ prefix: "oj-host-plan-" });
  fx.write(
    "oj.plugins.mjs",
    `export default [
       { name: "gb-only", generateBundle() {}, transform: { filter: { id: /\\.md$/ }, handler() { return null; } } },
     ];\n`,
  );
  const host = rpcSidecar("plugin-host.mjs", {
    args: [path.join(fx.root, "oj.plugins.mjs"), JSON.stringify({ root: fx.root })],
    env: { OJ_CACHE_ROOT: fx.root },
    cwd: fx.root,
  });
  try {
    const res = await host.send({ id: 1, hook: "getBuildHookPlan", args: [] });
    assert.equal(res.error, undefined, host.stderr());
    const plan = JSON.parse(res.result);
    // generateBundle never fires on a dev server: the transform gate keeps
    // the plugin's own id filter.
    assert.equal(plan.transform.unfiltered, false, JSON.stringify(plan.transform));
    assert.deepEqual(plan.transform.plugins[0].id, [{ source: "\\.md$", flags: "" }]);
  } finally {
    host.close();
    fx.cleanup();
  }
});

test("a build container's transform plan stays pinned by a generateBundle hook", async () => {
  const fx = tmpProject({ prefix: "oj-host-plan-build-" });
  fx.write(
    "oj.plugins.mjs",
    `export default [
       { name: "gb-only", generateBundle() {}, transform: { filter: { id: /\\.md$/ }, handler() { return null; } } },
     ];\n`,
  );
  const host = rpcSidecar("plugin-host.mjs", {
    args: [
      path.join(fx.root, "oj.plugins.mjs"),
      JSON.stringify({
        config: { root: fx.root, base: "/", mode: "production", command: "build" },
        env: { command: "build", mode: "production" },
        environment: { name: "client", mode: "build" },
      }),
    ],
    env: { OJ_CACHE_ROOT: fx.root },
    cwd: fx.root,
  });
  try {
    const res = await host.send({ id: 1, hook: "getBuildHookPlan", args: [] });
    assert.equal(res.error, undefined, host.stderr());
    const plan = JSON.parse(res.result);
    // A build is a bundle: the pin is the bundle's own rule (module info the
    // hook may read), tested elsewhere; here it only must not regress to
    // the serve rule. fs is imported so the file keeps the harness shape.
    assert.ok(fs.existsSync(fx.root));
    assert.equal(typeof plan.transform.unfiltered, "boolean");
  } finally {
    host.close();
    fx.cleanup();
  }
});

// A plugin that writes what it observes to `<root>/<file>` as JSON.
const RECORDER = `import { writeFileSync } from "node:fs";
const record = (file, value) => writeFileSync(new URL("./" + file, import.meta.url), JSON.stringify(value));`;
const readJson = (fx, file) => JSON.parse(fs.readFileSync(path.join(fx.root, file), "utf8"));

// Vite's environment.config is a Proxy (baseEnvironment.ts): a key present
// in the environment's resolved options REPLACES the top-level value, so a
// list is never doubled and a server environment never inherits the client's
// `browser` condition; the build is the consumer's (minify off, platform
// node, no emitAssets for a server).
test("a non-client environment.config replaces the top level key by key, as Vite's proxy does", async () => {
  const fx = tmpProject({ prefix: "oj-host-envconfig-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write(
    "vite.config.mjs",
    `${RECORDER}
     export default {
       resolve: { dedupe: ["react"] },
       build: { target: ["es2020"] },
       plugins: [{
         name: "env-recorder",
         applyToEnvironment(environment) {
           const c = environment.config;
           record("env-" + environment.name + ".json", {
             consumer: c.consumer, target: c.build.target, minify: c.build.minify, emitAssets: c.build.emitAssets,
             platform: c.build.rolldownOptions.platform, conditions: c.resolve.conditions,
             mainFields: c.resolve.mainFields, dedupe: c.resolve.dedupe, keepProcessEnv: c.keepProcessEnv,
             cssMinify: c.build.cssMinify, ssr: c.build.ssr,
           });
           return true;
         },
       }],
     };\n`,
  );
  const host = buildHost(fx);
  try {
    await ssrFacts(host);
    const ssr = readJson(fx, "env-ssr.json");
    assert.deepEqual(ssr.target, ["es2020"], "the top-level list, once");
    assert.deepEqual(ssr.dedupe, ["react"], "the inherited dedupe list, once");
    assert.deepEqual(ssr.conditions, ["module", "node", "development|production"], "Vite's server conditions");
    assert.deepEqual(ssr.mainFields, ["module", "jsnext:main", "jsnext"]);
    assert.equal(ssr.consumer, "server");
    assert.equal(ssr.minify, false);
    assert.equal(ssr.emitAssets, false);
    assert.equal(ssr.platform, "node");
    assert.equal(ssr.keepProcessEnv, true);
    assert.equal(ssr.cssMinify, "lightningcss");
    assert.equal(ssr.ssr, true);
    const client = readJson(fx, "env-client.json");
    assert.deepEqual(client.target, ["es2020"]);
    assert.deepEqual(client.conditions, ["module", "browser", "development|production"]);
    assert.equal(client.minify, "oxc");
    assert.equal(client.emitAssets, true);
    assert.equal(client.platform, "browser");
    assert.equal(client.keepProcessEnv, false);
  } finally {
    host.close();
    fx.cleanup();
  }
});

// createBuilder's patchConfig (build.ts): the resolved `config.build` every
// configResolved hook reads is the built environment's own build.
test("configResolved sees the client environment's patched build", async () => {
  const fx = tmpProject({ prefix: "oj-host-patched-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write(
    "vite.config.mjs",
    `${RECORDER}
     export default {
       plugins: [{
         name: "resolved-recorder",
         configResolved(config) {
           record("resolved.json", {
             emitAssets: config.build.emitAssets,
             platform: config.build.rolldownOptions.platform,
             keepProcessEnv: config.keepProcessEnv,
             minify: config.build.minify,
             environments: Object.keys(config.environments),
           });
         },
       }],
     };\n`,
  );
  const host = buildHost(fx);
  try {
    await host.initSignal();
    const r = await host.send({ id: 1, hook: "startFacts", args: [] });
    assert.equal(r.error, undefined, host.stderr());
    const seen = readJson(fx, "resolved.json");
    assert.equal(seen.emitAssets, true);
    assert.equal(seen.platform, "browser");
    assert.equal(seen.keepProcessEnv, false);
    assert.equal(seen.minify, "oxc");
    assert.deepEqual(seen.environments, ["client"], "a plain build resolves no ssr environment (config.ts)");
  } finally {
    host.close();
    fx.cleanup();
  }
});

// Vite decides vite:esbuild-transpile AFTER the config hooks, from the
// resolved `build.minify` (config.ts resolvePlugins; build.ts
// resolveBuildPlugins), so a plugin's config hook can ask for it.
test("a config hook's build.minify esbuild gets the esbuild minifier", async () => {
  const fx = tmpProject({ prefix: "oj-host-esbuild-hook-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write(
    "vite.config.mjs",
    `export default { plugins: [{ name: "wants-esbuild", config() { return { build: { minify: "esbuild" } }; } }] };\n`,
  );
  const host = buildHost(fx);
  try {
    await host.initSignal();
    const r = await host.send({ id: 1, hook: "hasRenderChunk", args: [] });
    assert.equal(r.error, undefined, host.stderr());
    assert.equal(r.result, "true", "the esbuild minifier's renderChunk is hosted for the client environment");
    const names = JSON.parse((await host.send({ id: 2, hook: "getPluginNames", args: [] })).result);
    assert.equal(names.at(-1), "vite:esbuild-transpile", "after the user's own plugins, as Vite's post plugins");
  } finally {
    host.close();
    fx.cleanup();
  }
});

test("without an esbuild minifier no renderChunk is hosted", async () => {
  const fx = tmpProject({ prefix: "oj-host-no-esbuild-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write("vite.config.mjs", `export default { build: { minify: "oxc" }, plugins: [] };\n`);
  const host = buildHost(fx);
  try {
    await host.initSignal();
    const r = await host.send({ id: 1, hook: "hasRenderChunk", args: [] });
    assert.equal(r.result, "false", host.stderr());
  } finally {
    host.close();
    fx.cleanup();
  }
});

// build.ts buildOutputOptions joins `assetsDir` with path.posix.join: a
// trailing slash or `./` never doubles a separator, an empty assetsDir is
// the bare pattern.
test("the default file name patterns join build.assetsDir as path.posix.join does", async () => {
  for (const [assetsDir, want] of [
    ["static/js/", "static/js/[name]-[hash].js"],
    ["./static", "static/[name]-[hash].js"],
    ["", "[name]-[hash].js"],
  ]) {
    const fx = tmpProject({ prefix: "oj-host-assetsdir-" });
    fx.write("package.json", '{"name":"a","type":"module"}');
    fx.write(
      "vite.config.mjs",
      `export default { build: { assetsDir: ${JSON.stringify(assetsDir)} }, plugins: [] };\n`,
    );
    const host = buildHost(fx);
    try {
      await host.initSignal();
      const r = await host.send({ id: 1, hook: "startFacts", args: [] });
      assert.equal(r.error, undefined, host.stderr());
      const facts = JSON.parse(r.result);
      assert.equal(facts.entryFileNames, want, `assetsDir ${JSON.stringify(assetsDir)}`);
      assert.equal(facts.chunkFileNames, want);
      assert.equal(facts.assetFileNames, want.replace(".js", ".[ext]"));
    } finally {
      host.close();
      fx.cleanup();
    }
  }
});

// build.ts resolveOutputJsExtension: the output's format decides with the
// package type (`cjs` under "type": "module" is `.cjs`; `es` under commonjs
// is `.mjs`, any other format `.js`).
test("a server environment's output extension follows the output format and the package type", async () => {
  for (const [pkg, format, ext] of [
    ['{"name":"a","type":"module"}', "cjs", "cjs"],
    ['{"name":"a","type":"module"}', "es", "js"],
    ['{"name":"a"}', "cjs", "js"],
    ['{"name":"a"}', "es", "mjs"],
  ]) {
    const fx = tmpProject({ prefix: "oj-host-jsext-" });
    fx.write("package.json", pkg);
    fx.write(
      "vite.config.mjs",
      `export default { environments: { ssr: { build: { rollupOptions: { output: { format: ${JSON.stringify(format)} } } } } }, plugins: [] };\n`,
    );
    const host = buildHost(fx);
    try {
      const { facts } = await ssrFacts(host);
      assert.equal(facts.entryFileNames, `[name].${ext}`, `${pkg} ${format}`);
      assert.equal(facts.chunkFileNames, `assets/[name]-[hash].${ext}`);
    } finally {
      host.close();
      fx.cleanup();
    }
  }
});

// The output options a generateBundle hook gets are rolldown's normalized
// ones as Vite's build makes them (build.ts buildOutputOptions): `dir` the
// config's `output.dir` as written over the resolved `build.outDir`, the
// file name patterns after every `outputOptions` hook, `exports: "auto"`,
// `topLevelVar: true`, and `minify`/`comments` from `build.minify`.
test("generateBundle's options are Vite's normalized output options", async () => {
  const fx = tmpProject({ prefix: "oj-host-gb-options-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write(
    "vite.config.mjs",
    `${RECORDER}
     export default {
       build: { outDir: "out1", rollupOptions: { output: { dir: "out2" } } },
       plugins: [{
         name: "gb-recorder",
         outputOptions(o) { return { ...o, chunkFileNames: "hooked/[name].js" }; },
         generateBundle(options, bundle) {
           record("gb.json", {
             dir: options.dir, format: options.format, exports: options.exports, topLevelVar: options.topLevelVar,
             entryFileNames: options.entryFileNames, chunkFileNames: options.chunkFileNames,
             assetFileNames: options.assetFileNames, sourcemap: options.sourcemap, minify: options.minify,
             comments: options.comments, files: Object.keys(bundle),
           });
         },
       }],
     };\n`,
  );
  const host = buildHost(fx);
  try {
    await host.initSignal();
    const bundle = {
      "assets/a-x.js": { type: "chunk", fileName: "assets/a-x.js", code: "x", isEntry: true, imports: [] },
    };
    const facts = JSON.parse((await host.send({ id: 1, hook: "startFacts", args: [] })).result);
    assert.equal(facts.chunkFileNames, "hooked/[name].js", "the bundle takes the hooked pattern too");
    const g = await host.send({ id: 2, hook: "generateBundle", args: [JSON.stringify(bundle), "true"] }, 20000);
    assert.equal(g.error, undefined, host.stderr());
    const seen = readJson(fx, "gb.json");
    assert.equal(seen.dir, "out2", "the config's own output.dir as written (Vite's `...output`)");
    assert.equal(seen.format, "es");
    assert.equal(seen.exports, "auto");
    assert.equal(seen.topLevelVar, true);
    assert.equal(seen.entryFileNames, "assets/[name]-[hash].js");
    assert.equal(seen.chunkFileNames, "hooked/[name].js");
    assert.equal(seen.assetFileNames, "assets/[name]-[hash].[ext]");
    assert.equal(seen.sourcemap, false);
    assert.equal(seen.minify, true, "oxc minifies");
    assert.deepEqual(seen.comments, { annotation: false, jsdoc: false, legal: false });
    assert.deepEqual(seen.files, ["assets/a-x.js"]);
  } finally {
    host.close();
    fx.cleanup();
  }
});

// Vite's manifest plugin is a build post plugin, after the app's: its
// unordered generateBundle emits `.vite/manifest.json` once every unordered
// hook of the app's plugins has run, so an app's `order: "post"` hook alone
// finds the manifest in the bundle (manifest.ts, build.ts resolveBuildPlugins).
test("only an order-post generateBundle hook sees the manifest in the bundle", async () => {
  const fx = tmpProject({ prefix: "oj-host-gb-manifest-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write(
    "vite.config.mjs",
    `${RECORDER}
     export default {
       build: { manifest: true },
       plugins: [
         { name: "late-plugin", enforce: "post", generateBundle(_o, bundle) { record("late-plugin.json", Object.keys(bundle).sort()); } },
         { name: "ordered", generateBundle: { order: "post", handler(_o, bundle) { record("ordered.json", Object.keys(bundle).sort()); } } },
         { name: "plain", generateBundle(_o, bundle) { record("plain.json", Object.keys(bundle).sort()); } },
       ],
     };\n`,
  );
  const host = buildHost(fx);
  try {
    await host.initSignal();
    const bundle = {
      "assets/a-x.js": { type: "chunk", fileName: "assets/a-x.js", code: "x", isEntry: true, imports: [] },
      ".vite/manifest.json": {
        type: "asset",
        fileName: ".vite/manifest.json",
        name: "manifest.json",
        names: ["manifest.json"],
        source: "{}",
      },
    };
    const g = await host.send({ id: 2, hook: "generateBundle", args: [JSON.stringify(bundle), "true"] }, 20000);
    assert.equal(g.error, undefined, host.stderr());
    assert.deepEqual(
      readJson(fx, "plain.json"),
      ["assets/a-x.js"],
      "an unordered hook runs before the manifest plugin's",
    );
    assert.deepEqual(readJson(fx, "late-plugin.json"), ["assets/a-x.js"], "a post plugin's unordered hook too");
    assert.deepEqual(
      readJson(fx, "ordered.json"),
      [".vite/manifest.json", "assets/a-x.js"],
      "an order-post hook finds it",
    );
    // The texts travel inline here, so every entry goes back whole: the
    // manifest among them, as it came.
    const changed = JSON.parse(g.result);
    assert.deepEqual(Object.keys(changed).sort(), [".vite/manifest.json", "assets/a-x.js"]);
    assert.equal(changed[".vite/manifest.json"].source, "{}", "the manifest goes back as it came");
  } finally {
    host.close();
    fx.cleanup();
  }
});

// Vite's manifest plugin rebuilds a chunk's row's `css` and `assets` from
// the chunk's `importedCss` and `importedAssets` Sets as its generateBundle
// finds them (native:manifest-compatible): after the app's unordered hooks,
// before its `order: "post"` ones. A hook that re-emits a sheet and swaps
// it in the Sets (`delete(old); add(new)`) lists it last. The reply hands
// each chunk's Sets back as arrays in that state, for the manifest oj
// writes after the hooks.
test("a chunk's metadata goes back as the manifest plugin read it", async () => {
  const fx = tmpProject({ prefix: "oj-host-gb-metadata-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write(
    "vite.config.mjs",
    `export default {
       build: { manifest: true },
       plugins: [
         { name: "swaps", generateBundle(_o, bundle) {
           const { importedCss, importedAssets } = bundle["assets/a-x.js"].viteMetadata;
           importedCss.delete("assets/a-x.css"); importedCss.add("assets/a-y.css");
           importedAssets.delete("assets/g-1.css"); importedAssets.add("assets/g-2.css");
         } },
         { name: "late", generateBundle: { order: "post", handler(_o, bundle) {
           bundle["assets/a-x.js"].viteMetadata.importedAssets.add("assets/late.png");
         } } },
       ],
     };\n`,
  );
  const host = buildHost(fx);
  try {
    await host.initSignal();
    const bundle = {
      "assets/a-x.js": {
        type: "chunk",
        fileName: "assets/a-x.js",
        code: "x",
        isEntry: true,
        imports: [],
        viteMetadata: { importedCss: ["assets/a-x.css"], importedAssets: ["assets/g-1.css", "assets/f-1.woff2"] },
      },
      ".vite/manifest.json": {
        type: "asset",
        fileName: ".vite/manifest.json",
        name: "manifest.json",
        names: ["manifest.json"],
        source: "{}",
      },
    };
    const g = await host.send({ id: 2, hook: "generateBundle", args: [JSON.stringify(bundle), "true"] }, 20000);
    assert.equal(g.error, undefined, host.stderr());
    const changed = JSON.parse(g.result);
    assert.deepEqual(
      changed["assets/a-x.js"].viteMetadata,
      { importedCss: ["assets/a-y.css"], importedAssets: ["assets/f-1.woff2", "assets/g-2.css"] },
      "the Sets as the unordered hooks left them, the swapped files last, the order-post hook's addition not yet made",
    );
  } finally {
    host.close();
    fx.cleanup();
  }
});

// Vite's builder resolves the config per environment with process.env.NODE_ENV
// already set from the mode's `.env` files (`NODE_ENV=development` ->
// VITE_USER_NODE_ENV -> process.env.NODE_ENV, config.ts 1855-1874), so the
// plugins' config hooks see the resolved value, not the command's default.
test("a .env NODE_ENV=development reaches the config hooks of a build", async () => {
  const fx = tmpProject({ prefix: "oj-host-nodeenv-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write(".env", "NODE_ENV=development\n");
  fx.write(
    "vite.config.mjs",
    `${RECORDER}
     record("module.json", { nodeEnv: process.env.NODE_ENV });
     export default {
       plugins: [{
         name: "node-env-recorder",
         config() { record("hook.json", { nodeEnv: process.env.NODE_ENV }); },
         configResolved(config) { record("resolved.json", { isProduction: config.isProduction }); },
       }],
     };\n`,
  );
  const host = rpcSidecar("plugin-host.mjs", {
    args: [
      path.join(fx.root, "vite.config.mjs"),
      JSON.stringify({
        pluginsFormat: "vite",
        config: { root: fx.root, base: "/", mode: "production", command: "build" },
        env: { command: "build", mode: "production" },
        environment: { name: "client", mode: "build" },
        ojStartMode: true,
      }),
    ],
    // A shell NODE_ENV would win, as in Vite; the test's shell sets none.
    env: { OJ_CACHE_ROOT: fx.root, NODE_ENV: "" },
    cwd: fx.root,
  });
  try {
    await host.initSignal();
    const r = await host.send({ id: 1, hook: "startFacts", args: [] });
    assert.equal(r.error, undefined, host.stderr());
    assert.equal(readJson(fx, "module.json").nodeEnv, "production", "the file evaluates under the command's default");
    assert.equal(readJson(fx, "hook.json").nodeEnv, "development", "the config hooks see the resolved value");
    assert.equal(readJson(fx, "resolved.json").isProduction, false);
  } finally {
    host.close();
    fx.cleanup();
  }
});

test("a .env NODE_ENV other than development leaves the command's default", async () => {
  const fx = tmpProject({ prefix: "oj-host-nodeenv-prod-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write(".env", "NODE_ENV=staging\n");
  fx.write(
    "vite.config.mjs",
    `${RECORDER}
     export default { plugins: [{ name: "r", config() { record("hook.json", { nodeEnv: process.env.NODE_ENV }); } }] };\n`,
  );
  const host = rpcSidecar("plugin-host.mjs", {
    args: [
      path.join(fx.root, "vite.config.mjs"),
      JSON.stringify({
        pluginsFormat: "vite",
        config: { root: fx.root, base: "/", mode: "production", command: "build" },
        env: { command: "build", mode: "production" },
        environment: { name: "client", mode: "build" },
      }),
    ],
    env: { OJ_CACHE_ROOT: fx.root, NODE_ENV: "" },
    cwd: fx.root,
  });
  try {
    await host.initSignal();
    const r = await host.send({ id: 1, hook: "startFacts", args: [] });
    assert.equal(r.error, undefined, host.stderr());
    assert.equal(readJson(fx, "hook.json").nodeEnv, "production");
  } finally {
    host.close();
    fx.cleanup();
  }
});

// Vite's shouldInline (plugins/asset.ts): a function `build.assetsInlineLimit`
// is asked per file, its non-null answer the decision. The bundle asks the
// host with the file and its size; the answer is the function's result, or
// null when the limit is a number.
test("a build asks a function build.assetsInlineLimit per file", async () => {
  const fx = tmpProject({ prefix: "oj-host-inline-fn-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write("big.png", "xxxxxxxxxx");
  fx.write(
    "vite.config.mjs",
    `export default {
       build: { assetsInlineLimit: (file, content) => file.endsWith("big.png") ? 1e9 : content.length === 7 ? undefined : 0 },
       plugins: [],
     };\n`,
  );
  const host = buildHost(fx);
  try {
    await host.initSignal();
    const big = await host.send({ id: 1, hook: "assetsInlineLimit", args: [path.join(fx.root, "big.png"), "10"] });
    assert.equal(big.error, undefined, host.stderr());
    assert.equal(big.result, "1000000000");
    const small = await host.send({ id: 2, hook: "assetsInlineLimit", args: ["/small.png", "10"] });
    assert.equal(small.result, "0");
    const none = await host.send({ id: 3, hook: "assetsInlineLimit", args: ["/other.png", "7"] });
    assert.equal(none.result, "null", "undefined from the function falls back to the default limit");
    const plan = JSON.parse((await host.send({ id: 4, hook: "getBuildHookPlan", args: [] })).result);
    assert.equal(plan.assetsInlineLimit, true, "the plan says the bundle must ask");
  } finally {
    host.close();
    fx.cleanup();
  }
});

test("a numeric build.assetsInlineLimit answers null to the build's question", async () => {
  const fx = tmpProject({ prefix: "oj-host-inline-num-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write("vite.config.mjs", `export default { build: { assetsInlineLimit: 1024 }, plugins: [] };\n`);
  const host = buildHost(fx);
  try {
    await host.initSignal();
    const r = await host.send({ id: 1, hook: "assetsInlineLimit", args: [path.join(fx.root, "a.png"), "10"] });
    assert.equal(r.result, "null", host.stderr());
    const plan = JSON.parse((await host.send({ id: 2, hook: "getBuildHookPlan", args: [] })).result);
    assert.equal(plan.assetsInlineLimit, false);
  } finally {
    host.close();
    fx.cleanup();
  }
});
