export function shout(s: string): string {
  return `${s.toUpperCase()}!`;
}

export function truncate(s: string, max: number): string {
  return s.length > max ? `${s.slice(0, max - 1)}…` : s;
}
