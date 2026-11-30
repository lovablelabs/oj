import * as stylex from "@stylexjs/stylex";
import { createFileRoute } from "@tanstack/react-router";

import { Panel } from "@ui/Panel";

export const Route = createFileRoute("/notes")({
  component: Notes,
});

const styles = stylex.create({
  list: {
    margin: 0,
    paddingInlineStart: 20,
  },
});

function Notes() {
  return (
    <Panel title="Notes">
      <ul {...stylex.props(styles.list)}>
        <li>A route of its own, so the shared accent sheet's chunk is reached from three routes.</li>
        <li>It renders the library's Panel and nothing the other routes render.</li>
      </ul>
    </Panel>
  );
}
