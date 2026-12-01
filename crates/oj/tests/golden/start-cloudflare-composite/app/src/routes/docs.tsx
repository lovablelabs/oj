import { createFileRoute } from "@tanstack/react-router";

import Intro, { frontmatter } from "@app/content/intro.mdx";
import Spark from "@app/icons/spark.svg";
import sparkRaw from "@app/icons/spark.svg?raw";
import sparkUrl from "@app/icons/spark.svg?url";
import inlineCss from "@app/prose-inline.css?inline";

// MDX whose compiled module differs per environment (a pre transform of the
// config's appends each side's frontmatter), an SVG as a component, as a URL
// and as text, and a `?inline` sheet with an `@import` the PostCSS chain
// inlines ahead of the config's plugin.
export const Route = createFileRoute("/docs")({
  component: Docs,
});

function Docs() {
  return (
    <section className="prose">
      <style dangerouslySetInnerHTML={{ __html: inlineCss }} />
      <h2>
        <Spark /> docs
      </h2>
      <Intro />
      <p className="prose-inline">
        <small>{frontmatter.side}</small> <img src={sparkUrl} alt="" width={16} height={16} /> {sparkRaw.length} bytes
      </p>
    </section>
  );
}
