import { createFileRoute, Link } from "@tanstack/react-router";
import { useEffect, useState } from "react";

import { requestId } from "@app/lib/context";
import { fixture } from "@app/lib/fixtures";
import { flag, flagged, missing } from "@app/lib/flag";
import { describe } from "@app/lib/meta";
import { guideUrl, noteUrl } from "@app/lib/note";

// HMR hooks as a route written for the dev server carries them; the build
// defines `import.meta.hot` as `undefined` and both statements fold.
if (import.meta.hot) import.meta.hot.accept();
import.meta.hot?.dispose(() => {});

export const Route = createFileRoute("/")({
  loader: () => ({ meta: describe(), request: requestId() }),
  component: Index,
});

function Index() {
  const data = Route.useLoaderData();
  const [sample, setSample] = useState("");
  useEffect(() => {
    fixture("alpha").then((text) => setSample(text ?? "no fixtures"));
  }, []);
  return (
    <main>
      <pre>{JSON.stringify(data.meta)}</pre>
      <p>{data.request}</p>
      <p>
        {String(flag)} {missing} {flagged() ? "flagged" : "plain"}
      </p>
      <a href={noteUrl}>note</a>
      <a href={guideUrl}>guide</a>
      <p>{sample}</p>
      <Link to="/about">about</Link>
    </main>
  );
}
