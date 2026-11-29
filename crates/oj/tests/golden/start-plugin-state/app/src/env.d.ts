/// <reference types="vite/client" />

declare module "virtual:env-name" {
  export const envName: string;
}

declare module "virtual:preload-manifest" {
  const preloads: string[];
  export default preloads;
}

declare module "*.note" {
  const text: string;
  export default text;
}

declare function __mark(label: string): string;
declare const __MODE_TAG__: string;
