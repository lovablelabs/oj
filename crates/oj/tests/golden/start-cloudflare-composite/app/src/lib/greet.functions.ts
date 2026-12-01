import { createServerFn } from "@tanstack/react-start";

// Three server functions in one module, two in another (count.functions.ts):
// the resolver module lists them by id, not by file.
export const greet = createServerFn({ method: "GET" })
  .inputValidator((name: string) => name)
  .handler(async ({ data }) => `hello ${data}`);

export const shout = createServerFn({ method: "GET" })
  .inputValidator((name: string) => name)
  .handler(async ({ data }) => `${data.toUpperCase()}!`);

export const whisper = createServerFn({ method: "GET" })
  .inputValidator((name: string) => name)
  .handler(async ({ data }) => `(${data.toLowerCase()})`);
