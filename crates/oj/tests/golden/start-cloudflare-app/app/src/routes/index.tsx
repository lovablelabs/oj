import { createFileRoute, Link } from "@tanstack/react-router";
import { createServerFn } from "@tanstack/react-start";
import { useEffect, useState } from "react";

import { shout } from "@app/lib/format";
import logo from "../logo.svg?url";

// Gated on the flag `define` sets per environment: `true` in the Worker, so
// the bundler drops the import and the browser-only module behind it never
// reaches the server bundle; `false` in the browser, where the chunk is lazy.
const loadLazy = globalThis.__SSR__ ? null : () => import("../lib/lazy");

const getGreeting = createServerFn({ method: "GET" }).handler(async () => ({
  text: shout(`hello from ${globalThis.__SSR__ ? "the worker" : "the browser"}`),
}));

export const Route = createFileRoute("/")({
  loader: () => getGreeting(),
  component: Index,
});

function Index() {
  const data = Route.useLoaderData();
  const [extra, setExtra] = useState("");
  useEffect(() => {
    loadLazy?.().then((m) => setExtra(m.describe()));
  }, []);
  return (
    <main>
      <img src={logo} alt="" width={24} height={24} />
      <h1>{data.text}</h1>
      <p>{extra}</p>
      <Link to="/about">about</Link>
      <Link to="/tracking">tracking</Link>
    </main>
  );
}
