// The small JSON forms: a default import (an object literal), a named
// import of one key, an import attribute, `?url`, `?raw`, a file whose
// keys are not all identifiers, a top-level array, and a JSON reached
// through a vendored package's `exports`.
import meta, { version } from "../data/meta.json";
import settings from "../data/settings.json" with { type: "json" };
import schemaUrl from "../data/schema.json?url";
import metaText from "../data/meta.json?raw";
import headers, { plain, _private } from "../data/headers.json";
import tags from "../data/tags.json";
import { vendorData } from "#data";

export const smallJson = {
  name: meta.name,
  version,
  search: meta.features.search,
  pageSize: settings.pageSize,
  locales: settings.locales.join(","),
  schemaUrl,
  metaTextLength: metaText.length,
  contentType: headers["content-type"],
  first: headers["1st"],
  plain,
  underscored: _private,
  tagCount: tags.length,
  lastTag: tags[tags.length - 1],
  vendorWeight: vendorData.entries.reduce((sum, e) => sum + e.weight, 0),
};
