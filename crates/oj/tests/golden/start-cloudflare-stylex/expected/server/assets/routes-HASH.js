import { n as props, t as Button } from "./Button-HASH.js";
import { G as require_react } from "./__23tanstack-start-server-fn-resolver-HASH.js";
import { i as __toESM, t as require_jsx_runtime } from "./jsx-runtime-HASH.js";
import { t as Panel } from "./Panel-HASH.js";
import { r as Route } from "./router-HASH.js";
// src/theme.ts
var import_react = /* @__PURE__ */ __toESM(require_react());
var dark = {
	xc6govk: "x177r1r2 xc6govk",
	$$css: true
};
// ui/Card.tsx
var import_jsx_runtime = require_jsx_runtime();
function Card({ title, actions, children }) {
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("article", {
		className: "uirvj5dj ui167g77z ui1tamke2 ui1dik006 ui1s5dp2v ui11145dm ui197erah ui169lhfn ui4z2a25 ui5hsz1j ui1u6ievf ui-default-marker",
		children: [
			/* @__PURE__ */ (0, import_jsx_runtime.jsx)("h2", {
				className: "ui1ghz6dp uiosj86m ui1u7k74",
				children: title
			}),
			children,
			actions ? /* @__PURE__ */ (0, import_jsx_runtime.jsx)("div", {
				className: "ui78zum5 ui167g77z uig01cxk uiq4zswu ui18yqiep ui19991ni uix6bhzk",
				children: actions
			}) : null
		]
	});
}
// ui/Stack.tsx
var _temp = {
	kOIVth: "ui1pidvrl",
	khm7nJ: "",
	k1C7PZ: "",
	"$$css": true
};
var styles$1 = {
	stack: {
		k1xSpc: "ui78zum5",
		kXwgrk: "uidt5ytf uiws0r6l",
		kGNEyG: "ui1qjc9v5",
		$$css: true
	},
	gap: (gap) => [_temp, { "--x-gap": ((val) => typeof val === "number" ? val + "px" : val != null ? val : void 0)(`${gap}px`) }]
};
function Stack({ gap = 16, children }) {
	return /* @__PURE__ */ (0, import_jsx_runtime.jsx)("div", {
		...props(styles$1.stack, styles$1.gap(gap)),
		children
	});
}
// src/routes/index.tsx?tsr-split=component
var styles = {
	wide: {
		k7Eaqz: "x5w4yej",
		$$css: true
	},
	themed: {
		kmVPX3: "x1tamke2",
		kg3NbH: null,
		kuDDbn: null,
		kE3dHu: null,
		kP0aTx: null,
		kpe85a: null,
		k8WAf4: null,
		kLKAdn: null,
		kGO01o: null,
		kaIpWk: "x4pepcl",
		krdFHd: null,
		kfmiAY: null,
		kVL7Gh: null,
		kT0f0o: null,
		kIxVMA: null,
		ksF3WI: null,
		kqGeR4: null,
		kYm2EN: null,
		kWkggS: "x11145dm",
		kMwMTN: "x197erah",
		$$css: true
	}
};
function Index() {
	const counts = Route.useLoaderData();
	const [themed, setThemed] = (0, import_react.useState)(false);
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)(Stack, {
		gap: 24,
		children: [
			/* @__PURE__ */ (0, import_jsx_runtime.jsxs)("h1", {
				className: "x10im51j x1pvqxga x18ukyjo x197erah",
				children: [
					"Components (",
					counts.letters,
					" letters, ",
					counts.vowels,
					" vowels)"
				]
			}),
			/* @__PURE__ */ (0, import_jsx_runtime.jsxs)("div", {
				className: "xrvj5dj x1y6fwsi x1oks6lg xou54vl",
				children: [/* @__PURE__ */ (0, import_jsx_runtime.jsx)(Card, {
					title: "Plain",
					actions: /* @__PURE__ */ (0, import_jsx_runtime.jsx)(Button, {
						quiet: true,
						children: "Edit"
					}),
					children: /* @__PURE__ */ (0, import_jsx_runtime.jsx)("p", { children: "A card from the library." })
				}), /* @__PURE__ */ (0, import_jsx_runtime.jsx)("div", {
					...props(themed && dark, styles.themed),
					children: /* @__PURE__ */ (0, import_jsx_runtime.jsxs)(Card, {
						title: "Themed",
						actions: /* @__PURE__ */ (0, import_jsx_runtime.jsx)(Button, {
							style: styles.wide,
							children: "Save"
						}),
						children: [/* @__PURE__ */ (0, import_jsx_runtime.jsx)("p", { children: "The same card under the app's theme." }), /* @__PURE__ */ (0, import_jsx_runtime.jsx)(Button, {
							quiet: true,
							block: true,
							style: styles.wide,
							children: "Toggle"
						})]
					})
				})]
			}),
			/* @__PURE__ */ (0, import_jsx_runtime.jsx)(Button, {
				block: true,
				style: styles.wide,
				children: /* @__PURE__ */ (0, import_jsx_runtime.jsx)("span", {
					onClick: () => setThemed((t) => !t),
					children: themed ? "Light" : "Dark"
				})
			}),
			/* @__PURE__ */ (0, import_jsx_runtime.jsx)(Panel, {
				title: "Counts",
				children: /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("p", { children: [
					counts.letters,
					" letters, ",
					counts.vowels,
					" of them vowels."
				] })
			})
		]
	});
}
export { Index as component };

//# sourceMappingURL=routes-HASH.js.map