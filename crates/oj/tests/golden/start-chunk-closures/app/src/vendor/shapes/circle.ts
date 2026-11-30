import type { Box, Shape } from "./index";

export function circleBox(s: Extract<Shape, { kind: "circle" }>): Box {
  return { x: s.x - s.r, y: s.y - s.r, w: s.r * 2, h: s.r * 2 };
}
