export function price(): number {
  return import.meta.env.PROD ? 42 : 1;
}
