import * as stylex from "@stylexjs/stylex";
import { createFileRoute } from "@tanstack/react-router";
import { useState } from "react";

import { countLetters, countVowels } from "@app/lib/count.functions";
import { dark } from "@app/theme";
import { Button } from "@ui/Button";
import { Card } from "@ui/Card";
import { breakpoints } from "@ui/consts.stylex";
import { Panel } from "@ui/Panel";
import { Stack } from "@ui/Stack";
import { colors } from "@ui/tokens.stylex";

export const Route = createFileRoute("/")({
  loader: async () => ({
    letters: await countLetters({ data: "components" }),
    vowels: await countVowels({ data: "components" }),
  }),
  component: Index,
});

// App-side styles over the library's tokens and breakpoints: a grid that
// changes with a constant's query, a style passed into a library component,
// and the theme toggled onto a subtree.
const styles = stylex.create({
  grid: {
    display: "grid",
    gridTemplateColumns: {
      default: "1fr",
      [breakpoints["--bp-md"]]: "repeat(2, 1fr)",
    },
    gap: 16,
  },
  heading: {
    marginBlock: 0,
    fontSize: {
      default: 24,
      [breakpoints["--bp-lg"]]: 32,
    },
    color: colors["--ui-fg"],
  },
  wide: {
    minWidth: 160,
  },
  themed: {
    padding: 16,
    borderRadius: 12,
    backgroundColor: colors["--ui-bg"],
    color: colors["--ui-fg"],
  },
});

function Index() {
  const counts = Route.useLoaderData();
  const [themed, setThemed] = useState(false);
  return (
    <Stack gap={24}>
      <h1 {...stylex.props(styles.heading)}>
        Components ({counts.letters} letters, {counts.vowels} vowels)
      </h1>
      <div {...stylex.props(styles.grid)}>
        <Card title="Plain" actions={<Button quiet>Edit</Button>}>
          <p>A card from the library.</p>
        </Card>
        <div {...stylex.props(themed && dark, styles.themed)}>
          <Card title="Themed" actions={<Button style={styles.wide}>Save</Button>}>
            <p>The same card under the app's theme.</p>
            <Button quiet block style={styles.wide}>
              Toggle
            </Button>
          </Card>
        </div>
      </div>
      <Button block style={styles.wide}>
        <span onClick={() => setThemed((t) => !t)}>{themed ? "Light" : "Dark"}</span>
      </Button>
      <Panel title="Counts">
        <p>
          {counts.letters} letters, {counts.vowels} of them vowels.
        </p>
      </Panel>
    </Stack>
  );
}
