import Counter from "./counter.js?worker";

const worker = new Counter();
worker.postMessage(1);
worker.onmessage = (event) => console.log(event.data);
