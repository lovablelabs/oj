// The app's own server entry, as `tanstackStart({ server: { entry: "server" } })` names it.
type ServerEntry = {
  fetch: (request: Request, env: unknown, ctx: unknown) => Promise<Response> | Response;
};

let serverEntry: Promise<ServerEntry> | undefined;

export default {
  async fetch(request: Request, env: unknown, ctx: unknown) {
    serverEntry ??= import("@tanstack/react-start/server-entry").then((m) => (m.default ?? m) as ServerEntry);
    return (await serverEntry).fetch(request, env, ctx);
  },
};
