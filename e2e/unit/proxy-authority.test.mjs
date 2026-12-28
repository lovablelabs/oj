// SPDX-License-Identifier: MIT

import { test } from "node:test";
import assert from "node:assert/strict";
import http from "node:http";
import net from "node:net";
import path from "node:path";
import { rpcSidecar, tmpProject } from "./harness.mjs";

const listen = async (server) => {
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  return server.address().port;
};
const close = (server) => new Promise((resolve) => server.close(resolve));

test("the Node proxy resolves relative redirects against the configured authority", { timeout: 30_000 }, async () => {
  const seen = [];
  let unintendedHits = 0;
  // Accept even non-origin-form request targets, so the pre-fix @ request
  // receives the same ordinary relative redirect as a normal request.
  const upstream = net.createServer((socket) => {
    let data = "";
    socket.on("data", (chunk) => {
      data += chunk.toString();
      if (!data.includes("\r\n\r\n")) return;
      const request = data.split("\r\n", 1)[0];
      seen.push(request);
      if (request.includes(" /done ")) {
        socket.end("HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nintended");
      } else {
        socket.end("HTTP/1.1 302 Found\r\nLocation: /done\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
      }
    });
    socket.on("error", () => {});
  });
  const unintended = http.createServer((_req, res) => {
    unintendedHits++;
    res.end("unintended");
  });
  const port = await listen(upstream);
  const other = await listen(unintended);
  const fx = tmpProject({ prefix: "oj-proxy-authority-" });
  fx.write("oj.plugins.mjs", "export default [];\n");
  const host = rpcSidecar("plugin-host.mjs", {
    args: [
      path.join(fx.root, "oj.plugins.mjs"),
      JSON.stringify({
        config: {
          root: fx.root,
          server: { proxy: { "/api": {
            target: `http://127.0.0.1:${port}`,
            changeOrigin: true,
            followRedirects: true,
            rewrite: { from: "^/api", to: "" },
          } } },
        },
        env: { command: "serve", mode: "development" },
        environment: { name: "client" },
      }),
    ],
    env: { OJ_CACHE_ROOT: fx.root },
    cwd: fx.root,
  });
  try {
    const info = JSON.parse((await host.send({ id: 1, hook: "getServeInfo" })).result);
    const proxyPort = Number(info.middlewarePort);
    assert.ok(proxyPort > 0, host.stderr());
    for (const suffix of ["/normal", `@127.0.0.1:${other}/x`]) {
      const response = await fetch(`http://127.0.0.1:${proxyPort}/api${suffix}`, {
        redirect: "manual",
        signal: AbortSignal.timeout(5000),
      });
      assert.equal(response.status, 200, host.stderr());
      assert.equal(await response.text(), "intended");
    }
    assert.equal(unintendedHits, 0);
    assert.equal(seen.filter((request) => request === "GET /done HTTP/1.1").length, 2);
  } finally {
    host.close();
    await Promise.all([close(upstream), close(unintended)]);
    fx.cleanup();
  }
});
