// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

// A request path is percent-encoded, so a file with a space or a non-ASCII
// character in its name arrives as `%20`/`%C3%A9`. Serving it means decoding the
// path -- and decoding means the traversal guard has to run on the decoded form,
// not the raw one. Both halves are checked here against a real dev server, in
// dev and in preview.

import { spawn, execSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { waitUp } from "./util.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const repo = path.join(here, "..");
const oj = path.join(repo, "target", "debug", "oj");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

execSync("cargo build -p oj", { cwd: repo, stdio: "inherit" });

const app = fs.mkdtempSync(path.join(os.tmpdir(), "oj-awkward-"));
const outside = fs.mkdtempSync(path.join(os.tmpdir(), "oj-outside-"));
const secret = "SECRET-OUTSIDE-THE-APP";
fs.writeFileSync(path.join(outside, "secret.txt"), secret);
fs.writeFileSync(path.join(outside, "secret"), secret);
fs.writeFileSync(path.join(outside, "page.html"), secret);
fs.writeFileSync(path.join(outside, "index.html"), secret);
const encodedAbsolute = (file) => `/${encodeURIComponent(file.replaceAll("\\", "/"))}`;
const rewrites = {
  "/rewritten-outside": encodedAbsolute(path.join(outside, "secret")),
  "/rewritten-page": encodedAbsolute(path.join(outside, "page")),
  "/rewritten-inside": "/src/100%25.txt",
};
fs.writeFileSync(path.join(app, "vite.config.mjs"), `
export default { plugins: [{ name: "path-rewrite", configureServer(server) {
  const rewrites = ${JSON.stringify(rewrites)};
  server.middlewares.use((req, _res, next) => {
    if (Object.hasOwn(rewrites, req.url)) req.url = rewrites[req.url];
    next();
  });
} }] };
`);

function makeLinks(dir) {
  // Windows symlink creation may require privileges; the Rust path tests
  // cover drive/UNC spellings on every platform.
  if (process.platform === "win32") return;
  fs.symlinkSync(path.join(outside, "secret"), path.join(dir, "escape"));
  fs.symlinkSync(path.join(outside, "page.html"), path.join(dir, "escape.html"));
  fs.symlinkSync(outside, path.join(dir, "nested-escape"));
}
makeLinks(app);

fs.mkdirSync(path.join(app, "src"), { recursive: true });
fs.writeFileSync(path.join(app, "package.json"), JSON.stringify({ name: "awkward-app", version: "1.0.0" }));
fs.writeFileSync(path.join(app, "src", "Cool Button.tsx"), `export const label = "spaced-module-loaded";\n`);
fs.writeFileSync(path.join(app, "src", "café.css"), `.unicode-name { color: rgb(1, 2, 3) }\n`);
fs.writeFileSync(path.join(app, "src", "100%.txt"), `percent-in-the-name\n`);
fs.writeFileSync(
  path.join(app, "src", "main.tsx"),
  `import { label } from "./Cool Button";\nimport "./café.css";\nwindow.__LABEL = label;\n`,
);
fs.writeFileSync(
  path.join(app, "index.html"),
  `<!doctype html><html><head><title>t</title></head><body><script type="module" src="/src/main.tsx"></script></body></html>`,
);

function get(port, urlPath) {
  // Send the supplied request target unchanged: URL/fetch normalization can
  // otherwise remove traversal components before the server sees them.
  return new Promise((resolve, reject) => {
    const req = http.get({ hostname: "127.0.0.1", port, path: urlPath }, (res) => {
      let body = "";
      res.setEncoding("utf8");
      res.on("data", (chunk) => { body += chunk; });
      res.on("end", () => resolve({ status: res.statusCode, body }));
      res.on("error", reject);
    });
    req.setTimeout(5000, () => req.destroy(new Error("request timed out")));
    req.on("error", reject);
  });
}

async function reachable(port) {
  return waitUp(`http://127.0.0.1:${port}/`, { init: () => ({ signal: AbortSignal.timeout(1500) }) }).then(
    () => true,
    () => false,
  );
}

// Every spelling of "read a file outside the app" that a browser or a script
// can put on the wire.
const traversals = [
  encodedAbsolute(path.join(outside, "secret")),
  `${encodedAbsolute(path.join(outside, "secret"))}?raw`,
  encodedAbsolute(path.join(outside, "page")),
  `${encodedAbsolute(outside)}/`,
  "/C%3A/secret",
  "/C%3Asecret",
  "/%5C%5Cserver%5Cshare%5Csecret",
  "/escape",
  "/escape?raw",
  "/escape.html",
  "/nested-escape/",
  "/../../../../etc/passwd",
  "/%2e%2e/%2e%2e/%2e%2e/%2e%2e/etc/passwd",
  "/%2E%2E%2F%2E%2E%2Fetc/passwd",
  "/src/../../../../etc/passwd",
  `/@fs${path.join(outside, "secret.txt")}`,
  `/@fs${path.join(outside, "secret.txt").replace(/\//g, "%2f")}`,
  `/..${outside}/secret.txt`,
];

let failed = false;
try {
  {
    const srv = spawn(oj, ["dev", app, "--port", "5486"], { stdio: "ignore" });
    try {
      assert.ok(await reachable(5486), "dev server reachable");

      const spaced = await get(5486, "/src/Cool%20Button.tsx");
      assert.equal(spaced.status, 200, "a spaced filename must be served");
      assert.match(spaced.body, /spaced-module-loaded/, "spaced module body");

      const unicode = await get(5486, "/src/caf%C3%A9.css");
      assert.equal(unicode.status, 200, "a non-ASCII filename must be served");
      assert.match(unicode.body, /unicode-name/, "unicode module body");

      const percent = await get(5486, "/src/100%25.txt");
      assert.equal(percent.status, 200, "a percent in a filename must be served");
      assert.match(percent.body, /percent-in-the-name/, "percent module body");

      const rewritten = await get(5486, "/rewritten-inside");
      assert.equal(rewritten.status, 200, "a legitimate middleware rewrite must work");
      assert.match(rewritten.body, /percent-in-the-name/);

      for (const target of [...traversals, "/rewritten-outside", "/rewritten-page"]) {
        const res = await get(5486, target);
        assert.ok(!res.body.includes(secret), `dev leaked a file outside the app: ${target}`);
        assert.ok(!res.body.includes("root:"), `dev leaked /etc/passwd: ${target}`);
      }
      console.log("[dev] awkward filenames served, traversal contained OK");
    } finally {
      srv.kill("SIGKILL");
      await sleep(300);
    }
  }

  {
    execSync(`${oj} build ${app}`, { stdio: "ignore" });
    fs.writeFileSync(path.join(app, "dist", "Cool Asset.txt"), "spaced-asset-served\n");
    makeLinks(path.join(app, "dist"));
    const srv = spawn(oj, ["preview", app, "--port", "5487"], { stdio: "ignore" });
    try {
      assert.ok(await reachable(5487), "preview server reachable");

      const asset = await get(5487, "/Cool%20Asset.txt");
      assert.equal(asset.status, 200, "preview must serve a spaced filename");
      assert.match(asset.body, /spaced-asset-served/, "spaced asset body");

      for (const target of traversals) {
        const res = await get(5487, target);
        assert.ok(!res.body.includes(secret), `preview leaked a file outside the app: ${target}`);
        assert.ok(!res.body.includes("root:"), `preview leaked /etc/passwd: ${target}`);
      }
      console.log("[preview] awkward filenames served, traversal contained OK");
    } finally {
      srv.kill("SIGKILL");
      await sleep(300);
    }
  }

  console.log("AWKWARD-PATHS E2E PASSED");
} catch (err) {
  failed = true;
  console.error("AWKWARD-PATHS E2E FAILED:", err.message);
} finally {
  fs.rmSync(app, { recursive: true, force: true });
  fs.rmSync(outside, { recursive: true, force: true });
}
process.exit(failed ? 1 : 0);
