import { pages, lazy } from "virtual:pages";
import versioned from "./versioned.js?v=2";
import fragment from "./fragment.js#part";

console.log(pages, Object.keys(lazy), versioned, fragment);
