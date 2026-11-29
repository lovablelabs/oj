import "./global.css";
import styles from "./card.module.css";

const app = document.querySelector("#app");
app.className = styles.card;
app.textContent = styles.cardTitle;

app.addEventListener("click", async () => {
  await import("./extra.js");
});

// A public file, a `?url` sheet and an `?inline` sheet naming a large
// file: under a relative base each URL resolves from the chunk at runtime.
import pub from "/pub.png";
import sheetUrl from "./sheet.css?url";
import inlined from "./inline.css?inline";
console.log(pub, sheetUrl, inlined);
