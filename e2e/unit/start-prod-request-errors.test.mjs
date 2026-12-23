// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { asset, repo } from "./harness.mjs";

const app = path.join(repo, "e2e/fixtures/start-app");
const modules = path.join(app, "node_modules");
const installed = fs.existsSync(path.join(modules, "@tanstack/react-start"));
const source = fs.readFileSync(path.join(repo, "crates/oj/src/start_bundle/prod.rs"), "utf8");
function template(name) {
  const match = source.match(new RegExp(`const ${name}: &str = r#"([\\s\\S]*?)"#;`));
  assert.ok(match, `missing ${name}`);
  return match[1];
}

async function freePort() {
  const server = net.createServer();
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const port = server.address().port;
  await new Promise((resolve, reject) => server.close((e) => e ? reject(e) : resolve()));
  return port;
}

// fetch() normalizes request targets and rejects some Host values itself.
// Send actual HTTP bytes to exercise Node's parser and the emitted listener.
function raw(port, target, host = `localhost:${port}`, method = "GET") {
  return new Promise((resolve, reject) => {
    const socket = net.connect(port, "127.0.0.1");
    let response = "";
    socket.setEncoding("latin1");
    socket.setTimeout(10_000, () => socket.destroy(new Error("raw HTTP request timed out")));
    socket.on("error", reject);
    socket.on("data", (chunk) => { response += chunk; });
    socket.on("end", () => resolve(response));
    socket.on("connect", () => socket.write(
      `${method} ${target} HTTP/1.1\r\nHost: ${host}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`,
    ));
  });
}

function status(response) {
  return Number(response.match(/^HTTP\/1\.1 (\d{3}) /)?.[1]);
}

async function startServer(out, port) {
  const child = spawn(process.execPath, [path.join(out, "server.mjs")], {
    cwd: app,
    env: { ...process.env, PORT: String(port), NODE_ENV: "production" },
    stdio: ["ignore", "pipe", "pipe"],
  });
  const exited = once(child, "exit");
  let output = "";
  child.stderr.on("data", (chunk) => { output += chunk; });
  try {
    await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`server startup timed out:\n${output}`)), 30_000);
      const finish = (error) => {
        clearTimeout(timer);
        if (error) reject(error); else resolve();
      };
      child.once("error", finish);
      child.once("exit", (code, signal) => finish(new Error(`server exited (${code}, ${signal}):\n${output}`)));
      child.stdout.on("data", (chunk) => {
        output += chunk;
        if (output.includes("oj tanstack server on ")) finish();
      });
    });
  } catch (e) {
    child.kill("SIGKILL");
    await exited;
    throw e;
  }
  return {
    child,
    output: () => output,
    async close() {
      child.kill("SIGKILL");
      await exited;
    },
  };
}

test("the emitted Start Node listener rejects malformed URLs without terminating", {
  skip: installed ? false : "start-app fixture dependencies not installed",
  timeout: 180_000,
}, async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "oj-start-request-errors-"));
  const out = path.join(tmp, "dist");
  try {
    // Use a real built Start app, not a replacement fetch handler. Vite builds
    // the existing fixture with the same entry and Cloudflare aliases as oj.
    // Only the listener/loader are extracted from Rust, byte-for-byte except
    // for the documented BASE substitution, so this needs no Rust toolchain.
    fs.symlinkSync(modules, path.join(tmp, "node_modules"), process.platform === "win32" ? "junction" : "dir");
    fs.writeFileSync(path.join(tmp, "package.json"), '{"type":"module"}\n');
    for (const file of ["server-entry.tsx", "cf-server.mjs", "cf-workers.mjs"]) {
      fs.copyFileSync(asset(`start/${file}`), path.join(tmp, file));
    }
    const aliases = {
      "@tanstack/react-start/server-entry": path.join(tmp, "server-entry.tsx"),
      "@cloudflare/vite-plugin/server": path.join(tmp, "cf-server.mjs"),
      "cloudflare:workers": path.join(tmp, "cf-workers.mjs"),
    };
    const config = path.join(tmp, "vite.config.ts");
    fs.writeFileSync(config,
      `import base from ${JSON.stringify(path.join(app, "vite.config.ts"))};\n` +
      `export default { ...base, root: ${JSON.stringify(app)}, resolve: { ...base.resolve, alias: ${JSON.stringify(aliases)} }, ssr: { noExternal: true }, environments: { ...base.environments, ssr: { ...base.environments?.ssr, build: { rollupOptions: { output: { entryFileNames: "server.js" } } } } }, build: { ...base.build, outDir: ${JSON.stringify(out)}, emptyOutDir: false } };\n`,
    );
    const { createBuilder } = await import(pathToFileURL(path.join(modules, "vite/dist/node/index.js")).href);
    const builder = await createBuilder({ configFile: config, logLevel: "error" });
    await builder.buildApp();
    fs.writeFileSync(path.join(out, "server-bundle.mjs"), 'export { default } from "./server/server.js";\n');
    fs.copyFileSync(asset("start/cf-server.mjs"), path.join(out, "cf-server.mjs"));
    fs.writeFileSync(path.join(out, "cf-loader.mjs"), template("CF_LOADER_MJS"));

    for (const base of ["/", "/app/"]) {
      fs.writeFileSync(path.join(out, "server.mjs"), template("NODE_SERVER_MJS").replace("__OJ_BASE__", JSON.stringify(base)));
      const port = await freePort();
      const server = await startServer(out, port);
      try {
        const healthy = async () => {
          const file = await raw(port, `${base}favicon.txt`);
          assert.equal(status(file), 200, file);
          assert.ok(file.includes(fs.readFileSync(path.join(app, "public/favicon.txt"), "utf8")), file);
          const dynamic = await raw(port, "/api/request-url");
          assert.equal(status(dynamic), 200, dynamic);
          assert.match(dynamic, /x-server-entry: fixture/i);
          assert.match(dynamic, /"url":"http:\/\/localhost:\d+\/api\/request-url"/);
        };
        await healthy();
        for (const [target, host, method] of [
          ["/api/request-url", "a b", "GET"],
          [`${base}favicon.txt`, "%", "GET"],
          ["/api/request-url", "[", "POST"],
          ["/api/request-url", "^", "HEAD"],
          ["//[/", "localhost", "GET"],
          ["http://[/", "localhost", "GET"],
        ]) {
          const response = await raw(port, target, host, method);
          assert.equal(status(response), 400, `${method} ${target}, Host: ${host}\n${response}\n${server.output()}`);
          await healthy();
          assert.equal(server.child.exitCode, null, server.output());
        }
        // Absolute-form and network-path targets that are valid still work.
        assert.equal(status(await raw(port, `http://localhost:${port}/api/request-url`)), 200);
        assert.equal(status(await raw(port, `//localhost:${port}/api/request-url`)), 200);

        // Request construction can fail even for a valid URL: Fetch forbids
        // TRACE. The terminal error handler still returns 500 and survives.
        assert.equal(status(await raw(port, "/api/request-url", undefined, "TRACE")), 500);
        await healthy();

        // Keep the real app's streaming/binary and multi-cookie contract.
        const body = Buffer.from(Array.from({ length: 32 * 1024 }, (_, i) => i % 256));
        const echo = await fetch(`http://localhost:${port}/api/export.csv`, {
          method: "POST",
          headers: { "content-type": "application/octet-stream" },
          body,
        });
        assert.equal(echo.status, 200);
        assert.equal(echo.headers.get("x-body-bytes"), String(body.length));
        assert.deepEqual(Buffer.from(await echo.arrayBuffer()), body);
        assert.equal(echo.headers.getSetCookie().length, 2);
        await healthy();
      } finally {
        await server.close();
      }
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 10 });
  }
});
