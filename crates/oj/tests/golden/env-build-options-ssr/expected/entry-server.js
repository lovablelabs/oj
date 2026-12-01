// src/entry-server.js
function render(config) {
	return `<div class="card">${config?.theme?.name ?? "none"}</div>`;
}
export { render };
