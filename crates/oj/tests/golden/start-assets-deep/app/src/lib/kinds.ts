// A namespace holding an enum, as a generated types module declares them.
export namespace Kinds {
  export enum Mode {
    A = "a",
    B = "b",
  }
  export function label(mode: Mode): string {
    return `mode ${mode}`;
  }
}
