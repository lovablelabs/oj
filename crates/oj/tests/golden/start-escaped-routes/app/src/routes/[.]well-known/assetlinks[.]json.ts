import { createFileRoute } from "@tanstack/react-router";

// `[.]well-known/assetlinks[.]json.ts`: a directory whose name starts with an
// escaped dot, and a file with one, as the route `/.well-known/assetlinks.json`
// answering JSON.
export const Route = createFileRoute("/.well-known/assetlinks.json")({
  server: {
    handlers: {
      GET: () =>
        Response.json([
          {
            relation: ["delegate_permission/common.handle_all_urls"],
            target: { namespace: "web", site: "https://example.com" },
          },
        ]),
    },
  },
});
