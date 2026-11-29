export default {
  build: {
    // A function: the large file is inlined, the small one emitted, any
    // other left to the default limit.
    assetsInlineLimit: (file) =>
      file.endsWith("big.png") ? true : file.endsWith("small.png") ? false : undefined,
  },
};
