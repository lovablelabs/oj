import { createFileRoute } from "@tanstack/react-router";
import { useState } from "react";

import { Button } from "@app/ui/button";
import { Toggle } from "@app/ui/toggle";
import { shout } from "@app/lib/format";
import { nextId, hashInWorker } from "@app/lib/ids";
import { readPrefs, writePrefs } from "@app/lib/prefs";

export const Route = createFileRoute("/settings")({
  component: Settings,
});

function Settings() {
  const [prefs, setPrefs] = useState(readPrefs());
  const [digest, setDigest] = useState("");
  return (
    <section id={nextId("settings")}>
      <h1>{shout("settings")}</h1>
      <Toggle label="dark" on={prefs.dark} onChange={(dark) => setPrefs(writePrefs({ ...prefs, dark }))} />
      <Toggle label="compact" on={prefs.compact} onChange={(compact) => setPrefs(writePrefs({ ...prefs, compact }))} />
      <Button label="hash" onClick={() => hashInWorker(JSON.stringify(prefs)).then(setDigest)} />
      <code>{digest}</code>
    </section>
  );
}
