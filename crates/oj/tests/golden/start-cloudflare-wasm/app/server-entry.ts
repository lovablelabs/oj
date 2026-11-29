import handler, { createServerEntry } from "@tanstack/react-start/server-entry";

// The Worker's entry (wrangler's `main`): Start's default handler wrapped so
// every response carries a header, as an app's error or logging wrapper does.
export default createServerEntry({
  async fetch(request) {
    const upstream = await handler.fetch(request);
    const response = new Response(upstream.body, upstream);
    response.headers.set("x-worker-entry", "app");
    return response;
  },
});
