// A small tokenizer, laid out as a vendored library: an index re-exporting
// its parts, which the chunk policy groups by directory.
export { tokenize, type Token } from "./tokens";
export { toTree, type Node } from "./ast";

import { tokenize, type Token } from "./tokens";

export function parse(source: string): Token[] {
  return tokenize(source).filter((t) => t.kind !== "space" || t.text.includes("\n"));
}
