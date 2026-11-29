// The consumer of a local package whose only export is a JSON file: the
// package's `exports["."]` points at `./index.json`.
import data from "data-pkg";

export const vendorData = data;
