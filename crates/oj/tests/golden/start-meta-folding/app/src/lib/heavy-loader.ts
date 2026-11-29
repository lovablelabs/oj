declare global {
  // eslint-disable-next-line no-var
  var __SERVER_ONLY__: boolean;
}

// Defined `false` on the client and `true` on the server: the client keeps
// the lazy import (and its chunk), the server folds it to `null`.
export const loadHeavy = globalThis.__SERVER_ONLY__ ? null : () => import("./heavy");
