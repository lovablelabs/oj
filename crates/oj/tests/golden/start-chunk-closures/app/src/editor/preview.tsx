import type { Token } from "@app/vendor/parsing";

import { renderMarkdown } from "@app/lib/markdown";

export default function Preview({ tokens }: { tokens: Token[] }) {
  const text = tokens.map((t) => t.text).join("");
  return <div className="preview" dangerouslySetInnerHTML={{ __html: renderMarkdown(text) }} />;
}
