import { createServerFn } from "@tanstack/react-start";
// The Cloudflare runtime's bindings: under the Cloudflare plugin, workerd's
// own module; under oj's Node SSR (dev, and a plain build's server) a shim
// (cf-workers.mjs) whose `env` carries the wrangler `vars` of wrangler.jsonc.
import { env } from "cloudflare:workers";

// A server function: runs server-side only. The client calls it over the wire;
// on SSR it runs inline. Returns a value the index route renders, so a plain
// GET of "/" proves the server-fn round-trip worked during SSR.
export const getGreeting = createServerFn({ method: "GET" }).handler(async () => {
  const edition = (env as unknown as Record<string, unknown>).EDITION ?? "unknown";
  return { message: "server-fn-marker", edition: String(edition) };
});
