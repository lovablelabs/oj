import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/about")({
  component: () => (
    <section className="ui-surface grid gap-3 p-4 supports-[text-wrap:balance]:text-balance motion-reduce:animate-none">
      <h1 className="font-display text-2xl tab-4">about</h1>
      <pre className="tab-4 whitespace-pre-wrap">{"\tindented by a tab"}</pre>
    </section>
  ),
});
