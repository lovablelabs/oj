// Every built-in env field in one module, next to a `process.env` read in
// app code: each is replaced by a literal in the client build.
export function describe() {
  return {
    mode: import.meta.env.MODE,
    base: import.meta.env.BASE_URL,
    prod: import.meta.env.PROD,
    dev: import.meta.env.DEV,
    ssr: import.meta.env.SSR,
    node: process.env.NODE_ENV,
  };
}
