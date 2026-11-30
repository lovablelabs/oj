// A module worker that fetches a wasm file beside it.
const wasmUrl = new URL("./blob.wasm", import.meta.url);

self.onmessage = async () => {
  const bytes = await (await fetch(wasmUrl)).arrayBuffer();
  self.postMessage(bytes.byteLength);
};
