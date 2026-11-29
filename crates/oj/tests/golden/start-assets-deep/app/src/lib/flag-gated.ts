// A lazy import behind a global flag the config defines per environment:
// false on the client (the import stays, a chunk), true on the server (the
// import is dead, no chunk).
declare global {
  var __FLAG__: boolean;
}

export async function loadWidget(): Promise<string> {
  if (!globalThis.__FLAG__) {
    const m = await import("./widget");
    return m.widget();
  }
  return "no widget on the server";
}
