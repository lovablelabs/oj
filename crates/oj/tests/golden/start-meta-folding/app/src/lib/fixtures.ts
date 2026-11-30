// A glob of raw text fixtures that only development reads: gated by
// `import.meta.env.DEV`, so the production client must hold neither the
// glob's import map nor a chunk per file.
export async function fixture(name: string): Promise<string | undefined> {
  if (import.meta.env.DEV) {
    const fixtures = import.meta.glob("./fixtures/*.txt", { query: "?raw", import: "default" });
    const load = fixtures[`./fixtures/${name}.txt`];
    return load ? ((await load()) as string) : undefined;
  }
  return undefined;
}
