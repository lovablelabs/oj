// The client environment's own build options win over the top level's
// (Vite resolves each environment's `build` over `build`): its `target`
// keeps the syntax `es2018` would lower, its `cssTarget` keeps the nesting
// `chrome61` would flatten, its `cssMinify: false` leaves the sheets as
// written, and its `cssCodeSplit: false` gathers them into one `style.css`.
export default {
  build: {
    minify: false,
    target: "es2018",
    cssTarget: "chrome61",
    cssMinify: true,
    cssCodeSplit: true,
  },
  environments: {
    client: {
      build: {
        target: "esnext",
        cssTarget: "chrome120",
        cssMinify: false,
        cssCodeSplit: false,
      },
    },
  },
};
