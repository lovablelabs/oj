// The consumer of a local package: its sheet and a font behind a wildcard
// export, each as a URL. The sheet's own `url(./fonts/a.woff2)` is rebased
// to the emitted font.
export { default as kitSheetUrl } from "ui-kit/style.css?url";
export { default as kitFontUrl } from "ui-kit/fonts/a.woff2?url";
