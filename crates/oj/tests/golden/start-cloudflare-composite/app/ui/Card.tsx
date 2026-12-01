import * as stylex from "@stylexjs/stylex";
import type { ReactNode } from "react";

import { motion } from "./consts.stylex";
import { colors, shape } from "./tokens.stylex";

// A card that marks itself as an ancestor (the default marker), so its
// actions show when it is hovered; an entrance animation from keyframes,
// turned off under a reduced-motion query read from a constant.
const enter = stylex.keyframes({
  from: { opacity: 0, transform: "translateY(4px)" },
  to: { opacity: 1, transform: "translateY(0)" },
});

const styles = stylex.create({
  card: {
    display: "grid",
    gap: 8,
    padding: 16,
    borderRadius: shape.radiusLarge,
    border: shape.border,
    backgroundColor: colors["--ui-bg"],
    color: colors["--ui-fg"],
    animationName: {
      default: enter,
      [motion.reduce]: "none",
    },
    animationDuration: "200ms",
    animationFillMode: "both",
  },
  title: {
    margin: 0,
    fontSize: 18,
    lineHeight: 1.2,
  },
  actions: {
    display: "flex",
    gap: 8,
    opacity: {
      default: 0,
      [stylex.when.ancestor(":hover")]: 1,
      [stylex.when.ancestor(":focus-within")]: 1,
    },
    transitionProperty: "opacity",
    transitionDuration: "150ms",
  },
});

export function Card({ title, actions, children }: { title: string; actions?: ReactNode; children: ReactNode }) {
  return (
    <article {...stylex.props(styles.card, stylex.defaultMarker())}>
      <h2 {...stylex.props(styles.title)}>{title}</h2>
      {children}
      {actions ? <div {...stylex.props(styles.actions)}>{actions}</div> : null}
    </article>
  );
}
