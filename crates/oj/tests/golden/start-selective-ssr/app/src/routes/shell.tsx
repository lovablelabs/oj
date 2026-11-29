import { createFileRoute } from "@tanstack/react-router";

// Not rendered on the server: the document holds the shell, the browser runs
// the loader and renders the component; the pending component stands in.
export const Route = createFileRoute("/shell")({
  ssr: false,
  loader: () => ({ rows: ["first", "second"] }),
  pendingComponent: () => <p className="pending">loading shell</p>,
  component: Shell,
});

function Shell() {
  const { rows } = Route.useLoaderData();
  return (
    <ul>
      {rows.map((row) => (
        <li key={row}>{row}</li>
      ))}
    </ul>
  );
}
