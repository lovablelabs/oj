// The app's consumer of its vendored packages: every bare import below
// resolves from the node_modules beside this file.
import { target, flavor } from "cond-pkg";
import { env } from "cond-pkg/env";
import { format, kind } from "dual-format";
import { animate } from "motion-like";
import browserField from "cjs-browser-field";
import { flags } from "env-reader";
import { host } from "deep-host";

export function report() {
  return {
    condition: target,
    flavor,
    env,
    dual: { kind, formatted: format("x") },
    motion: animate("fade"),
    browserField: browserField.describe(),
    flags: flags(),
    nested: host(),
  };
}

export async function loadPlugin() {
  const plugin = await import("dual-format/plugins/markdown");
  return plugin.default;
}
