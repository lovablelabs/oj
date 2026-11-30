import { createFileRoute } from "@tanstack/react-router";

import { renderTable } from "@app/lib/table";

// The second lazy route sharing `lib/table` with /reports: the shared chunk
// sits in both routes' preload lists.
export const Route = createFileRoute("/docs")({
  component: Docs,
});

function Docs() {
  return (
    <pre>
      {renderTable([
        ["install", 1],
        ["configure", 2],
      ])}
    </pre>
  );
}
