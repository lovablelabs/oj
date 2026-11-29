import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));

// Two packages kept beside the app (a fixture cannot carry a node_modules of
// its own): one with only a `jsnext:main` beside `main`, one whose
// `browser` field remaps its entry while `mainFields` names no `browser`.
export default {
  resolve: {
    mainFields: ["module", "main"],
    alias: {
      "jsnext-only": path.resolve(here, "vendor/jsnext-only"),
      "browser-mapped": path.resolve(here, "vendor/browser-mapped"),
    },
  },
};
