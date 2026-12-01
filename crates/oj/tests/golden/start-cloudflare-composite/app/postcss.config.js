// A plugin of the app's own, with no Tailwind beside it: Vite runs the config on
// every sheet, so it rewrites the plain sheets, the `?inline` one and the Sass
// output alike. It splits a selector's last `:where(a, b)` into a selector per
// argument, at the same specificity, as a large app does so that Chromium files
// each rule under a tag.
const splitWhereList = {
  postcssPlugin: "split-where-list",
  Once(root) {
    root.walkRules((rule) => {
      const selectors = rule.selectors.flatMap((selector) => {
        const match = /^(.*\S)\s+:where\(([^()]+)\)$/.exec(selector);
        if (!match) return [selector];
        return match[2].split(",").map((arg) => `${match[1]} :where(${arg.trim()})`);
      });
      if (selectors.length !== rule.selectors.length) rule.selectors = selectors;
    });
  },
};

export default { plugins: [splitWhereList] };
