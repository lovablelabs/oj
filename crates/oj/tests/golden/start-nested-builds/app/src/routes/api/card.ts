import { createFileRoute } from "@tanstack/react-router";

import cardHostUrl from "virtual:card-host-url";

// A server route handing embedding sites the host script's URL: the virtual
// module is bundled into the server, so its value must match the client's.
export const Route = createFileRoute("/api/card")({
  server: {
    handlers: {
      GET: () => Response.json({ url: cardHostUrl }),
    },
  },
});
