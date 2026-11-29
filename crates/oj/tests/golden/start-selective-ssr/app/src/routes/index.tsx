import { createFileRoute } from "@tanstack/react-router";
import { createServerFn } from "@tanstack/react-start";

import { shout } from "@app/lib/format";
import themeUrl from "../theme.css?url";

const getGreeting = createServerFn({ method: "GET" }).handler(({ context }) => ({
  text: shout("hello"),
  stamp: (context as { stamp?: string }).stamp ?? "none",
}));

// Rendered on the server, against the app's default: its loader's data is in
// the document, its stylesheet linked by URL from `head()`, its response
// carrying the headers `headers()` names.
export const Route = createFileRoute("/")({
  ssr: true,
  staticData: { section: "home" },
  loader: () => getGreeting(),
  headers: () => ({ "cache-control": "public, max-age=60" }),
  head: ({ loaderData }) => ({
    meta: [{ name: "description", content: loaderData?.text ?? "" }],
    links: [{ rel: "stylesheet", href: themeUrl }],
  }),
  pendingComponent: () => <p>loading home</p>,
  component: Home,
});

function Home() {
  const { text, stamp } = Route.useLoaderData();
  const { section } = Route.useMatch().staticData;
  return (
    <main data-section={section}>
      <h1>{text}</h1>
      <p>{stamp}</p>
    </main>
  );
}
