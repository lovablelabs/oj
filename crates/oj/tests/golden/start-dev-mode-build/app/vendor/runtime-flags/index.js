// A dependency-like module reading process.env.NODE_ENV, as a UI library's
// development-only checks do: the build inlines the mode's NODE_ENV.
export const build = process.env.NODE_ENV === "production" ? "optimized" : "debug";

export function check(label) {
  if (process.env.NODE_ENV !== "production") {
    return `checked ${label}`;
  }
  return label;
}
