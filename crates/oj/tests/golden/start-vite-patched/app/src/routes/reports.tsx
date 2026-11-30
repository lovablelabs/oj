import { createFileRoute } from "@tanstack/react-router";
import { useEffect, useState } from "react";

import { ReportTable } from "../components/report-table";

// A lazy route whose chunk owns a stylesheet (through the component module)
// and shares `lib/table` with /docs: its preload list carries the sheet and
// the shared chunk, so the helper's CSS branch runs for it. The component
// also starts a module worker.
export const Route = createFileRoute("/reports")({
  component: Reports,
});

function Reports() {
  const [total, setTotal] = useState(0);
  useEffect(() => {
    const worker = new Worker(new URL("../workers/sum.ts", import.meta.url), { type: "module" });
    worker.onmessage = (e) => setTotal(e.data);
    worker.postMessage([3, 4, 5]);
    return () => worker.terminate();
  }, []);
  return (
    <section>
      <ReportTable
        rows={[
          ["q1", 3],
          ["q2", 4],
          ["q3", 5],
        ]}
      />
      <p>total {total}</p>
    </section>
  );
}
