// A stylesheet as an entry point whose rule names a file by url(): the
// entry's chunk holds no JS, so the build drops it and its sheet is the
// entry, and the file the sheet names, over no inline limit so it is
// emitted, is listed under the sheet's manifest row as `assets` (css-post
// moves the dropped chunk's files to the sheet's record).
import { resolve } from "node:path";
export default {
  input: {
    index: resolve(import.meta.dirname, "index.html"),
    styled: resolve(import.meta.dirname, "styled.css"),
  },
  build: { manifest: true, assetsInlineLimit: 0 },
};
