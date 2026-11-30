import { n as props, t as Button } from "./Button-HASH.js";
import { n as Route } from "./router-HASH.js";
import { l as require_jsx_runtime } from "./__23tanstack-start-server-fn-resolver-HASH.js";
// src/routes/about.tsx?tsr-split=component
var import_jsx_runtime = require_jsx_runtime();
var _temp = {
	k3aq6I: "xsqj5wx",
	"$$css": true
};
var styles = {
	spinner: {
		kzqmXN: "xw4jnvo",
		kZKoxP: "x1qx5ct2",
		kaIpWk: "x16rqkct",
		kMzoRj: "xdh2fpr",
		ksu8eU: "x1y0btm7",
		kVAM5u: "xifadyq",
		kLZC3w: "x12n7xn3",
		kKVMdj: "x1aerksh",
		k44tkh: "xemfg65",
		ko0y90: "xa4qsjk",
		kyAemX: "x1esw782",
		$$css: true
	},
	shifted: (offset) => [_temp, { "--x-transform": `translateX(${offset}px)` != null ? `translateX(${offset}px)` : void 0 }]
};
function About() {
	const words = Route.useLoaderData();
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("section", {
		className: "xrvj5dj x1v2ro7d x17fpy1y",
		children: [
			/* @__PURE__ */ (0, import_jsx_runtime.jsx)("span", {
				className: "x1rg5ohu xj8oexa xdqyycr x1e6avla xj6r5nx x13looj7 xfifm61",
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