import { workerReport } from "#vendor/consumer/worker.js";

self.onmessage = () => {
  self.postMessage(JSON.stringify(workerReport()));
};
