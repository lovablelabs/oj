import { createFileRoute, Link } from "@tanstack/react-router";
import { createServerFn } from "@tanstack/react-start";

import shared from "@app/data/shared.json";
import { smallJson } from "@app/lib/small-json";

// A JSON both sides read: the server function pages by its limits, the
// component prints its regions.
const getPage = createServerFn({ method: "GET" }).handler(async () => ({
  perPage: shared.limits.perPage,
  maxPages: shared.limits.maxPages,
}));

export const Route = createFileRoute("/")({
  loader: () => getPage(),
  component: Index,
});

function Index() {
  const page = Route.useLoaderData();
  return (
    <main>
      <h1>
        {smallJson.name} {smallJson.version}
      </h1>
      <p>
        {page.perPage} per page, {page.maxPages} pages, regions {shared.regions.join(" ")}
      </p>
      <dl>
        {Object.entries(smallJson).map(([key, value]) => (
          <div key={key}>
            <dt>{key}</dt>
            <dd>{String(value)}</dd>
          </div>
        ))}
      </dl>
      <a href={smallJson.schemaUrl}>schema</a>
      <Link to="/catalog">catalog</Link>
    </main>
  );
}
