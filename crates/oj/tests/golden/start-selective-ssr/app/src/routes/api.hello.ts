import { createFileRoute } from "@tanstack/react-router";

// An API route: a GET handler and no component.
export const Route = createFileRoute("/api/hello")({
  server: {
    handlers: {
      GET: ({ request }) => Response.json({ hello: new URL(request.url).pathname }),
    },
  },
});
