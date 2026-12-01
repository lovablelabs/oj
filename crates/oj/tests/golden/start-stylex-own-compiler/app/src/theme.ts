import * as stylex from "@stylexjs/stylex";

import { colors } from "@ui/tokens.stylex";

// The app's theme over the library's tokens: compiled on the app side, so
// it overrides the named tokens, which both compilers spell the same way.
export const dark = stylex.createTheme(colors, {
  "--ui-bg": "#15151a",
  "--ui-fg": "#ececf1",
  "--ui-accent": "#3fcf9b",
  "--ui-accent-fg": "#0b1f18",
});
