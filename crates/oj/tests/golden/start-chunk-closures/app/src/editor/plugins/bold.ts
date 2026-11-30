import type { EditorPlugin } from "../model";

export const bold: EditorPlugin = {
  name: "bold",
  run: (tokens) => tokens.map((t) => (t.kind === "word" ? { ...t, text: `**${t.text}**` } : t)),
};
