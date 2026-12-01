import "./main.css";

const config = globalThis.__config ?? { theme: { name: "light" } };
const name = config.theme?.name ?? "none";
const app = document.querySelector("#app");
app.textContent = name;

app.addEventListener("click", async () => {
  const { lazy } = await import("./lazy.js");
  app.textContent = lazy();
});
