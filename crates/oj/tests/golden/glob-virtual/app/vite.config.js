const virtual = {
  name: "app:virtual-pages",
  resolveId(id) {
    if (id === "virtual:pages") return "\0virtual:pages";
  },
  load(id) {
    if (id === "\0virtual:pages") {
      return 'export const pages = import.meta.glob("/src/pages/*.js", { eager: true, import: "default" });\nexport const lazy = import.meta.glob("/src/pages/*.js");\n';
    }
  },
};
export default { base: "/app/", plugins: [virtual] };
