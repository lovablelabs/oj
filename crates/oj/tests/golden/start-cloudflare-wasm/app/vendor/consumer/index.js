// The consumer of a local package with a `workerd` exports condition: its
// bare import resolves from this directory's own node_modules, to the file
// the building environment's conditions pick.
export { add, variant } from "hl-wasm";
