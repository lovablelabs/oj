// Run directly with `node --test crates/oj/tests/start_static_paths.mjs`.
// The Rust unit test also passes the actual rendered templates as arguments.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { request } from "node:http";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";

const source = await readFile(new URL("../src/start_bundle/prod.rs", import.meta.url), "utf8");
const resolver = await readFile(new URL("../src/assets/static-path.mjs", import.meta.url), "utf8");
function rustTemplate(name) {
  const marker = `const ${name}: &str = r#"`;
  const start = source.indexOf(marker);
  assert.notEqual(start, -1, name);
  const end = source.indexOf('"#;', start + marker.length);
  assert.notEqual(end, -1, name);
  return source.slice(start + marker.length, end);
}
const renderedFiles = process.argv.slice(2);
const templates = renderedFiles.length
  ? await Promise.all(renderedFiles.map((file) => readFile(file, "utf8")))
  : ["/", "/app/"].map((base) => rustTemplate("NODE_SERVER_MJS")
      .replaceAll("__OJ_STATIC_PATH__", resolver)
      .replaceAll("__OJ_BASE__", JSON.stringify(base)));
assert.equal(templates.length, 2);

for (const flavor of ["posix", "win32"]) {
  test(`static candidates stay strictly inside the root (${flavor})`, async () => {
    // Execute the production resolver with Node's real platform-specific path
    // implementation, including Windows semantics on non-Windows test hosts.
    const code = resolver.replace('"node:path"', `"node:path/${flavor}"`) + "\nexport { staticFilePath };";
    const { staticFilePath } = await import(`data:text/javascript;base64,${Buffer.from(code).toString("base64")}`);
    const p = path[flavor];
    const roots = flavor === "win32" ? ["C:\\app\\dist\\client", "\\\\host\\share\\client"] : ["/app/dist/client"];
    for (const root of roots) {
      for (const candidate of ["", ".", "..", "../server-bundle.mjs", "../../.env", "../client-private/secret", "x\\..\\..\\server-bundle.mjs", "assets\\site.js", "bad\0file", root, p.resolve(root, "../client-private/secret")]) {
        assert.equal(staticFilePath(root, candidate), null, `${root}: ${JSON.stringify(candidate)}`);
      }
      if (flavor === "win32") {
        for (const candidate of ["D:/secret", "C:/app/dist/client-private/secret", "//other/share/secret"]) {
          assert.equal(staticFilePath(root, candidate), null, candidate);
        }
      }
      for (const candidate of ["assets/site.js", "about/index.html", "nested/../assets/site.js", "..name/file", "literal%5cname.js"]) {
        assert.equal(staticFilePath(root, candidate), p.resolve(root, candidate));
      }
    }
  });
}

async function unusedPort() {
  const server = createServer();
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const port = server.address().port;
  await new Promise((resolve, reject) => server.close((error) => error ? reject(error) : resolve()));
  return port;
}

function http(port, target, { method = "GET", host = "localhost", body } = {}) {
  return new Promise((resolve, reject) => {
    // `path` is the HTTP request target, not a URL that the client normalizes.
    const req = request({ hostname: "127.0.0.1", port, method, path: target, headers: { host, connection: "close" } }, (res) => {
      const chunks = [];
      res.on("data", (chunk) => chunks.push(chunk));
      res.on("error", reject);
      res.on("end", () => resolve({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks).toString() }));
    });
    req.on("error", reject);
    req.setTimeout(5000, () => req.destroy(new Error("request timed out")));
    req.end(body);
  });
}

async function runningServer(dir, template) {
  const serverFile = path.join(dir, "dist/server.mjs");
  await writeFile(serverFile, template);
  const port = await unusedPort();
  const child = spawn(process.execPath, [serverFile], { env: { ...process.env, PORT: String(port) }, stdio: ["ignore", "pipe", "pipe"] });
  let output = "";
  child.stdout.on("data", (chunk) => { output += chunk; });
  child.stderr.on("data", (chunk) => { output += chunk; });
  try {
    await new Promise((resolve, reject) => {
      const timer = setTimeout(() => done(new Error(`server did not start: ${output}`)), 10000);
      function done(error) {
        clearTimeout(timer);
        child.stdout.off("data", ready);
        child.off("error", done);
        child.off("exit", exited);
        error ? reject(error) : resolve();
      }
      function ready() { if (output.includes("oj tanstack server on http://localhost:")) done(); }
      function exited(code) { done(new Error(`server exited ${code}: ${output}`)); }
      child.stdout.on("data", ready);
      child.once("error", done);
      child.once("exit", exited);
    });
  } catch (error) {
    child.kill();
    throw error;
  }
  return {
    port,
    async close() {
      if (child.exitCode === null && child.signalCode === null) {
        const exited = once(child, "exit");
        child.kill();
        await exited;
      }
    },
  };
}

for (const [index, base] of ["/", "/app/"].entries()) {
  test(`emitted Start server confines both static candidates (base ${base})`, async () => {
    const dir = await mkdtemp(path.join(tmpdir(), "oj-start-static-paths-"));
    let server;
    const put = async (name, contents) => {
      const file = path.join(dir, name);
      await mkdir(path.dirname(file), { recursive: true });
      await writeFile(file, contents);
    };
    try {
      await put(".env", "OUTSIDE_ENV_SECRET");
      await put("dist/index.html", "OUTSIDE_INDEX_SECRET");
      await put("dist/client-private/secret", "OUTSIDE_SIBLING_SECRET");
      await put("dist/cf-loader.mjs", rustTemplate("CF_LOADER_MJS"));
      await put("dist/server-bundle.mjs", `// OUTSIDE_SERVER_SECRET\nexport default { async fetch(request) { return Response.json({ path: new URL(request.url).pathname, method: request.method, body: await request.text() }, { status: 404 }); } };`);
      await put("dist/client/index.html", "root page");
      await put("dist/client/about/index.html", "about page");
      await put("dist/client/assets/site.js", "export const site = true;");
      await put("dist/client/_serverFn/probe/index.html", "must not be static");
      await put("dist/client/_serverFn/exact", "must not be static either");
      server = await runningServer(dir, templates[index]);
      const get = (target, options) => http(server.port, target, options);
      for (const prefix of new Set(["/", base])) {
        const asset = await get(`${prefix}assets/site.js?cache=1`);
        assert.equal(asset.status, 200);
        assert.equal(asset.body, "export const site = true;");
        assert.equal(asset.headers["content-type"], "text/javascript");
        assert.equal((await get(prefix)).body, "root page");
        assert.equal((await get(`${prefix}about`)).body, "about page");
        assert.equal((await get(`${prefix}about/`)).body, "about page");
        assert.equal((await get(`${prefix}about/index.html`)).body, "about page");
        for (const route of ["_serverFn/probe", "_serverFn/exact", "missing/index.html"]) {
          const response = await get(`${prefix}${route}`);
          assert.equal(response.status, 404);
          const expected = `${prefix}${route}`.replace(/index\.html$/, "");
          assert.equal(JSON.parse(response.body).path, expected);
        }
      }
      for (const scheme of ["http", "https"]) {
        assert.equal((await get(`${scheme}://localhost${base}assets/site.js`)).body, "export const site = true;");
      }
      for (const target of [
        "foo://h/x\\..\\..\\server-bundle.mjs",
        "foo://h/x\\..\\..\\..\\.env",
        `foo://h${base}x\\..\\..\\server-bundle.mjs`,
        `foo://h${base}x\\..\\..`,
        `${base}x\\..\\..\\server-bundle.mjs`,
        "file:///etc/passwd", "*", "localhost:80",
      ]) {
        const response = await get(target);
        assert.equal(response.status, 400, target);
        assert.doesNotMatch(response.body, /OUTSIDE_.*_SECRET/);
      }
      for (const target of ["/../server-bundle.mjs", "/%2e%2e/server-bundle.mjs", "/..%5cserver-bundle.mjs", "/%2e%2e%2f.env", "/C:/app/.env", "/../client-private/secret"]) {
        const response = await get(target);
        assert.equal(response.status, 404, target);
        assert.doesNotMatch(response.body, /OUTSIDE_.*_SECRET/);
      }
      assert.equal((await get("/", { host: "[" })).status, 400);
      const post = await get(`${base}assets/site.js`, { method: "POST", body: "posted" });
      assert.deepEqual(JSON.parse(post.body), { path: `${base}assets/site.js`, method: "POST", body: "posted" });
      assert.equal((await get(`${base}assets/site.js`)).status, 200);
    } finally {
      await server?.close();
      await rm(dir, { recursive: true, force: true });
    }
  });
}
