import { truncate } from "@app/lib/format";
import type { EditorPlugin } from "../model";

export const link: EditorPlugin = {
  name: "link",
  run: (tokens) =>
    tokens.map((t) =>
      t.kind === "word" && t.text.startsWith("http") ? { ...t, text: `[${truncate(t.text, 24)}](${t.text})` } : t,
    ),
};
