import { createFileRoute } from "@tanstack/react-router";

// `llms[.]txt.ts`: an API route at `/llms.txt`, a plain-text GET handler and
// no component.
export const Route = createFileRoute("/llms.txt")({
  server: {
    handlers: {
      GET: () =>
        new Response("# Golden\n\n> A small site with escaped route segments.\n", {
          headers: { "content-type": "text/plain" },
        }),
    },
  },
});
