import "./global.css";
import big from "./big.png";
import dot from "./dot.svg";
import note from "./note.txt?url";
import pub from "/pub.png";
import sheetUrl from "./sheet.css?url";
import inlined from "./inline.css?inline";

const metaBig = new URL("./big.png", import.meta.url).href;
const worker = new Worker(new URL("./worker.js", import.meta.url), { type: "module" });
worker.postMessage("hi");

const app = document.querySelector("#app");
app.textContent = [big, dot, note, pub, sheetUrl, inlined, metaBig].join("\n");

app.addEventListener("click", async () => {
  const [{ extra }, { other }] = await Promise.all([import("./extra.js"), import("./other.js")]);
  app.textContent = extra() + other();
});
