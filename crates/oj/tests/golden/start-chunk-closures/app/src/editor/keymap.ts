import type { KeyboardEvent } from "react";

import type { Model } from "./model";

const KEYS: Record<string, string> = { b: "bold", k: "link" };

export function bindKeys(model: Model) {
  return (e: KeyboardEvent) => {
    if (!(e.ctrlKey || e.metaKey)) return;
    const name = KEYS[e.key];
    if (name) {
      e.preventDefault();
      model.apply(name);
    }
  };
}
