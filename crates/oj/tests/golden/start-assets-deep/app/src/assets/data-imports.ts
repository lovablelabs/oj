// JSON as a module (a few KB, under the stringify threshold), JSON with an
// import attribute, JSON as a URL, and a tiny audio file as a URL (a data
// URL under the inline limit).
import catalog from "../data/catalog.json";
import settings from "../data/settings.json" with { type: "json" };
import schemaUrl from "../data/schema.json?url";
import beepUrl from "../media/beep.mp3?url";

export const dataImports = {
  itemCount: catalog.items.length,
  firstSku: catalog.items[0].sku,
  pageSize: settings.pageSize,
  schemaUrl,
  beepUrl,
};
