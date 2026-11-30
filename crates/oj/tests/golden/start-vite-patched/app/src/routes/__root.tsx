import { createRootRoute, HeadContent, Link, Outlet, Scripts } from "@tanstack/react-router";

import "../styles.css";

export const Route = createRootRoute({
  head: () => ({ meta: [{ title: import.meta.env.VITE_TITLE }] }),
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
          <Link to="/">home</Link> <Link to="/reports">reports</Link> <Link to="/docs">docs</Link>
        </nav>
        <Outlet />
        <Scripts />
      </body>
    </html>
  );
}
