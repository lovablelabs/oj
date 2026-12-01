import { createFileRoute } from "@tanstack/react-router";
import { useEffect, useState } from "react";

import { logClient } from "@app/lib/log";
import { classes } from "@app/lib/classes";
import dates from "virtual:data/dates/fr";

// A client-only route: its split component reaches the server build as a
// `?tsr-split` payload, which the config's ssr-only transform turns into a
// throwing stub; the client keeps the real one.
export const Route = createFileRoute("/widget")({
  ssr: false,
  component: Widget,
});

function Widget() {
  const [tag, setTag] = useState("pending");
  useEffect(() => {
    logClient();
    setTag(__BUILD_TAG__);
  }, []);
  return (
    <section className={classes("widget", tag === "build" && "built")}>
      <h2>widget</h2>
      <p>
        dates: {dates.entries.short} ({dates.locale}); tag: {tag}
      </p>
    </section>
  );
}
