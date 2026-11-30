import { createFileRoute } from "@tanstack/react-router";

import { LOCALES } from "@app/lib/i18n";
import { Card } from "@app/ui/card";

// Each locale's data is a virtual module the i18n plugin provides, imported
// lazily per locale and per group, so every locale is a dynamic entry of
// its own, named by the plugin's chunkFileNames wrapper.
export const Route = createFileRoute("/locale/$lang")({
  loader: async ({ params }) => {
    const [strings, dates] =
      params.lang === "fr"
        ? await Promise.all([import("virtual:data/strings/fr"), import("virtual:data/dates/fr")])
        : await Promise.all([import("virtual:data/strings/en"), import("virtual:data/dates/en")]);
    return { greeting: strings.default.entries.hello, short: dates.default.entries.short };
  },
  component: Locale,
});

function Locale() {
  const { greeting, short } = Route.useLoaderData();
  return (
    <Card title={greeting}>
      <time>{short}</time>
      <small>{LOCALES.join(" / ")}</small>
    </Card>
  );
}
