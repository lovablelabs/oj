// An audio worklet module as a bundled worker URL (handed to
// `addModule`, never imported), a module worker that reaches a wasm file
// by `new URL(…, import.meta.url)`, and that wasm file as a URL from the
// app itself.
import processorUrl from "../workers/audio-processor.ts?worker&url";
import blobUrl from "../workers/blob.wasm?url";

export const mediaUrls = { processorUrl, blobUrl };

export function startDecoder(onSize: (n: number) => void): () => void {
  const worker = new Worker(new URL("../workers/decoder.ts", import.meta.url), { type: "module" });
  worker.onmessage = (e: MessageEvent<number>) => onSize(e.data);
  worker.postMessage("decode");
  return () => worker.terminate();
}

export async function installProcessor(context: AudioContext): Promise<string> {
  await context.audioWorklet.addModule(processorUrl);
  return `worklet from ${processorUrl}`;
}
