import { createRootRoute, HeadContent, Outlet, Scripts } from "@tanstack/react-router";
import { createServerFn } from "@tanstack/react-start";

import "../styles.css";

// The preload list is a virtual module the server-side plugin builds from
// the client bundle it captured, so it only exists in the server build: a
// server function's handler is the one place to import it from.
const getPreloads = createServerFn({ method: "GET" }).handler(async () => {
  const m = await import("virtual:preload-manifest");
  return m.default;
});

export const Route = createRootRoute({
  head: () => ({ meta: [{ title: import.meta.env.VITE_TITLE }] }),
  loader: () => getPreloads(),
  component: Root,
});

function Root() {
  const preloads = Route.useLoaderData();
  return (
    <html lang="en">
      <head>
        <HeadContent />
        {preloads.map((href) => (
          <link key={href} rel="modulepreload" href={href} />
        ))}
      </head>
      <body>
        <Outlet />
        <Scripts />
      </body>
    </html>
  );
}
