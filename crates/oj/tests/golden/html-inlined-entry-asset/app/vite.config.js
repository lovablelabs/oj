export default {
  base: "./",
  build: {
    manifest: true,
    rollupOptions: { input: { main: "index.html", nested: "nested/index.html" } },
  },
};
