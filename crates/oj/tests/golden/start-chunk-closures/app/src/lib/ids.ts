import HashWorker from "../workers/hash?worker";

let counter = 0;

export function nextId(prefix: string): string {
  counter += 1;
  return `${prefix}-${counter}`;
}

export function hashInWorker(text: string): Promise<string> {
  return new Promise((resolve) => {
    const worker = new HashWorker();
    worker.onmessage = (e: MessageEvent<string>) => {
      resolve(e.data);
      worker.terminate();
    };
    worker.postMessage(text);
  });
}
