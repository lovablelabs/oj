// src/lib/table.ts
function renderTable(rows) {
	const width = Math.max(...rows.map(([label]) => label.length));
	return rows.map(([label, n]) => `${label.padEnd(width)} | ${n}`).join("\n");
}
export { renderTable as t };
