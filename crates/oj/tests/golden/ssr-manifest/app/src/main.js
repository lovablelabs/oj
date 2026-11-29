import "./a.css";

document.querySelector("#app").textContent = "main";
import("./lazy.js").then((m) => m.lazy());
