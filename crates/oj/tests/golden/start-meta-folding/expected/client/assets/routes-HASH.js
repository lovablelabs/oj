import { n as __toESM } from "./rolldown-runtime-HASH.js";
import { a as Link, f as require_jsx_runtime, h as require_react } from "./preload-helper-HASH.js";
import { t as Route } from "./index-HASH.js";
// src/lib/fixtures.ts
var import_react = /* @__PURE__ */ __toESM(require_react());
async function fixture(name) {}
// src/lib/flag.ts
var flag = typeof import.meta !== "undefined" && "on";
var missing = "unset";
function flagged() {
	return (typeof import.meta !== "undefined" && "on") === "on";
}
// src/lib/note.ts
var noteUrl = new URL("data:text/plain;base64,YSBub3RlCg==", "" + import.meta.url).href;
var guideUrl = new URL("/assets/guide-HASH.txt", "" + import.meta.url).href;
// src/routes/index.tsx?tsr-split=component
var import_jsx_runtime = require_jsx_runtime();
function Index() {
	const data = Route.useLoaderData();
	const [sample, setSample] = (0, import_react.useState)("");
	(0, import_react.useEffect)(() => {
		(/* @__PURE__ */ fixture("alpha")).then((text) => setSample(text ?? "no fixtures"));
	}, []);
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("main", { children: [
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)("pre", { children: JSON.stringify(data.meta) }),
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)("p", { children: data.request }),
		/* @__PURE__ */ (0, import_jsx_runtime.jsxs)("p", { children: [
			String(flag),
			" ",
			missing,
			" ",
			flagged() ? "flagged" : "plain"
		] }),
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)("a", {
			href: noteUrl,
			children: "note"
		}),
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)("a", {
			href: guideUrl,
			children: "guide"
		}),
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)("p", { children: sample }),
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)(Link, {
			to: "/about",
			children: "about"
		})
	] });
}
export { Index as component };
