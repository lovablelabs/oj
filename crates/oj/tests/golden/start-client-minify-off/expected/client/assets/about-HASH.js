import { a as require_react, i as require_jsx_runtime, n as __vitePreload, o as __toESM } from "./index-HASH.js";
// src/lib/format.ts
var import_react = /* @__PURE__ */ __toESM(require_react());
function shout(s) {
	return `${s.toUpperCase()}!`;
}
// src/routes/about.tsx?tsr-split=component
var import_jsx_runtime = require_jsx_runtime();
function About() {
	const [extra, setExtra] = (0, import_react.useState)("");
	(0, import_react.useEffect)(() => {
		__vitePreload(() => import("./heavy-HASH.js").then((m) => setExtra(m.heavy())), []);
	}, []);
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("section", {
		className: "about",
		children: [/* @__PURE__ */ (0, import_jsx_runtime.jsx)("h1", { children: shout("about") }), /* @__PURE__ */ (0, import_jsx_runtime.jsx)("p", { children: extra })]
	});
}
export { About as component };
