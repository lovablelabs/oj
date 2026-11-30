import { report, loadPlugin } from "#vendor/consumer/index.js";
import ConditionsWorker from "./worker?worker";

const out = document.createElement("pre");
out.textContent = JSON.stringify(report(), null, 2);
document.body.appendChild(out);

loadPlugin().then((plugin) => {
  out.textContent += `\n${plugin.name}: ${plugin.render("lazy")}`;
});

const worker = new ConditionsWorker();
worker.onmessage = (event: MessageEvent<string>) => {
  out.textContent += `\nworker: ${event.data}`;
};
worker.postMessage("go");
