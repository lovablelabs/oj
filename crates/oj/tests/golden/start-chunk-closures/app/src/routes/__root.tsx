import { createRootRoute, HeadContent, Outlet, Scripts } from "@tanstack/react-router";

import { Shell } from "@app/ui/shell";
import { detectLocale } from "@app/lib/i18n";
import "../styles.css";

export const Route = createRootRoute({
  head: () => ({ meta: [{ title: import.meta.env.VITE_TITLE }] }),
  component: Root,
});

function Root() {
  return (
    <html lang={detectLocale()}>
      <head>
        <HeadContent />
      </head>
      <body>
        <Shell>
          <Outlet />
        </Shell>
        <Scripts />
      </body>
    </html>
  );
}
