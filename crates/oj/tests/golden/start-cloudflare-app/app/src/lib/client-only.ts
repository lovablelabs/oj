// Reads the browser's globals: a module the Worker must never bundle.
export function viewport(): string {
  return `${window.innerWidth}x${window.innerHeight} ${document.title}`;
}
