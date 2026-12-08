// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

// The plugin host reports a changed file that no runner-backed module graph
// knows ("matched no module in any runner environment"): under a runner the
// graph may be serving a stale copy (a casing or symlink spelling). Without
// a runner-backed environment (a plain app, a TanStack Start app whose pages
// oj serves itself) every environment is oj's stand-in, the walk owns no
// graph, and the line fired on every save of every file: log noise on the
// hottest path. It must be quiet there, and keep reporting where a runner
// graph exists.

import { test } from "node:test";
import assert from "node:assert/strict";
import path from "node:path";
import { rpcSidecar, tmpProject } from "./harness.mjs";

const UNMATCHED = "matched no module in any runner environment";
const UNMATCHED_RE = /matched no module in any runner environment/;

async function postChanges(port, changes) {
  const res = await fetch(`http://127.0.0.1:${port}/__oj_invalidate`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ changes }),
  });
  assert.equal(res.status, 200);
  return res.json();
}

test("a change under a host without a runner-backed environment is not reported unmatched", async () => {
  const fx = tmpProject({ prefix: "oj-inv-no-runner-" });
  fx.write("src/app.tsx", "export const a = 1;\n");
  fx.write("tsconfig.tsbuildinfo", "{}\n");
  // A middleware so the middleware server (and /__oj_invalidate) comes up;
  // no plugin declares a dev environment, so client and ssr are stand-ins.
  fx.write(
    "oj.plugins.mjs",
    `export default [{
       name: "with-middleware",
       configureServer(server) {
         server.middlewares.use((req, res, next) => next());
       },
     }];\n`,
  );
  const host = rpcSidecar("plugin-host.mjs", {
    args: [path.join(fx.root, "oj.plugins.mjs"), JSON.stringify({ root: fx.root })],
    env: { OJ_CACHE_ROOT: fx.root },
    cwd: fx.root,
  });
  try {
    const pushed = await host.serveInfo();
    assert.equal(pushed.runnerEnvironments, false, "no runner-backed environment came up");
    const changes = [
      { path: path.join(fx.root, "src/app.tsx"), type: "update" },
      { path: path.join(fx.root, "tsconfig.tsbuildinfo"), type: "update" },
      { path: path.join(fx.root, "src/new.tsx"), type: "create" },
    ];
    // Twice, as oj sends each edit (the early send and the settled batch).
    assert.deepEqual(await postChanges(pushed.middlewarePort, changes), { matched: 0 });
    assert.deepEqual(await postChanges(pushed.middlewarePort, changes), { matched: 0 });
    // The reply is the ack of the walk; its line, if any, can still be in the
    // stderr pipe, so give it a moment before asserting absence.
    const quiet = await host.waitStderr(UNMATCHED_RE, 300);
    assert.ok(!quiet.includes(UNMATCHED), `nothing to report without a runner graph:\n${quiet}`);
  } finally {
    host.close();
    fx.cleanup();
  }
});

test("a change no runner-backed graph knows is still reported, once per file", async () => {
  const fx = tmpProject({ prefix: "oj-inv-runner-miss-" });
  fx.write("src/route.ts", "export const r = 1;\n");
  fx.write("src/other.ts", "export const o = 1;\n");
  // A stub vite whose worker environment's graph holds src/route.ts and
  // nothing else, as a runner that loaded one module.
  fx.pkg("vite", "index.mjs", {
    "index.mjs": `
      export function resolveConfig(inline) {
        const root = inline.root;
        const file = root + "/src/route.ts";
        const route = { id: file, url: "/src/route.ts", file, type: "js",
                        importers: new Set(), acceptedHmrDeps: new Set(), acceptedHmrExports: null,
                        isSelfAccepting: true, importedBindings: null, invalidations: [] };
        const byFile = new Map([[file, new Set([route])]]);
        return {
          root,
          logger: { info() {}, warn() {}, warnOnce() {}, error() {} },
          environments: {
            worker: {
              dev: {
                createEnvironment: (name) => ({
                  name,
                  moduleGraph: {
                    getModulesByFile(f) { return byFile.get(f); },
                    onFileChange() {},
                    invalidateModule() {},
                  },
                  hot: { send() {}, on() {}, handleInvoke() {} },
                  init() {},
                }),
              },
            },
          },
        };
      }
      export class DevEnvironment {}
    `,
  });
  fx.write(
    "oj.plugins.mjs",
    `export default [{
       name: "fake-runner:dev",
       config: () => ({ environments: { worker: { dev: { createEnvironment: () => ({}) } } } }),
       configureServer(server) {
         server.middlewares.use((req, res, next) => next());
       },
     }];\n`,
  );
  const host = rpcSidecar("plugin-host.mjs", {
    args: [
      path.join(fx.root, "oj.plugins.mjs"),
      JSON.stringify({
        config: { root: fx.root },
        env: { command: "serve", mode: "development" },
        environment: { name: "client" },
      }),
    ],
    env: { OJ_CACHE_ROOT: fx.root },
    cwd: fx.root,
  });
  try {
    const pushed = await host.serveInfo();
    assert.equal(pushed.runnerEnvironments, true, "the worker environment came up");
    const known = path.join(fx.root, "src/route.ts");
    const unknown = path.join(fx.root, "src/other.ts");
    assert.deepEqual(await postChanges(pushed.middlewarePort, [{ path: known, type: "update" }]), { matched: 1 });
    const afterKnown = await host.waitStderr(UNMATCHED_RE, 300);
    assert.ok(!afterKnown.includes(UNMATCHED), `a matched change is not reported:\n${afterKnown}`);
    assert.deepEqual(await postChanges(pushed.middlewarePort, [{ path: unknown, type: "update" }]), { matched: 0 });
    fx.write("src/other.ts", "export const o = 2;\n");
    assert.deepEqual(await postChanges(pushed.middlewarePort, [{ path: unknown, type: "update" }]), { matched: 0 });
    // The reply can beat the stderr pipe under load: wait for the line.
    const lines = (await host.waitStderr(UNMATCHED_RE)).split("\n").filter((l) => l.includes(UNMATCHED));
    assert.equal(lines.length, 1, `the unknown file is reported once:\n${host.stderr()}`);
    assert.ok(lines[0].includes(unknown), `the line names the file: ${lines[0]}`);
  } finally {
    host.close();
    fx.cleanup();
  }
});
