import "./markdown.css";

export function renderMarkdown(source: string): string {
  return source
    .split(/\n{2,}/)
    .map((block) => {
      const heading = /^(#{1,3})\s+(.*)$/.exec(block);
      if (heading) return `<h${heading[1].length}>${heading[2]}</h${heading[1].length}>`;
      return `<p>${block.replace(/\*(.+?)\*/g, "<em>$1</em>")}</p>`;
    })
    .join("\n");
}
