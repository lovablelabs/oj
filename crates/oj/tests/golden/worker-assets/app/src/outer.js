import big from "./big.png";
import sheet from "./a.css?url";
import Inner from "./inner.js?worker";
import innerUrl from "./inner.js?worker&url";

new Inner();
self.onmessage = () => {
  self.postMessage([big, sheet, new URL("./big.png", import.meta.url).href, innerUrl]);
};
