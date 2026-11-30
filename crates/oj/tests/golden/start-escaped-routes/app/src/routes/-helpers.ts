// A helper under the routes directory: the `-` prefix keeps it out of the
// route tree.
export function formatPrice(cents: number): string {
  return `$${(cents / 100).toFixed(2)}`;
}
