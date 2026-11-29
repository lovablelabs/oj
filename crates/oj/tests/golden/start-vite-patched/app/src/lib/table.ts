export function renderTable(rows: [string, number][]): string {
  const width = Math.max(...rows.map(([label]) => label.length));
  return rows.map(([label, n]) => `${label.padEnd(width)} | ${n}`).join("\n");
}
