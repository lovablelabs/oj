import type { Box, Shape } from "./index";

export function rectBox(s: Extract<Shape, { kind: "rect" }>): Box {
  return { x: s.x, y: s.y, w: s.w, h: s.h };
}
