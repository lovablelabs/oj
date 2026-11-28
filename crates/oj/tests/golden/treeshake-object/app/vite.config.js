export default {
  build: {
    minify: true,
    rolldownOptions: {
      treeshake: { moduleSideEffects: false },
      output: { minify: { mangle: false }, comments: { legal: true } },
    },
  },
};
