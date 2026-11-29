// An ESM bridge in the app's own tree: the dev server transforms it, and
// externalizes the CommonJS package it names, resolved from the nested
// node_modules beside it (its exports reached through the default, as a
// CommonJS module's are).
import sanitizer from "cjs-sanitizer";

export function clean(html) {
  return sanitizer.clean(String(html));
}
