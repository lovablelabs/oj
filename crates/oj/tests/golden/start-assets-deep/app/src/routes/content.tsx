import { createFileRoute } from "@tanstack/react-router";
import { useEffect, useState, type ComponentType } from "react";

import { frontmatters, generated, mdxPages, pages, sources, sourceTexts } from "@app/assets/content-globs";

export const Route = createFileRoute("/content")({
  component: Content,
});

function Content() {
  const [Page, setPage] = useState<ComponentType | null>(null);
  const [source, setSource] = useState("");
  useEffect(() => {
    const first = Object.keys(pages).sort()[0];
    pages[first]().then((m) => setPage(() => m.default));
    const mdx = Object.keys(sources).sort()[0];
    sources[mdx]().then((text) => setSource(String(text)));
  }, []);
  return (
    <section>
      <ul>
        {Object.entries(frontmatters)
          .sort(([, a], [, b]) => (a?.order ?? 0) - (b?.order ?? 0))
          .map(([file, fm]) => (
            <li key={file}>{fm?.title}</li>
          ))}
      </ul>
      <p>
        {Object.keys(pages).length} pages, {Object.keys(mdxPages).length} mdx, {Object.keys(generated).length}{" "}
        generated, {Object.keys(sourceTexts).length} texts
      </p>
      {Page ? <Page /> : null}
      <pre>{source}</pre>
    </section>
  );
}
