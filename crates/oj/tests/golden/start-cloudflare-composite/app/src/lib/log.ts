import debug from "debug";
import { z } from "zod";

import { chartWidth } from "./browser-only/chart";

// `debug` resolves to its browser build in both environments (a regex alias
// to a file inside the package); `zod` and the browser-only module are
// stubbed in the server build and real in the client's: the root route
// reaches this module on both sides and calls it in an effect alone.
const log = debug("app");
const width = z.number().int().positive();

export function logClient(): void {
  log("width=%d", width.parse(chartWidth(3)));
}
