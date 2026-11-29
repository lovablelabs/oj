import { nextId } from "@app/lib/ids";

export class History<T> {
  readonly id = nextId("history");
  private readonly past: T[] = [];

  push(state: T): void {
    this.past.push(state);
    if (this.past.length > 50) this.past.shift();
  }

  undo(): T | undefined {
    return this.past.pop();
  }
}
