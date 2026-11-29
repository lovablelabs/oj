// The env shapes of a module shared with a non-Vite runtime: optional
// chaining on `import.meta.env` behind a `typeof import.meta` guard, and
// both branches of `import.meta.env.SSR`.
export function titleOrDefault(): string {
  const fromEnv = typeof import.meta !== "undefined" ? import.meta.env?.VITE_TITLE : undefined;
  return fromEnv ?? "untitled";
}

export function side(): string {
  if (import.meta.env.SSR) {
    return "server";
  } else {
    return "client";
  }
}

export const runtime = import.meta.env.SSR ? "node" : "browser";
