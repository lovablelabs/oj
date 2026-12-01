// A module that touches the window as it loads: the server build replaces it
// with a stub (the config's ssr-only transform), the client keeps it.
export const viewportWidth = window.innerWidth;

export function chartWidth(columns: number): number {
  return Math.floor(viewportWidth / columns);
}
