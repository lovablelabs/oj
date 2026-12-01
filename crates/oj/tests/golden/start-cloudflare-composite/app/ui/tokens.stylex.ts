import * as stylex from "@stylexjs/stylex";

// The library's design tokens. The two compilers (the library's, prefixed
// `ui`, and the app's, prefixed `x`) each hash an imported variable's name
// with their own prefix, so a token the app reads or themes is named
// outright (a `--` key keeps its name on both sides); a token only the
// library reads takes the hashed name.
export const colors = stylex.defineVars({
  "--ui-bg": "#ffffff",
  "--ui-fg": "#1b1b1f",
  "--ui-accent": "#0a7d5a",
  "--ui-accent-fg": "#ffffff",
});

export const shape = stylex.defineVars({
  radius: "8px",
  radiusLarge: "16px",
  border: "1px solid #d8d8de",
});
