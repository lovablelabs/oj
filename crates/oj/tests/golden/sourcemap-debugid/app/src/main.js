import clsx from "clsx";
import { helper } from "./helper.js";

console.log(clsx("a", { b: true }), helper());
import("./lazy.js").then((m) => m.lazy());
