import Outer from "./outer.js?worker";

new Outer().postMessage(1);
