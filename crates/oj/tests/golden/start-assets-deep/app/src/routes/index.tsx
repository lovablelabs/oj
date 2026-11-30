import { createFileRoute, Link } from "@tanstack/react-router";
import { createServerFn } from "@tanstack/react-start";

import { dataImports } from "@app/assets/data-imports";
import { packageAssets } from "@app/assets/package-sheet";
import { rawTexts } from "@app/assets/raw-imports";
import { Badge } from "@app/components/Badge";
import { runtime, side, titleOrDefault } from "@app/lib/env-shapes";
import { Kinds } from "@app/lib/kinds";

const getStore = createServerFn({ method: "GET" }).handler(async () => {
  const { requestStore } = await import("../server/hooks");
  return { store: requestStore(), side: side() };
});

export const Route = createFileRoute("/")({
  loader: () => getStore(),
  head: () => ({
    links: [
      { rel: "stylesheet", href: packageAssets.sheet },
      { rel: "preload", as: "font", href: packageAssets.font, crossOrigin: "anonymous" },
    ],
  }),
  component: Index,
});

function Index() {
  const data = Route.useLoaderData();
  return (
    <main className="kit">
      <h1>{titleOrDefault()}</h1>
      <p>
        {data.store} / {data.side} / {runtime} / {Kinds.label(Kinds.Mode.A)}
      </p>
      <Badge label={`${dataImports.itemCount} items, first ${dataImports.firstSku}`} />
      <p>page size {dataImports.pageSize}</p>
      <a href={dataImports.schemaUrl}>schema</a>
      <audio src={dataImports.beepUrl} controls />
      <pre>{rawTexts.infra}</pre>
      <pre>{rawTexts.badgeSource}</pre>
      <pre>{rawTexts.notice}</pre>
      <nav>
        <Link to="/content">content</Link> <Link to="/media">media</Link>
      </nav>
    </main>
  );
}
