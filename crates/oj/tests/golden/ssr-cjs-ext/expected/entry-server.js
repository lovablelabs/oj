Object.defineProperty(exports, Symbol.toStringTag, { value: "Module" });
// src/entry-server.js
async function render() {
	const { page } = await Promise.resolve().then(() => require("./assets/page-HASH.js"));
	return page();
}
exports.render = render;
