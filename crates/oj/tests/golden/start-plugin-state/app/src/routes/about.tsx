import { createFileRoute } from "@tanstack/react-router";

import { shout } from "@app/lib/format";
import "./about.css";

export const Route = createFileRoute("/about")({
  component: () => <section className="about">{shout("about")}</section>,
});
