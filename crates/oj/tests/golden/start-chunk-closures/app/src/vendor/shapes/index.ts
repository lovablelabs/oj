// A second vendored library: geometry helpers whose group the chunk policy
// names with a minimum size they never reach, so they fall through to the
// closure group the app plugin computes.
import { circleBox } from "./circle";
import { rectBox } from "./rect";

export type Shape =
  | { kind: "rect"; x: number; y: number; w: number; h: number }
  | { kind: "circle"; x: number; y: number; r: number };

export interface Box {
  x: number;
  y: number;
  w: number;
  h: number;
}

export function bounds(shapes: Shape[]): Box {
  const boxes = shapes.map((s) => (s.kind === "rect" ? rectBox(s) : circleBox(s)));
  const x = Math.min(...boxes.map((b) => b.x));
  const y = Math.min(...boxes.map((b) => b.y));
  const right = Math.max(...boxes.map((b) => b.x + b.w));
  const bottom = Math.max(...boxes.map((b) => b.y + b.h));
  return { x, y, w: right - x, h: bottom - y };
}
