import { createFileRoute } from "@tanstack/react-router";
import { useEffect, useState } from "react";

import { spawnSummer } from "@app/lib/spawn";
import "../tools.css";

export const Route = createFileRoute("/tools")({
  component: Tools,
});

function Tools() {
  const [sum, setSum] = useState(0);
  useEffect(() => spawnSummer([1, 2, 3], setSum), []);
  return <p className="tools">{sum}</p>;
}
