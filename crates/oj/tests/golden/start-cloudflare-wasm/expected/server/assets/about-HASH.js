import { a as __toESM, n as require_react, t as require_jsx_runtime } from "./jsx-runtime-HASH.js";
import wasm from "./mul-HASH.wasm";
// src/wasm/mul.wasm?init
var import_react = /* @__PURE__ */ __toESM(require_react());
function mul_default$1(opts = {}) {
	return WebAssembly.instantiate(wasm, opts);
}
// src/wasm/mul.wasm?url
var mul_default = "/assets/mul-HASH.wasm";
// src/routes/about.tsx?tsr-split=component
var import_jsx_runtime = require_jsx_runtime();
function About() {
	const [product, setProduct] = (0, import_react.useState)(null);
	(0, import_react.useEffect)(() => {
		mul_default$1().then((instance) => {
			const mul = instance.exports.mul;
			setProduct(mul(6, 7));
		});
	}, []);
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("section", { children: [
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)("h1", { children: "about" }),
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)("p", { children: product ?? "…" }),
		/* @__PURE__ */ (0, import_jsx_runtime.jsx)("a", {
			href: mul_default,
			children: "mul.wasm"
		})
	] });
}
export { About as component };

//# sourceMappingURL=about-HASH.js.map