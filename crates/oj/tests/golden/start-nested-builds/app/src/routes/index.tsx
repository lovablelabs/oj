import { createFileRoute, Link } from "@tanstack/react-router";
import { createServerFn } from "@tanstack/react-start";

import { shout } from "@app/lib/format";
import logo from "../logo.svg?url";
import cardHostUrl from "virtual:card-host-url";

const getGreeting = createServerFn({ method: "GET" }).handler(async () => ({
  text: shout("hello"),
}));

export const Route = createFileRoute("/")({
  loader: () => getGreeting(),
  component: Index,
});

function Index() {
  const data = Route.useLoaderData();
  return (
    <main>
      <img src={logo} alt="" width={24} height={24} />
      <h1>{data.text}</h1>
      <p>
        embed <code>{cardHostUrl}</code>
      </p>
      <Link to="/about">about</Link>
    </main>
  );
}
