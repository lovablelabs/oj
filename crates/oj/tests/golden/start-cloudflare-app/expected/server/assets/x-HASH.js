import { t as require_jsx_runtime } from "./jsx-runtime-HASH.js";
// src/lib/tracking.ts
function track(event) {
	return `tracked:${event}`;
}
// src/routes/tracking.tsx?tsr-split=component
var import_jsx_runtime = require_jsx_runtime();
function Tracking() {
	return /* @__PURE__ */ (0, import_jsx_runtime.jsx)("p", { children: track("view") });
}
export { Tracking as component };
