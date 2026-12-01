// The ssr environment's own build options over the top level's: its
// `target` keeps the syntax `es2018` would lower, its `cssMinify: false`
// writes the emitted sheet as written (the top level's `cssMinify: true`
// would minify it), and its `emptyOutDir` and `cssTarget` are its own too.
export default {
  build: {
    ssr: "src/entry-server.js",
    minify: false,
    target: "es2018",
    cssMinify: true,
    cssTarget: "chrome61",
  },
  environments: {
    ssr: {
      build: {
        emitAssets: true,
        target: "esnext",
        cssMinify: false,
        cssTarget: "chrome120",
        emptyOutDir: true,
      },
    },
  },
};
