// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { rmrf, waitUp } from "./util.mjs";

// Exercise the built-in converter through both HTTP compilation and the
// production bundle. A plugin claims only plugin.svg; the other SVGs must
// remain asset data unless the built-in converter handles them.
const here = path.dirname(fileURLToPath(import.meta.url));
const repo = path.join(here, "..");
const oj = path.join(repo, "target", "debug", "oj");
const { chromium } = createRequire(import.meta.url)("playwright");
execFileSync("cargo", ["build", "-p", "oj", "--locked"], { cwd: repo, stdio: "inherit" });

const app = fs.mkdtempSync(path.join(os.tmpdir(), "oj-svgr-literal-"));
const text = "{globalThis.__svgText = 1}";
const title = '" > {globalThis.__svgAttr = 1} &';
const payload = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" class="from-file" data-note='&quot; > {globalThis.__svgAttr = 1} &amp;' style="[globalThis.__svgStyle = 1]:red;stroke-width:2;--color:blue"><text>${text}</text><globalThis.__svgTag/><path d="M0 0h24"/></svg>`;
const literal = `<svg xmlns="http://www.w3.org/2000/svg"><text><![CDATA[{globalThis.__svgCdata = 1} < >]]>&amp;&#123;&#x7d;</text></svg>`;
const disguised = "globalThis.__svgDisk = 1; export default function Bad() { return null; }";
let browser;

async function serve(args, port, check) {
  let log = "";
  const server = spawn(oj, args, { stdio: ["ignore", "pipe", "pipe"] });
  server.stdout.on("data", (data) => { log += data; });
  server.stderr.on("data", (data) => { log += data; });
  try {
    await waitUp(`http://localhost:${port}/`, { proc: server });
    await check(`http://localhost:${port}`);
  } catch (error) {
    console.error(log.slice(-4000));
    throw error;
  } finally {
    if (server.exitCode === null) {
      const exited = once(server, "exit");
      server.kill("SIGKILL");
      await exited;
    }
  }
}

async function checkRender(base) {
  const page = await browser.newPage();
  const errors = [];
  page.on("pageerror", (error) => errors.push(String(error)));
  await page.addInitScript(() => {
    globalThis.__svgTag = () => {
      globalThis.__svgTagCalled = 1;
      return null;
    };
  });
  try {
    await page.goto(base);
    await page.waitForSelector('svg[data-testid="local"]');
    await page.waitForSelector('svg[data-testid="package"]');
    const result = await page.evaluate(() => {
      const icon = document.querySelector('svg[data-testid="local"]');
      const packageIcon = document.querySelector('svg[data-testid="package"]');
      return {
        text: icon.querySelector("text").textContent,
        packageText: packageIcon.querySelector("text").textContent,
        literal: document.querySelector('svg[data-testid="literal"] text').textContent,
        title: icon.getAttribute("data-note"),
        className: icon.getAttribute("class"),
        strokeWidth: icon.style.strokeWidth,
        color: icon.style.getPropertyValue("--color"),
        path: icon.querySelector("path").getAttribute("d"),
        pluginCount: document.querySelectorAll("svg[data-plugin]").length,
        plainUrl: globalThis.__svgPlainUrl,
        markers: ["Text", "Attr", "Style", "TagCalled", "Cdata", "Disk"].filter(
          (name) => globalThis[`__svg${name}`] !== undefined,
        ),
      };
    });
    assert.equal(result.text, text);
    assert.equal(result.packageText, text);
    assert.equal(result.literal, "{globalThis.__svgCdata = 1} < >&{}");
    assert.equal(result.title, title);
    assert.equal(result.className, "from-props");
    assert.equal(result.strokeWidth, "2");
    assert.equal(result.color, "blue");
    assert.equal(result.path, "M0 0h24");
    assert.equal(result.pluginCount, 2);
    assert.match(result.plainUrl, /(?:\.svg|data:image\/svg)/);
    assert.deepEqual(result.markers, []);
    assert.deepEqual(errors, []);
  } finally {
    await page.close();
  }
}

try {
  fs.writeFileSync(path.join(app, "package.json"), JSON.stringify({ name: "svgr-literal-app", version: "1.0.0", private: true }));
  execFileSync("npm", ["install", "react", "react-dom", "--no-audit", "--no-fund", "--loglevel=error"], { cwd: app, stdio: "inherit" });
  fs.mkdirSync(path.join(app, "src"));
  fs.writeFileSync(path.join(app, "src", "icon.svg"), payload);
  fs.writeFileSync(path.join(app, "src", "literal.svg"), literal);
  fs.writeFileSync(path.join(app, "src", "disguised.svg"), disguised);
  fs.writeFileSync(path.join(app, "src", "broken.svg"), "<svg><g></svg>");
  fs.writeFileSync(path.join(app, "src", "plugin.svg"), "<svg/>");
  fs.writeFileSync(path.join(app, "oj.plugins.mjs"), `export default [{
    name: "svg-provenance", enforce: "pre",
    transform(code, id) {
      if (id.split("?")[0].endsWith("/plugin.svg")) {
        return { code: "export default (props) => <svg data-plugin='true' {...props}/>;", map: null };
      }
      return null;
    },
  }];`);
  const pkg = path.join(app, "node_modules", "svg-data-fixture");
  fs.mkdirSync(pkg);
  fs.writeFileSync(path.join(pkg, "package.json"), JSON.stringify({ name: "svg-data-fixture", version: "1.0.0", exports: { "./icon.svg": "./icon.svg" } }));
  fs.writeFileSync(path.join(pkg, "icon.svg"), payload);
  fs.writeFileSync(path.join(app, "src", "main.tsx"), `
import { createRoot } from "react-dom/client";
import Local from "./icon.svg?react";
import Package from "svg-data-fixture/icon.svg?react";
import Literal from "./literal.svg?react";
import Plain from "./disguised.svg";
import PluginReact from "./plugin.svg?react";
import PluginPlain from "./plugin.svg";
globalThis.__svgPlainUrl = Plain;
createRoot(document.getElementById("root")).render(<><Local data-testid="local" className="from-props"/><Package data-testid="package"/><Literal data-testid="literal"/><PluginReact/><PluginPlain/></>);
`);
  fs.writeFileSync(path.join(app, "index.html"), '<!doctype html><div id="root"></div><script type="module" src="/src/main.tsx"></script>');
  browser = await chromium.launch();
  await serve(["dev", app, "--port", "5496"], 5496, async (base) => {
    for (const file of ["broken", "disguised"]) {
      const response = await fetch(`${base}/src/${file}.svg?react`);
      assert.equal(response.status, 500, `${file} must not compile as JavaScript`);
      assert.match(await response.text(), /invalid SVG/);
    }
    const module = await fetch(`${base}/src/icon.svg?react`);
    assert.equal(module.status, 200);
    assert.match(await module.text(), /__svgText/);
    await checkRender(base);
  });
  execFileSync(oj, ["build", app], { stdio: "inherit" });
  await serve(["preview", app, "--port", "5498"], 5498, checkRender);
  console.log("SVGR-LITERAL E2E PASSED");
} finally {
  await browser?.close();
  await rmrf(app);
}
