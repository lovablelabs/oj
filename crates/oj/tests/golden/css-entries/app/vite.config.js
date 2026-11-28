import { resolve } from "node:path";
export default {
  input: {
    index: resolve(import.meta.dirname, "index.html"),
    empty: resolve(import.meta.dirname, "empty.css"),
    empty2: resolve(import.meta.dirname, "empty2.css"),
    styled: resolve(import.meta.dirname, "styled.css"),
  },
  build: { manifest: true },
};
