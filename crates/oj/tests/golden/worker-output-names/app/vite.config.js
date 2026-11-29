// Vite's worker plugin spreads `worker.rolldownOptions.output` into the
// worker bundle's generate call: the worker is written under its own
// pattern instead of `assets/[name]-[hash].js`.
export default {
  worker: {
    format: "es",
    rolldownOptions: { output: { entryFileNames: "w/[name].js", chunkFileNames: "w/chunks/[name]-[hash].js" } },
  },
};
