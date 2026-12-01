import * as stylex from "@stylexjs/stylex";
import type { ReactNode } from "react";

import "@app/lib/accent";
import { colors, shape } from "./tokens.stylex";

// A bordered section whose title carries the shared accent sheet's class.
const styles = stylex.create({
  panel: {
    display: "grid",
    gap: 8,
    padding: 12,
    border: shape.border,
    borderRadius: shape.radius,
    color: colors["--ui-fg"],
  },
  title: {
    margin: 0,
    fontSize: 16,
  },
});

export function Panel({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section {...stylex.props(styles.panel)}>
      <h2 {...stylex.props(styles.title)} className="accent">
        {title}
      </h2>
      {children}
    </section>
  );
}
