import Kinds from "./kinds.ts?worker";

const worker = new Kinds();
worker.postMessage(1);
