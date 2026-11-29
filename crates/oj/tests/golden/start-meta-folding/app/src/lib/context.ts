// A module both environments import, with a top-level await of a Node
// builtin behind `import.meta.env.SSR`: the server keeps the await, the
// client folds the whole block and stays synchronous.
let store: { getStore(): string | undefined } | undefined;

if (import.meta.env.SSR) {
  const { AsyncLocalStorage } = await import("node:async_hooks");
  store = new AsyncLocalStorage<string>();
}

export function requestId(): string {
  return store?.getStore() ?? "client";
}
