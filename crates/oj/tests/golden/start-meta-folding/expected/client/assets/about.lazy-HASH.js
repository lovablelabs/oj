import { n as __toESM } from "./rolldown-runtime-HASH.js";
import { f as require_jsx_runtime, h as require_react, r as createLazyFileRoute, t as __vitePreload } from "./preload-helper-HASH.js";
// src/lib/heavy-loader.ts
var import_react = /* @__PURE__ */ __toESM(require_react(), 1);
var loadHeavy = () => __vitePreload(() => import("./heavy-HASH.js"), []);
// src/routes/about.lazy.tsx
var import_jsx_runtime = require_jsx_runtime();
var Route = createLazyFileRoute("/about")({ component: About });
function About() {
	const { title } = Route.useLoaderData();
	const [extra, setExtra] = (0, import_react.useState)("");
	(0, import_react.useEffect)(() => {
		loadHeavy?.().then((m) => setExtra(m.heavy()));
	}, []);
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("section", { children: [/* @__PURE__ */ (0, import_jsx_runtime.jsx)("h1", { children: title }), /* @__PURE__ */ (0, import_jsx_runtime.jsx)("p", { children: extra })] });
}
export { Route };
