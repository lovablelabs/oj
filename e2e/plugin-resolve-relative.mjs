// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim
//
// Vite resolves a relative import through the plugins' resolveId hooks in
// their order around its own resolver: a plugin before it (`enforce: "pre"`)
// sees the import first, vite:resolve answers what it can of the rest, and
// the other plugins see only what it cannot. oj asks a relative import that
// a plugin's object-form `resolveId.filter.id` admits the same way, and
// writes the import as the url of the answer (one url for every importer,
// as Vite's import analysis writes it), never as a per-importer `/@id/` url.

import { spawn, execSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { waitUp } from "./util.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const repo = path.join(here, "..");
const oj = path.join(repo, "target", "debug", "oj");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const PORT = 6412;

execSync("cargo build -p oj", { cwd: repo, stdio: "inherit" });

const app = fs.mkdtempSync(path.join(os.tmpdir(), "oj-resolverel-"));
fs.mkdirSync(path.join(app, "src"), { recursive: true });
fs.writeFileSync(path.join(app, "package.json"), JSON.stringify({ name: "resolverel", version: "1.0.0" }));
fs.writeFileSync(path.join(app, "src", "icon.svg"), `<svg xmlns="http://www.w3.org/2000/svg"></svg>\n`);
fs.writeFileSync(path.join(app, "src", "plain.js"), `export const plain = "PLAIN";\n`);
fs.writeFileSync(
  path.join(app, "src", "main.js"),
  `import Icon from "./icon.svg?react";\nimport { plain } from "./plain.js?claimed";\nwindow.__icon = Icon; window.__plain = plain;\n`,
);
fs.writeFileSync(
  path.join(app, "index.html"),
  `<!doctype html><html><head><title>t</title></head><body><script type="module" src="/src/main.js"></script></body></html>`,
);
fs.writeFileSync(
  path.join(app, "oj.plugins.mjs"),
  `import path from "node:path";
export default [{
  // Before the core resolver: sees both imports first.
  name: "svg-react",
  enforce: "pre",
  resolveId: {
    filter: { id: [/\\.svg\\?react$/, /\\?claimed$/] },
    handler(source, importer) {
      // Admitted by the filter but declined here: the core resolver takes over.
      if (source.endsWith("?claimed")) return null;
      return path.resolve(path.dirname(importer), source.replace(/\\?react$/, "")) + "?react-component";
    },
  },
  load: {
    filter: { id: /\\?react-component$/ },
    handler() { return "export default 'REACT_SVG_COMPONENT';"; },
  },
}, {
  // After the core resolver: never sees a file the resolver finds, as under
  // Vite, so its claim on ./plain.js?claimed is never taken.
  name: "too-late",
  resolveId: {
    filter: { id: /\\?claimed$/ },
    handler() { return "\\0virtual:too-late"; },
  },
  load(id) {
    if (id === "\\0virtual:too-late") return "export const plain = 'WRONG';";
  },
}];\n`,
);

let failed = false;
const srv = spawn(oj, ["dev", app, "--port", String(PORT)], { stdio: "ignore" });
try {
  await waitUp(`http://localhost:${PORT}/`);
  const main = await (await fetch(`http://localhost:${PORT}/src/main.js`)).text();
  const urls = [...main.matchAll(/from\s*"([^"]+)"/g)].map((m) => m[1]);
  assert.equal(urls.length, 2, `two imports:\n${main}`);
  assert.ok(
    urls.every((u) => !u.startsWith("/@id/") && !u.includes("importer=")),
    `an import a plugin resolves is written as its answer's url, not a per-importer one:\n${main}`,
  );
  assert.equal(urls[0], "/src/icon.svg?react-component", `the pre plugin's answer, by its url:\n${main}`);
  assert.equal(urls[1], "/src/plain.js?claimed", `the declined import, as the core resolver writes it:\n${main}`);

  // Requested as the browser requests a module import (`Sec-Fetch-Dest:
  // script`); the bare url is the image, for an `<img src>`.
  const asModule = { headers: { "sec-fetch-dest": "script" } };
  const remapped = await (await fetch(`http://localhost:${PORT}${urls[0]}`, asModule)).text();
  assert.match(remapped, /REACT_SVG_COMPONENT/, `the plugin's load serves its answer:\n${remapped}`);

  const declined = await fetch(`http://localhost:${PORT}${urls[1]}`, asModule);
  assert.equal(declined.status, 200, "a declined claim still resolves");
  const plain = await declined.text();
  assert.match(plain, /PLAIN/, `the disk resolver served the file the pre plugin declined:\n${plain}`);
  assert.doesNotMatch(plain, /WRONG/, "the plugin after the core resolver never saw the file");
  console.log("PLUGIN-RESOLVE-RELATIVE E2E PASSED");
} catch (err) {
  failed = true;
  console.error("PLUGIN-RESOLVE-RELATIVE E2E FAILED:", err.message);
} finally {
  srv.kill("SIGKILL");
  await sleep(200);
  fs.rmSync(app, { recursive: true, force: true });
}
process.exit(failed ? 1 : 0);
