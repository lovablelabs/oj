// A server-only module: a top-level await of a Node builtin behind the SSR
// branch, reached through a server function alone.
let storeName = "none";

if (import.meta.env.SSR) {
  const { AsyncLocalStorage } = await import("node:async_hooks");
  storeName = new AsyncLocalStorage<string>().constructor.name;
}

export function requestStore(): string {
  return storeName;
}
