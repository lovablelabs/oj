import { createFileRoute } from "@tanstack/react-router";

import { build, check } from "#vendor/runtime-flags/index.js";

declare global {
  // eslint-disable-next-line no-var
  var __APP_SSR__: boolean;
}

export const Route = createFileRoute("/")({
  loader: () => ({
    title: import.meta.env.VITE_TITLE,
    flag: import.meta.env.VITE_FLAG,
    api: import.meta.env.VITE_API,
    secret: import.meta.env.SECRET,
    mode: import.meta.env.MODE,
    dev: import.meta.env.DEV,
    prod: import.meta.env.PROD,
    ssr: import.meta.env.SSR,
    node: process.env.NODE_ENV,
    build,
    label: check("index"),
  }),
  component: Index,
});

function Index() {
  const data = Route.useLoaderData();
  if (globalThis.__APP_SSR__) {
    return <p>server only</p>;
  }
  if (import.meta.env.DEV) {
    import("../lib/pricing").then((m) => console.log(m.price()));
  }
  return <pre>{JSON.stringify(data)}</pre>;
}
