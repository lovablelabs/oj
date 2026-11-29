import type { Token } from "./tokens";

export interface Node {
  type: "line" | "word";
  children: Node[];
  text?: string;
}

export function toTree(tokens: Token[]): Node {
  const root: Node = { type: "line", children: [] };
  let line = root;
  for (const token of tokens) {
    if (token.kind === "space" && token.text.includes("\n")) {
      line = { type: "line", children: [] };
      root.children.push(line);
    } else if (token.kind === "word") {
      line.children.push({ type: "word", children: [], text: token.text });
    }
  }
  return root;
}
