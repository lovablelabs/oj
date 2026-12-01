import "./server.css";

export function render(config) {
  const name = config?.theme?.name ?? "none";
  return `<div class="card">${name}</div>`;
}
