import { i as Link, r as Route } from "./router-HASH.js";
import { G as require_react } from "./__23tanstack-start-server-fn-resolver-HASH.js";
import { i as __toESM, t as require_jsx_runtime } from "./jsx-runtime-HASH.js";
// src/logo.svg?url
var import_react = /* @__PURE__ */ __toESM(require_react());
var logo_default = "data:image/svg+xml,%3csvg%20xmlns='http://www.w3.org/2000/svg'%20viewBox='0%200%2024%2024'%3e%3crect%20width='24'%20height='24'%20rx='4'/%3e%3c/svg%3e";
// src/routes/index.tsx?tsr-split=component
var import_jsx_runtime = require_jsx_runtime();
function Index() {
	const data = Route.useLoaderData();
	const [extra, setExtra] = (0, import_react.useState)("");
	(0, import_react.useEffect)(() => {}, []);
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("main", { children: [
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)("img", {
			src: logo_default,
			alt: "",
			width: 24,
			height: 24
		}),
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)("h1", { children: data.text }),
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)("p", { children: extra }),
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)(Link, {
			to: "/about",
			children: "about"
		}),
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)(Link, {
			to: "/tracking",
			children: "tracking"
		})
	] });
}
export { Index as component };
