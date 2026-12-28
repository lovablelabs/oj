// A filesystem boundary for emitted Node servers. URL parsing alone is not
// enough: Windows also treats backslashes as separators.
import staticPath from "node:path";

function staticFilePath(root, candidate) {
  if (candidate.includes("\\") || candidate.includes("\0")) return null;
  const resolvedRoot = staticPath.resolve(root);
  const file = staticPath.resolve(resolvedRoot, candidate);
  const rel = staticPath.relative(resolvedRoot, file);
  if (!rel || rel === ".." || rel.startsWith(".." + staticPath.sep) || staticPath.isAbsolute(rel)) return null;
  return file;
}
