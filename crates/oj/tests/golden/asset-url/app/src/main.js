const fileUrl = new URL("./big.txt", import.meta.url).href;
console.log(fileUrl);

const direct = new Worker(new URL("./direct.js", import.meta.url), { type: "module" });
direct.postMessage(3);

// A template URL with a substitution: Vite's eager `?url` glob lookup.
const shape = location.hash.slice(1) || "dot";
const icon = new URL(`./icons/${shape}.svg`, import.meta.url).href;
// A public file, a file that is not there (left to the browser) and a
// data URL, which Vite leaves alone.
const robots = new URL("/robots.txt", import.meta.url).href;
const missing = new URL("./missing.txt", import.meta.url).href;
const data = new URL("data:text/plain,hi", import.meta.url).href;
console.log(icon, robots, missing, data);

// `?url` stays on the built URL (Vite keeps the query), as any other param.
const withUrl = new URL("./big.txt?url", import.meta.url).href;
const withUrlAndMore = new URL("./big.txt?url&x=1", import.meta.url).href;
console.log(withUrl, withUrlAndMore);
