import { createFileRoute } from "@tanstack/react-router";

import { track } from "@app/lib/tracking";

// A route whose name URL filters block: its chunk, in the browser and in the
// Worker, is renamed by the app's plugin.
export const Route = createFileRoute("/tracking")({
  component: Tracking,
});

function Tracking() {
  return <p>{track("view")}</p>;
}
