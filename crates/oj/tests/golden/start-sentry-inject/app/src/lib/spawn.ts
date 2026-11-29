export function spawnSummer(values: number[], onSum: (n: number) => void): () => void {
  const worker = new Worker(new URL("./w.ts", import.meta.url), { type: "module" });
  worker.onmessage = (e: MessageEvent<number>) => onSum(e.data);
  worker.postMessage(values);
  return () => worker.terminate();
}
