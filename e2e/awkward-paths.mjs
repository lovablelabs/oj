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
fs.writeFileSync(path.join(outside, "noext"), secret);
fs.writeFileSync(path.join(outside, "sibling.html"), secret);
fs.mkdirSync(path.join(outside, "page"));
fs.writeFileSync(path.join(outside, "page", "index.html"), secret);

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

async function get(port, urlPath) {
  const res = await fetch(`http://127.0.0.1:${port}${urlPath}`, { signal: AbortSignal.timeout(5000) });
  return { status: res.status, body: await res.text() };
}

// Unlike fetch's URL parser, send the request target without normalizing
// dot segments or separators before the server can validate them.
function rawGet(port, urlPath) {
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
  "/../../../../etc/passwd",
  "/%2e%2e/%2e%2e/%2e%2e/%2e%2e/etc/passwd",
  "/%2E%2E%2F%2E%2E%2Fetc/passwd",
  "/src/../../../../etc/passwd",
  `/@fs${path.join(outside, "secret.txt")}`,
  `/@fs${path.join(outside, "secret.txt").replace(/\//g, "%2f")}`,
  `/..${outside}/secret.txt`,
  `/${encodeURIComponent(path.join(outside, "secret.txt"))}`,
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

      for (const target of traversals) {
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
    const dist = path.join(app, "dist");
    for (const [name, body] of [
      ["Cool Asset.txt", "spaced-asset-served"],
      ["café.txt", "unicode-asset-served"],
      ["100%.txt", "percent-asset-served"],
      ["%2F.txt", "encoded-percent-asset-served"],
      ["about.html", "about-page"],
    ]) fs.writeFileSync(path.join(dist, name), body);
    fs.mkdirSync(path.join(dist, "nested"));
    fs.writeFileSync(path.join(dist, "nested", "index.html"), "nested-page");
    if (process.platform !== "win32") {
      fs.symlinkSync(path.join(outside, "secret.txt"), path.join(dist, "leak.txt"));
      fs.symlinkSync(path.join(outside, "noext"), path.join(dist, "leak-noext"));
      fs.symlinkSync(path.join(outside, "page"), path.join(dist, "leak-page"));
      fs.symlinkSync(path.join(outside, "sibling.html"), path.join(dist, "leak-sibling.html"));
      fs.symlinkSync(path.join(dist, "Cool Asset.txt"), path.join(dist, "safe-link.txt"));
    }
    const srv = spawn(oj, ["preview", app, "--port", "5487", "--base", "/app/"], { stdio: "ignore" });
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
      for (const [name, expected] of [
        ["caf%C3%A9.txt", "unicode-asset-served"],
        ["100%25.txt", "percent-asset-served"],
        ["%252F.txt", "encoded-percent-asset-served"],
        ["nested", "nested-page"],
        ["nested/", "nested-page"],
        ["about", "about-page"],
        ...(process.platform === "win32" ? [] : [["safe-link.txt", "spaced-asset-served"]]),
      ]) {
        const res = await rawGet(5487, `/app/${name}`);
        assert.equal(res.status, 200, name);
        assert.equal(res.body, expected, name);
      }
      const escapes = [
        ...["secret.txt", "noext", "page", "sibling"].map((name) => encodeURIComponent(path.join(outside, name))),
        "%2Fetc/passwd",
        "%2F%2Fserver/share/file.txt",
        "C%3A/Windows/win.ini",
        "C%3AWindows/win.ini",
        "./C%3A/Windows/win.ini",
        "%5CWindows%5Cwin.ini",
        "%5C%5Cserver%5Cshare%5Cfile.txt",
        "%5C%5C%3F%5CC%3A%5CWindows%5Cwin.ini",
        "../secret.txt",
        "a%2F..%2F..%2Fsecret.txt",
        "a%5C..%5C..%5Csecret.txt",
        ...(process.platform === "win32" ? [] : ["leak.txt", "leak-noext", "leak-page", "leak-page/", "leak-sibling"]),
      ];
      for (const prefix of ["/", "/app/"]) {
        for (const target of escapes) {
          const res = await rawGet(5487, `${prefix}${target}`);
          assert.equal(res.status, 403, `preview must reject ${prefix}${target}`);
          assert.ok(!res.body.includes(secret), `preview leaked ${prefix}${target}`);
        }
      }
      if (process.platform !== "win32") {
        fs.unlinkSync(path.join(dist, "index.html"));
        fs.symlinkSync(path.join(outside, "sibling.html"), path.join(dist, "index.html"));
        for (const target of ["/app/", "/app/index.html", "/app/missing/route"]) {
          const res = await rawGet(5487, target);
          assert.equal(res.status, 403, `preview root fallback must reject ${target}`);
          assert.ok(!res.body.includes(secret), `preview leaked ${target}`);
        }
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
