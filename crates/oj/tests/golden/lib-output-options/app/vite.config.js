import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));

export default {
  build: {
    lib: {
      entry: path.resolve(here, "src/index.js"),
      name: "GoldenLib",
      formats: ["es", "umd"],
      fileName: "golden-lib-opts",
    },
    rolldownOptions: {
      external: ["react", /^@scope\//],
      output: {
        globals: { react: "React", "@scope/util": "ScopeUtil" },
        banner: "/*! golden lib */",
        footer: "/* end */",
        exports: "named",
        hashCharacters: "hex",
      },
    },
  },
};
