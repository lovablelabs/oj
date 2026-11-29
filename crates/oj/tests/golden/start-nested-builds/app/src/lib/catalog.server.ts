import { clean } from "#vendor/html-tools/index.js";

import { shout } from "@app/lib/format";

// Loaded by the catalog plugin's dev server, never bundled: the entries'
// HTML is cleaned by a CommonJS package that itself requires an ESM-only
// parser, and the helper comes through the tsconfig path.
const entries = [
  { slug: "alpha", title: "<b>Alpha</b> card", tags: ["first", "<i>live</i>"] },
  { slug: "beta", title: "Beta &amp; co", tags: [] },
  { slug: "gamma", title: "<p>Gamma</p>", tags: ["last"] },
];

export async function loadCatalog() {
  return {
    source: "catalog.server.ts",
    count: entries.length,
    items: entries.map((entry) => ({
      slug: entry.slug,
      title: clean(entry.title),
      heading: shout(clean(entry.title)),
      tags: entry.tags.map(clean),
    })),
  };
}
