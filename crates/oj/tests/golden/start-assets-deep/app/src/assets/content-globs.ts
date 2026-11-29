// Every glob form a content-driven app reaches for.
import type { ComponentType } from "react";

type Page = { default: ComponentType; frontmatter?: { title: string; order: number } };

// An array of patterns: braces over two extensions and a negation, both
// reaching a sibling directory.
export const pages = import.meta.glob<Page>(["../content/**/*.{md,mdx}", "!../content/**/draft-*"]);

// A lazy glob over a directory that does not exist: an empty object.
export const generated = import.meta.glob("./generated/missing/*.json");

// The files as text: the top-level ones lazily, the nested ones eagerly.
export const sources = import.meta.glob("../content/*.{md,mdx}", { query: "?raw", import: "default" });
export const sourceTexts = import.meta.glob("../content/guide/*.mdx", {
  query: "?raw",
  import: "default",
  eager: true,
});

// A named export of each MDX file, eagerly.
export const frontmatters = import.meta.glob<Page["frontmatter"]>("../content/**/*.mdx", {
  eager: true,
  import: "frontmatter",
});

// A lazy glob over the MDX files alone.
export const mdxPages = import.meta.glob<Page>("../content/**/*.mdx");
