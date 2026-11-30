import { createFileRoute, Link } from "@tanstack/react-router";
import { envName } from "virtual:env-name";

import intro from "../content/intro.note";
import logo from "../logo.svg?url";
import { shout } from "@app/lib/format";
import { mark } from "@app/lib/marks";

export const Route = createFileRoute("/")({
  component: Index,
});

function Index() {
  return (
    <main data-env={envName} data-mode={__MODE_TAG__}>
      <img src={logo} alt="" width={24} height={24} />
      <h1>{shout("home")}</h1>
      <p>{intro}</p>
      <p>{mark}</p>
      <Link to="/about">about</Link>
    </main>
  );
}
