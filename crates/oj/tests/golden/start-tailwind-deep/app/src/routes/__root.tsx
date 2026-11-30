import { createRootRoute, HeadContent, Outlet, Scripts } from "@tanstack/react-router";

import "../styles/globals.css";
import "../styles/vendor.css";

export const Route = createRootRoute({
  head: () => ({ meta: [{ title: import.meta.env.VITE_TITLE }] }),
  component: Root,
});

function Root() {
  return (
    <html lang="en" data-theme="dark">
      <head>
        <HeadContent />
      </head>
      <body className="bg-white text-brand theme-dark:bg-black theme-dark:text-white">
        <Outlet />
        <Scripts />
      </body>
    </html>
  );
}
