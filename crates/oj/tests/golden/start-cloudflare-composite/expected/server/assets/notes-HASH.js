import { a as __toESM, n as require_react, t as require_jsx_runtime } from "./jsx-runtime-HASH.js";
import { t as Panel } from "./Panel-HASH.js";
// src/generated/catalog.json
var import_react = /* @__PURE__ */ __toESM(require_react());
var catalog_default = {
	items: [
		"alpha",
		"beta",
		"gamma"
	],
	by: "a child process"
};
// \0virtual:data/strings/en
var en_default = {
	"group": "strings",
	"locale": "en",
	"entries": {
		"hello": "Hello",
		"bye": "Bye"
	}
};
// src/routes/notes.tsx?tsr-split=component
var import_jsx_runtime = require_jsx_runtime();
function Notes() {
	const [lazy, setLazy] = (0, import_react.useState)("");
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)(Panel, {
		title: "Notes",
		children: [/* @__PURE__ */ (0, import_jsx_runtime.jsxs)("ul", {
			className: "app1ghz6dp app106a9eq",
			children: [
				catalog_default.items.map((item) => /* @__PURE__ */ (0, import_jsx_runtime.jsx)("li", { children: item }, item)),
				/* @__PURE__ */ (0, import_jsx_runtime.jsx)("li", { children: en_default.entries.hello }),
				/* @__PURE__ */ (0, import_jsx_runtime.jsxs)("li", { children: [
					"serve-only: ",
					typeof __SERVE_ONLY__,
					" / ",
					"unset",
					" / ",
					"build"
				] })
			]
		}), /* @__PURE__ */ (0, import_jsx_runtime.jsx)("button", {
			type: "button",
			onClick: () => import("./lazy-HASH.js").then((m) => setLazy(m.lazyBadge)),
			children: lazy || "load"
		})]
	});
}
export { Notes as component };

//# sourceMappingURL=notes-HASH.js.map