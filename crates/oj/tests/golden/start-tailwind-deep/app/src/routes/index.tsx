import { createFileRoute, Link } from "@tanstack/react-router";

import { Card } from "@app/components/Card";

export const Route = createFileRoute("/")({
  component: Index,
});

function Index() {
  return (
    <main className="@container flex flex-col gap-4 p-4 font-display">
      <section className="panel">
        <h1 className="panel-title">tailwind, deeper</h1>
        <p className="prose-tight measure-narrow @md:text-lg">
          A paragraph the plugin's component class and functional utility shape.
        </p>
      </section>
      <Card title="a card">
        <span className="ui-chip">chip</span>
        <small className="vendor-note">note</small>
        <span className="checked-icon" aria-hidden />
      </Card>
      <Link className="hocus:underline hocus:text-accent dark:text-accent" to="/about">
        about
      </Link>
    </main>
  );
}
