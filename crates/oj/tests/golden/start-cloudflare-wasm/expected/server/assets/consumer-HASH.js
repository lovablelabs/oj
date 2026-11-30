import wasmModule from "./core-HASH.wasm";
// vendor/consumer/node_modules/hl-wasm/workerd.js
var variant = "workerd";
var add = (a, b) => new WebAssembly.Instance(wasmModule).exports.add(a, b);
export { variant as n, add as t };

//# sourceMappingURL=consumer-HASH.js.map