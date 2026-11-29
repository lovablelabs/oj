import { createElement } from "react";
import { tool } from "@scope/util";

export function render() {
  return createElement("div", null, tool("x"));
}

export const version = "1.0.0";
export default render;
