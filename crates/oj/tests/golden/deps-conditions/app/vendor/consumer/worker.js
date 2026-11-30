import { target, flavor } from "cond-pkg";
import { env } from "cond-pkg/env";
import { flags } from "env-reader";

export function workerReport() {
  return { condition: target, flavor, env, nodeEnv: flags().nodeEnv };
}
