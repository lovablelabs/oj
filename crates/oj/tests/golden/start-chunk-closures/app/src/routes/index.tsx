import { createFileRoute, Link } from "@tanstack/react-router";

import { Button } from "@app/ui/button";
import { Card } from "@app/ui/card";
import { shout } from "@app/lib/format";

export const Route = createFileRoute("/")({
  component: Index,
});

function Index() {
  return (
    <Card title={shout("home")}>
      <nav>
        <Link to="/docs">docs</Link>
        <Link to="/settings">settings</Link>
        <Link to="/locale/$lang" params={{ lang: "fr" }}>
          fr
        </Link>
      </nav>
      <Button label="start" />
    </Card>
  );
}
