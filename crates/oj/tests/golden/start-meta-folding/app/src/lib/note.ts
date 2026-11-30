// Assets reached by URL from a plain module (not a worker): the build
// rewrites a small one to a data URL and a larger one to the emitted
// asset's path.
export const noteUrl = new URL("./note.txt", import.meta.url).href;
export const guideUrl = new URL("./guide.txt", import.meta.url).href;
