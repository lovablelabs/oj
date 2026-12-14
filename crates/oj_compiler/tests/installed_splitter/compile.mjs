// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim
//
// Runs the installed @tanstack/router-plugin's code splitter over a list of
// jobs, as its three Vite plugins run it (`router-code-splitter-plugin`):
// the route's own `codeSplitGroupings` ahead of the configured groupings,
// the shared bindings computed once and handed to the three compiles, the
// split module ids decoded as the virtual plugin decodes them, the refresh
// compiler plugins when the compile adds HMR. `route_split`'s parity test
// (`the_splitter_matches_the_installed_package`) feeds it and compares.
//
// stdin: a JSON array of jobs
//   { code, id, routeId, groupings, deleteNodes, addHmr, production }
// stdout: a JSON array, one entry per job
//   { reference, shared, virtual: { [ident]: code }, sharedBindings, error }
// `reference` is null when the package leaves the module alone; `shared` is
// null when nothing is shared; `error` carries the message of a compile that
// threw, with the other fields absent.

import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const modules = path.resolve(here, "../../../../e2e/fixtures/start-config-package/node_modules");
const plugin = (file) => import(pathToFileURL(path.join(modules, "@tanstack/router-plugin/dist/esm/core", file)).href);
const utils = (file) => import(pathToFileURL(path.join(modules, "@tanstack/router-utils/dist/esm", file)).href);

const compilers = await plugin("code-splitter/compilers.js");
const { getFrameworkHmrCompilerPlugins } = await plugin("code-splitter/plugins/framework-plugins.js");
const { splitGroupingsSchema } = await plugin("config.js");
const { defaultCodeSplitGroupings, splitRouteIdentNodes, tsrShared, tsrSplit } = await plugin("constants.js");
const { createIdentifier, decodeIdentifier } = await utils("path-ids.js");

const TARGET = "react";
const HMR_STYLE = "vite";

// Only the compiles' own `console.warn` (the exported-component warning)
// reaches stderr otherwise; stdout holds the JSON alone.
console.warn = () => {};
console.info = () => {};

function compileJob(job) {
  // The exported-component warning is written into the code unless
  // NODE_ENV is production (the compile reads it as it runs).
  process.env.NODE_ENV = job.production ? "production" : "development";

  const code = job.code;
  const id = job.id;
  const fromCode = compilers.detectCodeSplitGroupingsFromRoute({ code, filename: id });
  if (fromCode.groupings !== undefined) {
    const res = splitGroupingsSchema.safeParse(fromCode.groupings);
    if (!res.success) {
      const message = res.error.issues.map((e) => e.message).join(". ");
      throw new Error(`The groupings for the route "${id}" are invalid.\n${message}`);
    }
  }
  const groupings = fromCode.groupings ?? job.groupings ?? defaultCodeSplitGroupings;

  const sharedBindings = compilers.computeSharedBindings({ code, filename: id, codeSplitGroupings: groupings });
  const shared = sharedBindings.size > 0 ? sharedBindings : undefined;

  const compilerPlugins = job.addHmr
    ? (getFrameworkHmrCompilerPlugins({ targetFramework: TARGET, hmrStyle: HMR_STYLE }) ?? [])
    : [];
  const virtualPlugins = compilerPlugins.filter((p) => p.onVirtualRouteSplitNode);

  const reference = compilers.compileCodeSplitReferenceRoute({
    code,
    codeSplitGroupings: groupings,
    targetFramework: TARGET,
    filename: id,
    id,
    deleteNodes: job.deleteNodes && job.deleteNodes.length > 0 ? new Set(job.deleteNodes) : undefined,
    addHmr: job.addHmr,
    hmrStyle: HMR_STYLE,
    hmrRouteId: job.routeId ?? undefined,
    sharedBindings: shared,
    compilerPlugins,
  });

  const virtual = {};
  for (const group of groupings) {
    const ident = createIdentifier(group);
    const params = new URLSearchParams();
    params.append(tsrSplit, ident);
    const virtualId = `${id}?${params.toString()}`;
    const splitValue = new URLSearchParams(virtualId.split("?").slice(1).join("?")).get(tsrSplit);
    const targets = [...new Set(decodeIdentifier(splitValue))].filter((p) => splitRouteIdentNodes.includes(p));
    virtual[ident] = compilers.compileCodeSplitVirtualRoute({
      code,
      filename: virtualId,
      splitTargets: targets,
      sharedBindings: shared,
      compilerPlugins: virtualPlugins,
    }).code;
  }

  const sharedCode = shared
    ? compilers.compileCodeSplitSharedRoute({ code, sharedBindings: shared, filename: `${id}?${tsrShared}=1` }).code
    : null;

  return {
    reference: reference ? reference.code : null,
    shared: sharedCode,
    virtual,
    sharedBindings: [...sharedBindings],
  };
}

let input = "";
for await (const chunk of process.stdin) input += chunk;
const jobs = JSON.parse(input);
const out = jobs.map((job) => {
  try {
    return compileJob(job);
  } catch (e) {
    return { error: e instanceof Error ? e.message : String(e) };
  }
});
process.stdout.write(JSON.stringify(out));
