// Vite's `?init` and `?url` module types, and the `#hl` subpath import.
/// <reference types="vite/client" />

declare module "#hl" {
  export const variant: "workerd" | "inline";
  export function add(a: number, b: number): number;
}
