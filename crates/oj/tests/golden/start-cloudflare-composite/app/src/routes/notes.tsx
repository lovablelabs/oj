import * as stylex from "@stylexjs/stylex";
import { createFileRoute } from "@tanstack/react-router";
import { useState } from "react";

import catalog from "@app/generated/catalog.json";
import { Panel } from "@ui/Panel";
import strings from "virtual:data/strings/en";

export const Route = createFileRoute("/notes")({
  component: Notes,
});

const styles = stylex.create({
  list: {
    margin: 0,
    paddingInlineStart: 20,
  },
});

// A catalog a child process of the build wrote, a virtual data module a name
// function groups, a dependency reached lazily alone (the twin groups' second),
// and the values serve-only plugins would set and the build must not.
function Notes() {
  const [lazy, setLazy] = useState("");
  return (
    <Panel title="Notes">
      <ul {...stylex.props(styles.list)}>
        {catalog.items.map((item: string) => (
          <li key={item}>{item}</li>
        ))}
        <li>{strings.entries.hello}</li>
        <li>
          serve-only: {typeof __SERVE_ONLY__} / {import.meta.env.VITE_DEV_SERVER ?? "unset"} / {__BUILD_TAG__}
        </li>
      </ul>
      <button type="button" onClick={() => import("../../vendor/ui/lazy").then((m) => setLazy(m.lazyBadge))}>
        {lazy || "load"}
      </button>
    </Panel>
  );
}
