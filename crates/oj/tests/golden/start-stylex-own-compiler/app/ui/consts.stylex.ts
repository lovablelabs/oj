import * as stylex from "@stylexjs/stylex";

// Media queries as constants: inlined where they are read, so a rule's
// at-rule priority follows the query. The breakpoints are read across the
// library/app boundary and are named outright; `motion` is the library's.
export const breakpoints = stylex.defineConsts({
  "--bp-md": "@media (min-width: 768px)",
  "--bp-lg": "@media (min-width: 1024px)",
});

export const motion = stylex.defineConsts({
  reduce: "@media (prefers-reduced-motion: reduce)",
});
