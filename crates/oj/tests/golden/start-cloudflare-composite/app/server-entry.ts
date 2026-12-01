import handler, { createServerEntry } from "@tanstack/react-start/server-entry";

import { classes } from "./src/lib/classes";

// The Worker's entry (wrangler's `main`): Start's default handler wrapped so
// every response carries a header. `classes` reaches a dependency the build
// replaces with a stub (a pre resolveId over its bare specifier), as a large
// app stubs a recorder's package out of its builds.
export default createServerEntry({
  async fetch(request) {
    const upstream = await handler.fetch(request);
    const response = new Response(upstream.body, upstream);
    response.headers.set("x-worker-entry", classes("app", "worker"));
    return response;
  },
});
