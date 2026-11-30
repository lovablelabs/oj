import { createFileRoute } from "@tanstack/react-router";
import { useEffect, useState } from "react";

import { shout } from "@app/lib/format";
import { spawnSummer } from "@app/lib/spawn";
import "../about.css";

export const Route = createFileRoute("/about")({
  component: About,
});

function About() {
  const [extra, setExtra] = useState("");
  const [sum, setSum] = useState(0);
  useEffect(() => {
    import("../lib/heavy").then((m) => setExtra(m.heavy()));
  }, []);
  useEffect(() => spawnSummer([1, 2, 3], setSum), []);
  return (
    <section className="about">
      <h1>{shout("about")}</h1>
      <p>{extra}</p>
      <p>{sum}</p>
    </section>
  );
}
