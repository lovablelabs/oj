import * as stylex from "@stylexjs/stylex";
import type { ReactNode } from "react";

import "@app/lib/accent";
import { breakpoints } from "./consts.stylex";
import { colors, shape } from "./tokens.stylex";

// Pseudo-classes, a media query from a constant, variants merged in
// application order, and a style the caller passes in.
const styles = stylex.create({
  base: {
    appearance: "none",
    borderStyle: "none",
    borderRadius: shape.radius,
    paddingBlock: 8,
    paddingInline: {
      default: 12,
      [breakpoints["--bp-md"]]: 16,
    },
    fontSize: 14,
    fontWeight: 600,
    lineHeight: 1.25,
    cursor: "pointer",
    backgroundColor: {
      default: colors["--ui-accent"],
      ":hover": "#09674b",
      ":active": "#07523c",
    },
    color: colors["--ui-accent-fg"],
    outlineStyle: {
      default: "none",
      ":focus-visible": "solid",
    },
    outlineOffset: 2,
    transitionProperty: "background-color, transform",
    transitionDuration: "120ms",
  },
  quiet: {
    backgroundColor: {
      default: "transparent",
      ":hover": "#eef7f3",
    },
    color: colors["--ui-accent"],
  },
  block: {
    display: "block",
    width: "100%",
  },
});

export function Button({
  children,
  quiet = false,
  block = false,
  style,
}: {
  children: ReactNode;
  quiet?: boolean;
  block?: boolean;
  style?: stylex.StyleXStyles;
}) {
  return (
    <button type="button" {...stylex.props(styles.base, quiet && styles.quiet, block && styles.block, style)}>
      {children}
    </button>
  );
}
