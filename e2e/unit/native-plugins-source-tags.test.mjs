// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim
//
// How the plugin host and config extraction know TanStack Devtools' source
// tags plugin: by its name and by its transform tagging a probe the way the
// plugin does, synchronously. oj does that plugin's work itself in a serve,
// so such an instance counts as native there and nowhere else; an instance of
// another shape stays hosted.
import { test } from "node:test";
import assert from "node:assert/strict";
import { pathToFileURL } from "node:url";
import { asset } from "./harness.mjs";

const { SOURCE_TAGS_PLUGIN, isSourceTagsPlugin, nativeByName, settled, transformedCode } = await import(
  pathToFileURL(asset("native-plugins.mjs")).href
);

const tagging = (code) => code.replace(/<([a-z][\w.]*)/g, '<$1 data-tsd-source="x"');

test("the source tags plugin is native in a serve, by its name and by what its transform does", () => {
  const plugin = {
    name: SOURCE_TAGS_PLUGIN,
    transform: { order: "pre", handler: (code) => ({ code: tagging(code), map: null }) },
  };
  assert.equal(isSourceTagsPlugin(plugin), true);
  assert.equal(nativeByName(plugin, "serve"), true);
  assert.equal(nativeByName(plugin, "build"), false);
  // The function form of a transform, answering a string.
  assert.equal(isSourceTagsPlugin({ name: SOURCE_TAGS_PLUGIN, transform: (code) => tagging(code) }), true);
});

test("an instance of another shape stays hosted", () => {
  const cases = {
    "another name": { name: "other", transform: (code) => tagging(code) },
    "no transform": { name: SOURCE_TAGS_PLUGIN },
    "an async transform": { name: SOURCE_TAGS_PLUGIN, transform: async (code) => tagging(code) },
    "a transform that leaves the probe": { name: SOURCE_TAGS_PLUGIN, transform: () => null },
    "a transform writing another attribute": {
      name: SOURCE_TAGS_PLUGIN,
      transform: (code) => ({ code: code.replace("<div", '<div data-other="1"') }),
    },
    "a transform that throws": {
      name: SOURCE_TAGS_PLUGIN,
      transform: () => {
        throw new Error("no");
      },
    },
  };
  for (const [what, plugin] of Object.entries(cases)) {
    assert.equal(isSourceTagsPlugin(plugin), false, what);
    assert.equal(nativeByName(plugin, "serve"), false, what);
  }
});

test("the probe runs once per instance", () => {
  let calls = 0;
  const plugin = {
    name: SOURCE_TAGS_PLUGIN,
    transform: (code) => {
      calls += 1;
      return tagging(code);
    },
  };
  assert.equal(isSourceTagsPlugin(plugin), true);
  assert.equal(isSourceTagsPlugin(plugin), true);
  assert.equal(nativeByName(plugin, "serve"), true);
  assert.equal(calls, 1);
});

test("a promise answer is nobody's, its rejection included", async () => {
  // An unhandled rejection would fail the test process.
  assert.equal(settled(Promise.reject(new Error("later"))), null);
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(settled("x"), "x");
  assert.equal(transformedCode("code"), "code");
  assert.equal(transformedCode({ code: "c" }), "c");
  assert.equal(transformedCode({ map: null }), null);
  assert.equal(transformedCode(null), null);
});
