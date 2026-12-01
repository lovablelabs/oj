declare const __BUILD_TAG__: string;
declare const __SERVE_ONLY__: string | undefined;
declare module "virtual:data/*" {
  const data: { group: string; locale: string; entries: Record<string, string> };
  export default data;
}
declare module "*.mdx" {
  import type { ComponentType } from "react";
  export const frontmatter: { side: string; words: number };
  const Component: ComponentType;
  export default Component;
}
declare module "*.svg" {
  import type { ComponentType, SVGProps } from "react";
  const Component: ComponentType<SVGProps<SVGSVGElement>>;
  export default Component;
}
