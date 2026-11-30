import { a as __toESM, n as require_react, t as require_jsx_runtime } from "./jsx-runtime-HASH.js";
import { t as shout } from "./format-HASH.js";
import "./router-HASH.js";
// src/lib/spawn.ts
var import_react = /* @__PURE__ */ __toESM(require_react());
function spawnSummer(values, onSum) {
	const worker = new Worker(new URL("./w.ts", import.meta.url), { type: "module" });
	worker.onmessage = (e) => onSum(e.data);
	worker.postMessage(values);
	return () => worker.terminate();
}
// src/routes/about.tsx?tsr-split=component
var import_jsx_runtime = require_jsx_runtime();
function About() {
	const [extra, setExtra] = (0, import_react.useState)("");
	const [sum, setSum] = (0, import_react.useState)(0);
	(0, import_react.useEffect)(() => {
		import("./heavy-HASH.js").then((m) => setExtra(m.heavy()));
	}, []);
	(0, import_react.useEffect)(() => spawnSummer([
		1,
		2,
		3
	], setSum), []);
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("section", {
		className: "about",
		children: [
			/* @__PURE__ */ (0, import_jsx_runtime.jsx)("h1", { children: shout("about") }),
			/* @__PURE__ */ (0, import_jsx_runtime.jsx)("p", { children: extra }),
			/* @__PURE__ */ (0, import_jsx_runtime.jsx)("p", { children: sum })
		]
	});
}
export { About as component };
