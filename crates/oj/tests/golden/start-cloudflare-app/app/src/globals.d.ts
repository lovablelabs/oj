// The per-environment flag `define` sets (see vite.config.ts).
declare global {
  // eslint-disable-next-line no-var
  var __SSR__: boolean;
}

export {};
