import * as stylex from "@stylexjs/stylex";
import type { ReactNode } from "react";

import { breakpoints } from "./consts.stylex";

// A layout primitive with a dynamic style (the gap is a prop, set as an
// inline variable the class reads) and a query from a constant.
const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: {
      default: "column",
      [breakpoints["--bp-lg"]]: "row",
    },
    alignItems: "stretch",
  },
  gap: (gap: number) => ({
    gap: `${gap}px`,
  }),
});

export function Stack({ gap = 16, children }: { gap?: number; children: ReactNode }) {
  return <div {...stylex.props(styles.stack, styles.gap(gap))}>{children}</div>;
}
