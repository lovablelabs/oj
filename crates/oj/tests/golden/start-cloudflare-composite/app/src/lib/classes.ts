import { clsx } from "clsx";

// A dependency the build stubs out (the config's pre resolveId answers its
// bare specifier with a virtual module), so both bundles carry the stub.
export function classes(...names: Array<string | false | undefined>): string {
  return clsx(names);
}
