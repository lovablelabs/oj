import { t as shout } from "./format-HASH.js";
import { n as facts_default } from "./router-HASH.js";
import { t as require_jsx_runtime } from "./jsx-runtime-HASH.js";
// src/routes/about.tsx?tsr-split=component
var import_jsx_runtime = require_jsx_runtime();
function About() {
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("section", {
		className: "about",
		children: [/* @__PURE__ */ (0, import_jsx_runtime.jsx)("h1", { children: shout("about") }), /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("p", { children: [
			facts_default.routes,
			" routes on ",
			facts_default.runtime
		] })]
	});
}
export { About as component };
