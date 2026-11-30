import { a as __toESM, n as require_react, t as require_jsx_runtime } from "./jsx-runtime-HASH.js";
import { t as shout } from "./format-HASH.js";
import "./router-HASH.js";
// src/routes/about.tsx?tsr-split=component
var import_react = /* @__PURE__ */ __toESM(require_react());
var import_jsx_runtime = require_jsx_runtime();
function About() {
	const [extra, setExtra] = (0, import_react.useState)("");
	(0, import_react.useEffect)(() => {
		import("./heavy-HASH.js").then((m) => setExtra(m.heavy()));
	}, []);
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("section", {
		className: "about",
		children: [/* @__PURE__ */ (0, import_jsx_runtime.jsx)("h1", { children: shout("about") }), /* @__PURE__ */ (0, import_jsx_runtime.jsx)("p", { children: extra })]
	});
}
export { About as component };

//# sourceMappingURL=about-HASH.js.map