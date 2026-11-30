import tailwindcss from "@tailwindcss/postcss";

// A postcss plugin of the app's own after Tailwind's: every `@media
// (prefers-reduced-motion: reduce)` block gains an `animation: none`
// fallback for the rules in it, as an app tuning its motion for
// accessibility writes one.
const addReducedMotionFallback = {
  postcssPlugin: "add-reduced-motion-fallback",
  OnceExit(root, { decl }) {
    root.walkAtRules("media", (atRule) => {
      if (!atRule.params.includes("prefers-reduced-motion")) return;
      atRule.walkRules((rule) => {
        if (!rule.some((node) => node.type === "decl" && node.prop === "animation")) {
          rule.prepend(decl({ prop: "animation", value: "none" }));
        }
      });
    });
  },
};

export default {
  plugins: [tailwindcss, addReducedMotionFallback],
};
