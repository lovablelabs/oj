import { n as props, t as Button } from "./Button-HASH.js";
import { n as Route } from "./router-HASH.js";
import { t as require_jsx_runtime } from "./jsx-runtime-HASH.js";
// src/routes/about.tsx?tsr-split=component
var import_jsx_runtime = require_jsx_runtime();
var _temp = {
	k3aq6I: "appsqj5wx",
	"$$css": true
};
var styles = {
	spinner: {
		kzqmXN: "appw4jnvo",
		kZKoxP: "app1qx5ct2",
		kaIpWk: "app16rqkct",
		kMzoRj: "appdh2fpr",
		ksu8eU: "app1y0btm7",
		kVAM5u: "appifadyq",
		kLZC3w: "app12n7xn3",
		kKVMdj: "app1m4fdqn",
		k44tkh: "appemfg65",
		ko0y90: "appa4qsjk",
		kyAemX: "app1esw782",
		$$css: true
	},
	shifted: (offset) => [_temp, { "--x-transform": `translateX(${offset}px)` != null ? `translateX(${offset}px)` : void 0 }]
};
function About() {
	const words = Route.useLoaderData();
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("section", {
		className: "apprvj5dj app1v2ro7d app17fpy1y",
		children: [
			/* @__PURE__ */ (0, import_jsx_runtime.jsx)("span", {
				className: "app1rg5ohu appj8oexa appdqyycr app1e6avla appj6r5nx app13looj7 appfifm61",
				children: words.greeting
			}),
			/* @__PURE__ */ (0, import_jsx_runtime.jsxs)("p", { children: [
				words.shouted,
				" ",
				words.whispered
			] }),
			/* @__PURE__ */ (0, import_jsx_runtime.jsx)("div", {
				...props(styles.spinner, styles.shifted(8)),
				"aria-hidden": true
			}),
			/* @__PURE__ */ (0, import_jsx_runtime.jsx)(Button, {
				quiet: true,
				children: "Back"
			})
		]
	});
}
export { About as component };

//# sourceMappingURL=about-HASH.js.map