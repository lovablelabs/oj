import * as stylex from "@stylexjs/stylex";
import { createFileRoute } from "@tanstack/react-router";

import { greet, shout, whisper } from "@app/lib/greet.functions";
import { Button } from "@ui/Button";
import { colors } from "@ui/tokens.stylex";

export const Route = createFileRoute("/about")({
  loader: async () => ({
    greeting: await greet({ data: "reader" }),
    shouted: await shout({ data: "about" }),
    whispered: await whisper({ data: "About" }),
  }),
  component: About,
});

// A route's own keyframes and a dynamic style on the app side, over the
// library's named tokens (a hashed one read here would take the app's
// prefix and read nothing: the sheet checker in the config would tell).
const spin = stylex.keyframes({
  from: { transform: "rotate(0deg)" },
  to: { transform: "rotate(360deg)" },
});

const styles = stylex.create({
  about: {
    display: "grid",
    gap: 12,
    maxWidth: 480,
  },
  badge: {
    display: "inline-block",
    paddingBlock: 2,
    paddingInline: 8,
    borderRadius: 999,
    backgroundColor: colors["--ui-accent"],
    color: colors["--ui-accent-fg"],
    fontSize: 12,
  },
  spinner: {
    width: 20,
    height: 20,
    borderRadius: "50%",
    borderWidth: 2,
    borderStyle: "solid",
    borderColor: "#d8d8de",
    borderTopColor: colors["--ui-accent"],
    animationName: spin,
    animationDuration: "800ms",
    animationIterationCount: "infinite",
    animationTimingFunction: "linear",
  },
  shifted: (offset: number) => ({
    transform: `translateX(${offset}px)`,
  }),
});

function About() {
  const words = Route.useLoaderData();
  return (
    <section {...stylex.props(styles.about)}>
      <span {...stylex.props(styles.badge)}>{words.greeting}</span>
      <p>
        {words.shouted} {words.whispered}
      </p>
      <div {...stylex.props(styles.spinner, styles.shifted(8))} aria-hidden />
      <Button quiet>Back</Button>
    </section>
  );
}
