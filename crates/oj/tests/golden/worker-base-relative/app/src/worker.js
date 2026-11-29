import big from "./big.png";

self.onmessage = () => {
  self.postMessage([big, new URL("./big.png", import.meta.url).href]);
};
