import { createFileRoute } from "@tanstack/react-router";
import { lazy, Suspense, useState } from "react";

import { Button } from "@app/ui/button";
import { Card } from "@app/ui/card";
import { shout } from "@app/lib/format";
import { renderMarkdown } from "@app/lib/markdown";

const EditorBody = lazy(() => import("@app/editor/body"));

export const Route = createFileRoute("/docs")({
  component: Docs,
});

function Docs() {
  const [editing, setEditing] = useState(false);
  return (
    <Card title={shout("docs")}>
      <article dangerouslySetInnerHTML={{ __html: renderMarkdown("# Guide\n\nSome *text*.") }} />
      <Button label="edit" onClick={() => setEditing(true)} />
      {editing ? (
        <Suspense fallback={<p>loading editor</p>}>
          <EditorBody initial="# Guide" />
        </Suspense>
      ) : null}
    </Card>
  );
}
