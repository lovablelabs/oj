import { shout } from "../lib/format";

// The script embedding sites load: a nested build bundles it with the app's
// own helper, and the client bundle names it by its hash.
export function mount(root: HTMLElement, label: string): void {
  const card = document.createElement("div");
  card.className = "card";
  card.textContent = shout(label);
  root.appendChild(card);
}

const host = document.currentScript?.getAttribute("data-host");
if (host) mount(document.body, host);
