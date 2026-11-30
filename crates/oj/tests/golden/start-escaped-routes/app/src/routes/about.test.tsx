// A test beside the route files: `routeFileIgnorePattern: "\\.test\\."` keeps
// it out of the route tree, where it would otherwise be the route `/about/test`.
import { Route } from "./pricing[.]legacy";

export function pricingRouteId(): string {
  return Route.id;
}
