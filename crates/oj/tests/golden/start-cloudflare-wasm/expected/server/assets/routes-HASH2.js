import { n as Route, r as Link } from "./router-HASH.js";
import { t as add } from "./consumer-HASH.js";
import { t as require_jsx_runtime } from "./jsx-runtime-HASH.js";
// src/routes/index.tsx?tsr-split=component
var import_jsx_runtime = require_jsx_runtime();
function Index() {
	const data = Route.useLoaderData();
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("main", { children: [
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)("h1", { children: "golden start" }),
		/* @__PURE__ */ (0, import_jsx_runtime.jsxs)("p", { children: [
			"loader: ",
			data.sum,
			" from ",
			data.variant
		] }),
		/* @__PURE__ */ (0, import_jsx_runtime.jsxs)("p", { children: ["render: ", add(20, 22)] }),
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)(Link, {
			to: "/about",
			children: "about"
		})
	] });
}
export { Index as component };

//# sourceMappingURL=routes-HASH2.js.map