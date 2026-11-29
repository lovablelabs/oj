import("./lazy.js").then((m) => m.lazy());
console.log("main");

import Mapped from "./worker.js?worker";
new Mapped().postMessage(3);
