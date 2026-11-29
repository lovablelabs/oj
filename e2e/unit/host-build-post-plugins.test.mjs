// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim
//
// Vite's build post plugins as the host adds them per environment (build.ts
// resolveBuildPlugins): vite:build-import-analysis's renderChunk, which sets
// the preload helper's modern flag after the app's plugins and before
// esbuild's minify, hosted only beside a renderChunk the host runs anyway;
// vite:esbuild-transpile for a `?worker` bundle, decided on the top-level
// `build.minify` under shared plugins and on the environment's otherwise;
// a binary asset emitted from a hook, carried as bytes; and the
// `sourcemapDebugIds` fact.
import { test } from "node:test";
import assert from "node:assert/strict";
import path from "node:path";
import { rpcSidecar, tmpProject } from "./harness.mjs";

function buildHost(fx, { startMode = true } = {}) {
  return rpcSidecar("plugin-host.mjs", {
    args: [
      path.join(fx.root, "vite.config.mjs"),
      JSON.stringify({
        pluginsFormat: "vite",
        config: { root: fx.root, base: "/", mode: "production", command: "build" },
        env: { command: "build", mode: "production" },
        environment: { name: "client", mode: "build" },
        ojStartMode: startMode,
      }),
    ],
    env: { OJ_CACHE_ROOT: fx.root },
    cwd: fx.root,
  });
}

let nextId = 100;
async function call(host, hook, args = [], container) {
  const msg = { id: nextId++, hook, args };
  if (container !== undefined) msg.container = container;
  const r = await host.send(msg);
  assert.equal(r.error, undefined, host.stderr());
  return r.result;
}

async function workerHasRenderChunk(host) {
  const opened = await call(host, "openWorkerContainer", [JSON.stringify([])]);
  return call(host, "hasRenderChunk", [], Number(opened));
}

test("a hosted renderChunk brings the modern flag's plugin after the app's plugins, which see the flag unset", async () => {
  const fx = tmpProject({ prefix: "oj-host-modern-flag-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write(
    "vite.config.mjs",
    `export default {
  build: { minify: "oxc" },
  plugins: [
    { name: "hashes", renderChunk(code) { return { code: code.replace("y()", code.includes("__VITE_IS_MODERN__") ? "unset()" : "set()"), map: null }; } },
    { name: "late", enforce: "post", renderChunk() { return null; } },
  ],
};\n`,
  );
  const host = buildHost(fx);
  try {
    await host.initSignal();
    assert.equal(await call(host, "hasRenderChunk"), "true");
    const names = JSON.parse(await call(host, "getPluginNames"));
    assert.deepEqual(names.slice(-3), ["hashes", "late", "vite:build-import-analysis"], names.join(","));
    const out = JSON.parse(
      await call(host, "renderChunk", [
        "if (__VITE_IS_MODERN__ && deps) y();",
        JSON.stringify({ fileName: "assets/a.js", name: "a" }),
        "es",
      ]),
    );
    // Padded to the flag's length (importAnalysisBuild.ts isModernWithPadding).
    assert.equal(out.code, `if (true${" ".repeat(14)} && deps) unset();`);
  } finally {
    host.close();
    fx.cleanup();
  }
});

test("without a hosted renderChunk the modern flag stays with the bundler", async () => {
  const fx = tmpProject({ prefix: "oj-host-modern-flag-none-" });
  fx.write("package.json", '{"name":"a","type":"module"}');
  fx.write(
    "vite.config.mjs",
    `export default { build: { minify: "oxc" }, plugins: [{ name: "quiet", transform() { return null; } }] };\n`,
  );
  const host = buildHost(fx);
  try {
    await host.initSignal();
    assert.equal(await call(host, "hasRenderChunk"), "false");
    const names = JSON.parse(await call(host, "getPluginNames"));
    assert.ok(!names.includes("vite:build-import-analysis"), names.join(","));
  } finally {
    host.close();
    fx.cleanup();
  }
});

test("under shared plugins a worker's esbuild minifier follows the top-level build.minify, as the client's own follows the environment's", async () => {
  for (const [label, config, startMode, client, worker] of [
    [
      "a Start app, the client environment on esbuild",
      `{ environments: { client: { build: { minify: "esbuild" } } } }`,
      true,
      "true",
      "false",
    ],
    ["a Start app, the top level on esbuild", `{ build: { minify: "esbuild" } }`, true, "true", "true"],
    [
      "no builder, the client environment on esbuild",
      `{ environments: { client: { build: { minify: "esbuild" } } } }`,
      false,
      "true",
      "true",
    ],
    [
      "a builder sharing plugins, the client environment on esbuild",
      `{ builder: { sharedPlugins: true }, environments: { client: { build: { minify: "esbuild" } } } }`,
      false,
      "true",
      "false",
    ],
  ]) {
    const fx = tmpProject({ prefix: "oj-host-worker-esbuild-" });
    fx.write("package.json", '{"name":"a","type":"module"}');
    fx.write("vite.config.mjs", `export default ${config};\n`);
    const host = buildHost(fx, { startMode });
    try {
      await host.initSignal();
      assert.equal(await call(host, "hasRenderChunk"), client, `${label}: the client`);
      assert.equal(await workerHasRenderChunk(host), worker, `${label}: the worker`);
    } finally {
      host.close();
      fx.cleanup();
    }
  }
});

test("a binary asset emitted from a hook travels as its bytes, under a hashed name", async () => {
  const fx = tmpProject({ prefix: "oj-host-binary-emit-" });
  fx.write(
    "oj.plugins.mjs",
    `export default [{
       name: "emits-bytes",
       transform(code, id) {
         if (!id.endsWith("blob.js")) return null;
         const r = this.emitFile({ type: "asset", name: "blob.bin", source: new Uint8Array([0, 255, 1, 128]) });
         return "export const f = " + JSON.stringify(this.getFileName(r)) + ";";
       },
     }];\n`,
  );
  const host = rpcSidecar("plugin-host.mjs", {
    args: [path.join(fx.root, "oj.plugins.mjs"), JSON.stringify({ root: fx.root })],
    env: { OJ_CACHE_ROOT: fx.root },
    cwd: fx.root,
  });
  try {
    const out = JSON.parse(await call(host, "transform", ["", path.join(fx.root, "blob.js")]));
    assert.match(out.code, /^export const f = "assets\/blob-[\w-]{8}\.bin";$/);
    const files = JSON.parse(await call(host, "getEmittedFiles"));
    assert.equal(files.length, 1);
    assert.match(files[0].fileName, /^assets\/blob-[\w-]{8}\.bin$/);
    assert.ok(files[0].source.startsWith("\0base64:"), JSON.stringify(files[0].source));
    assert.deepEqual([...Buffer.from(files[0].source.slice("\0base64:".length), "base64")], [0, 255, 1, 128]);
  } finally {
    host.close();
    fx.cleanup();
  }
});

test("the sourcemapDebugIds fact reads the environment's rolldown output options", async () => {
  for (const [config, want] of [
    [`{ build: { rolldownOptions: { output: { sourcemapDebugIds: true } } } }`, true],
    [`{ environments: { client: { build: { rolldownOptions: { output: { sourcemapDebugIds: false } } } } } }`, false],
    [`{ build: {} }`, null],
  ]) {
    const fx = tmpProject({ prefix: "oj-host-debug-ids-" });
    fx.write("package.json", '{"name":"a","type":"module"}');
    fx.write("vite.config.mjs", `export default ${config};\n`);
    const host = buildHost(fx);
    try {
      await host.initSignal();
      const facts = JSON.parse(await call(host, "startFacts"));
      assert.equal(facts.sourcemapDebugIds, want, config);
    } finally {
      host.close();
      fx.cleanup();
    }
  }
});
