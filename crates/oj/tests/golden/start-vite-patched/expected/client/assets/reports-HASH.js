import { n as require_react, r as __toESM, t as require_jsx_runtime } from "./index-HASH.js";
import { t as renderTable } from "./table-HASH.js";
// src/components/report-table.css
var import_react = /* @__PURE__ */ __toESM(require_react());
// src/components/report-table.tsx
var import_jsx_runtime = require_jsx_runtime();
function ReportTable({ rows }) {
	return /* @__PURE__ */ (0, import_jsx_runtime.jsx)("pre", {
		className: "report-table",
		children: renderTable(rows)
	});
}
// src/routes/reports.tsx?tsr-split=component
function Reports() {
	const [total, setTotal] = (0, import_react.useState)(0);
	(0, import_react.useEffect)(() => {
		const worker = new Worker(new URL(
			/* @vite-ignore */
			"/assets/sum-HASH.js",
			"" + import.meta.url
		), { type: "module" });
		worker.onmessage = (e) => setTotal(e.data);
		worker.postMessage([
			3,
			4,
			5
		]);
		return () => worker.terminate();
	}, []);
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("section", { children: [/* @__PURE__ */ (0, import_jsx_runtime.jsx)(ReportTable, { rows: [
		["q1", 3],
		["q2", 4],
		["q3", 5]
	] }), /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("p", { children: ["total ", total] })] });
}
export { Reports as component };
