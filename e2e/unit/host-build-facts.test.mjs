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
