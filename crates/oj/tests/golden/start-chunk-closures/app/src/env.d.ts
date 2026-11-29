/// <reference types="vite/client" />

declare module "virtual:data/*" {
  const data: { group: string; locale: string; entries: Record<string, string> };
  export default data;
}
