import { createFileRoute, Link } from "@tanstack/react-router";
import { createServerFn } from "@tanstack/react-start";

import { add, variant } from "#hl";

// The loader runs on the Worker, where `#hl` resolves through the `workerd`
// condition to the module that imports `core.wasm` outright; the component
// renders on both sides, so the browser bundle carries the inline variant
// (the same `add`, from base64) and the Worker's render the module one.
const getSum = createServerFn({ method: "GET" }).handler(async () => ({
  sum: add(2, 3),
  variant,
}));

export const Route = createFileRoute("/")({
  loader: () => getSum(),
  component: Index,
});

function Index() {
  const data = Route.useLoaderData();
  return (
    <main>
      <h1>{import.meta.env.VITE_TITLE}</h1>
      <p>
        loader: {data.sum} from {data.variant}
      </p>
      <p>render: {add(20, 22)}</p>
      <Link to="/about">about</Link>
    </main>
  );
}
