import { createFileRoute } from "@tanstack/react-router";

// The loader runs on the server and its data is in the document; the
// component renders in the browser only.
export const Route = createFileRoute("/data")({
  ssr: "data-only",
  loader: () => ({ facts: ["runs on the server", "renders in the browser"] }),
  notFoundComponent: () => <p>no data</p>,
  component: Data,
});

function Data() {
  const { facts } = Route.useLoaderData();
  return (
    <ol>
      {facts.map((fact) => (
        <li key={fact}>{fact}</li>
      ))}
    </ol>
  );
}
