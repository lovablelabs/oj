import { createRootRoute, HeadContent, Link, Outlet, Scripts } from "@tanstack/react-router";

import "../styles.css";

// The document is rendered on the server whatever the default (a child
// cannot be more server-rendered than its parent).
export const Route = createRootRoute({
  ssr: true,
  head: () => ({ meta: [{ charSet: "utf-8" }, { title: import.meta.env.VITE_TITLE }] }),
  component: Root,
});

function Root() {
  return (
    <html lang="en">
      <head>
        <HeadContent />
      </head>
      <body>
        <nav>
          <Link to="/">home</Link>
          <Link to="/shell">shell</Link>
          <Link to="/data">data</Link>
        </nav>
        <Outlet />
        <Scripts />
      </body>
    </html>
  );
}
