import "./style.css";
import logoUrl from "./logo.svg";

document.querySelector("#logo").src = logoUrl;
console.log(import.meta.env.BASE_URL, new URL("./logo.svg", import.meta.url).href);
