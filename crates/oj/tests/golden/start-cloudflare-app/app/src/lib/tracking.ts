// A module whose name URL filters block; the app's plugin renames its chunk.
export function track(event: string): string {
  return `tracked:${event}`;
}
