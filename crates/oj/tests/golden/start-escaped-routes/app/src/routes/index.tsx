import { createFileRoute, Link } from "@tanstack/react-router";

import { shout } from "@app/lib/format";
// A public file read as text through a relative path into `public/`, and a
// public file by its absolute URL: both stay out of the assets directory.
import securityTxt from "../../public/.well-known/security.txt?raw";
import logo from "/img/logo.svg";

export const Route = createFileRoute("/")({
  component: Index,
});

function Index() {
  return (
    <main>
      <img src={logo} alt="" width={24} height={24} />
      <h1>{shout("home")}</h1>
      <pre>{securityTxt}</pre>
      <Link to="/pricing.legacy">legacy pricing</Link>
      <a href="/llms.txt">llms.txt</a>
      <a href="/.well-known/assetlinks.json">assetlinks</a>
    </main>
  );
}
