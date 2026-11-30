import { createLazyFileRoute } from "@tanstack/react-router";
import { useEffect, useState } from "react";

import { loadHeavy } from "@app/lib/heavy-loader";

export const Route = createLazyFileRoute("/about")({
  component: About,
});

function About() {
  const { title } = Route.useLoaderData();
  const [extra, setExtra] = useState("");
  useEffect(() => {
    loadHeavy?.().then((m) => setExtra(m.heavy()));
  }, []);
  return (
    <section>
      <h1>{title}</h1>
      <p>{extra}</p>
    </section>
  );
}
