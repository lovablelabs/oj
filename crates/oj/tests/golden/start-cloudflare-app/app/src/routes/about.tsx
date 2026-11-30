import { createFileRoute } from "@tanstack/react-router";

import { shout } from "@app/lib/format";
import facts from "../data/facts.json";
import aboutSheet from "../about.css?url";

// A route whose stylesheet is linked from `head()` by its URL rather than
// imported, and a small JSON import.
export const Route = createFileRoute("/about")({
  head: () => ({
    meta: [{ name: "description", content: `about, ${facts.routes} routes` }],
    links: [{ rel: "stylesheet", href: aboutSheet }],
  }),
  component: About,
});

function About() {
  return (
    <section className="about">
      <h1>{shout("about")}</h1>
      <p>
        {facts.routes} routes on {facts.runtime}
      </p>
    </section>
  );
}
