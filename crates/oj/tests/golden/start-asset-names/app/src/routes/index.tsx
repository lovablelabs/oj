import { createFileRoute } from "@tanstack/react-router";

import fontsUrl from "../fonts.css?url";
import logo from "../logo.png";

export const Route = createFileRoute("/")({
  head: () => ({ links: [{ rel: "stylesheet", href: fontsUrl }] }),
  component: () => (
    <main className="hero">
      <img src={logo} alt="" width={64} height={64} />
      <h1>Named assets</h1>
    </main>
  ),
});
