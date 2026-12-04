// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

// The plugin host's read trace (pulp P2): what a transform hook looks at
// through node:fs comes back with the reply, files under `readFiles` and
// directory listings under `readDirs`, so the server can digest each into the
// cached entry. A check (existsSync, statSync, openSync) is a file row like a
// read: its answer is an input of the output. Paths come back absolute, a
// relative one resolved against the host's cwd; URL and Buffer paths are
// taken as node:fs takes them. (A NAMED esm import of node:fs or
// node:fs/promises binds past the patched module object; under oj the Rust
// TracingFs layer covers those.)
import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { rpcSidecar, tmpProject } from "./harness.mjs";

test("plugin-host reports the files a transform read or checked and the directories it listed", async () => {
  const fx = tmpProject({ prefix: "oj-rt-" });
  fx.write("icons/a.svg", "<svg/>");
  fx.write("theme.txt", "dark");
  fx.write("src/entry.js", "export const x = 1;\n");
  const entry = path.join(fx.root, "src/entry.js");
  fx.write(
    "oj.plugins.mjs",
    `import fs from "node:fs";
     export default [{
       name: "looks-around",
       async transform(code, id) {
         if (!id.endsWith("entry.js")) return null;
         const icons = fs.readdirSync(new URL("./icons/", import.meta.url));
         await fs.promises.readdir(${JSON.stringify(path.join(fx.root, "src"))});
         const flag = fs.existsSync("flag.txt") ? "a" : "b";
         fs.statSync(Buffer.from(${JSON.stringify(path.join(fx.root, "package.json"))}));
         const fd = fs.openSync(${JSON.stringify(path.join(fx.root, "theme.txt"))}, "r");
         const theme = fs.readFileSync(fd, "utf8");
         fs.closeSync(fd);
         // A write-only open makes bytes rather than reading them.
         const log = fs.openSync("transforms.log", "a");
         fs.closeSync(log);
         return { code: code + "// " + icons.length + flag + theme, map: null };
       },
     }];\n`,
  );
  const host = rpcSidecar("plugin-host.mjs", {
    args: [path.join(fx.root, "oj.plugins.mjs"), JSON.stringify({ root: fx.root })],
    env: { OJ_CACHE_ROOT: fx.root },
    cwd: fx.root,
  });
  try {
    const res = await host.send({ id: 1, hook: "transform", args: ["export const x = 1;\n", entry] });
    assert.equal(res.error, undefined, `transform must not error: ${res.error}`);
    const out = JSON.parse(res.result);
    assert.ok(out.code.endsWith("// 1bdark"), out.code);
    const real = (p) => fs.realpathSync(path.join(fx.root, p));
    const dirs = out.readDirs.map((p) => fs.realpathSync(p));
    assert.deepEqual(dirs.sort(), [real("icons"), real("src")].sort(), "a URL and a promises listing");
    const files = out.readFiles;
    const expected = {
      "existsSync, relative, resolved against the cwd": path.join(fx.root, "flag.txt"),
      "statSync with a Buffer path": path.join(fx.root, "package.json"),
      "openSync for reading": path.join(fx.root, "theme.txt"),
    };
    for (const [what, p] of Object.entries(expected)) assert.ok(files.includes(p), `${what}: ${p} in ${files}`);
    assert.ok(!files.includes(path.join(fx.root, "transforms.log")), `a write-only open is not an input: ${files}`);
    // Every read through the patch is claimed for the engine window's sake.
    for (const p of files) assert.ok(out.claimedFiles.includes(p), `claimed: ${p} in ${out.claimedFiles}`);
    for (const d of out.readDirs) assert.ok(out.claimedDirs.includes(d), `claimed dir: ${d}`);
    for (const p of [...files, ...out.readDirs]) assert.ok(path.isAbsolute(p), `absolute: ${p}`);
  } finally {
    host.close();
    fx.cleanup();
  }
});
