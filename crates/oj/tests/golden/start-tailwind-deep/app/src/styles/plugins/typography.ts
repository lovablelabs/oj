// A Tailwind plugin of the app's own, as a TypeScript file `@plugin`
// loads: a component class and a utility with a value.
import plugin from "tailwindcss/plugin";

type Rules = Record<string, Record<string, string>>;

const components: Rules = {
  ".prose-tight": {
    "line-height": "1.25",
    "letter-spacing": "-0.01em",
    "max-width": "60ch",
  },
};

export default plugin(({ addComponents, matchUtilities }) => {
  addComponents(components);
  matchUtilities(
    { measure: (value: string) => ({ "max-width": `${value}ch` }) },
    { values: { narrow: "45", wide: "75" } },
  );
});
