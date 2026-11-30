// Env reads written for a module that may also run outside Vite: a
// `typeof import.meta` guard and optional chaining on `import.meta.env`,
// as a value, as a comparison and with a fallback for a var that is unset.
export const flag = typeof import.meta !== "undefined" && import.meta.env?.VITE_FLAG;

export const missing = import.meta.env?.VITE_MISSING ?? "unset";

export function flagged(): boolean {
  return (typeof import.meta !== "undefined" && import.meta.env?.VITE_FLAG) === "on";
}
