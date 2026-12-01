import debug from "debug";
import { isbot } from "isbot";

import { chartWidth } from "./browser-only/chart";

// `debug` resolves to its browser build in both environments (a regex alias
// to a file inside the package); `isbot` and the browser-only module are
// stubbed in the server build and real in the client's.
const log = debug("app");

export function logClient(): void {
  log("bot=%s width=%d", isbot(navigator.userAgent), chartWidth(3));
}
