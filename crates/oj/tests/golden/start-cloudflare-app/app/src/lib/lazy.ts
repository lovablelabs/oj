import { viewport } from "./client-only";

export function describe(): string {
  return `viewport ${viewport()}`;
}
