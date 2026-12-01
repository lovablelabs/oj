import * as stylex from "@stylexjs/stylex";
import { createRootRoute, HeadContent, Link, Outlet, Scripts } from "@tanstack/react-router";
import { useEffect } from "react";

import "@fontsource-variable/roboto-mono";
import "../globals.css";
import globalsUrl from "../globals.css?url";
import "../prose.css";
import "../styles.css";
import { eagerBadge } from "../../vendor/ui/eager";
import { logClient } from "../lib/log";

// The globals sheet is both imported (so it is part of the entry's
// stylesheet, with the entry's own) and linked by its URL from `head()`;
// the compiled StyleX rules are appended to the linked copy.
export const Route = createRootRoute({
  head: () => ({
    meta: [{ title: import.meta.env.VITE_TITLE }],
    links: [{ rel: "stylesheet", href: globalsUrl }],
  }),
  component: Root,
});

const styles = stylex.create({
  page: {
    minHeight: stylex.firstThatWorks("100dvh", "100vh"),
    display: "grid",
    gridTemplateRows: "auto 1fr",
  },
  nav: {
    display: "flex",
    gap: 16,
    paddingBlock: 12,
    paddingInline: 24,
    borderBottomWidth: 1,
    borderBottomStyle: "solid",
    borderBottomColor: "#d8d8de",
  },
  main: {
    width: "100%",
    maxWidth: "var(--page-max)",
    marginInline: "auto",
    padding: 24,
    boxSizing: "border-box",
  },
});

function Root() {
  useEffect(() => {
    logClient();
  }, []);
  return (
    <html lang="en">
      <head>
        <HeadContent />
      </head>
      <body>
        <div {...stylex.props(styles.page)}>
          <nav {...stylex.props(styles.nav)}>
            <Link to="/">home</Link>
            <Link to="/about">about</Link>
            <Link to="/notes">notes</Link>
            <Link to="/docs">docs</Link>
            <Link to="/widget">widget</Link>
            <span className="visually-hidden">{eagerBadge}</span>
          </nav>
          <main {...stylex.props(styles.main)}>
            <Outlet />
          </main>
        </div>
        <Scripts />
      </body>
    </html>
  );
}
