import { add } from "./math.js";

self.onmessage = async (event) => {
  const { double } = await import("./double.js");
  self.postMessage(double(add(event.data, 1)));
};
