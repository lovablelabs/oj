#!/usr/bin/env bash
# Run the TanStack parity tests against the latest published release.
#
# The parity tests compare oj's ports of TanStack Start's dev-time pieces (the
# route code splitter, the route tree generator, the Start plugin stand-in, the
# static config readers and their version gates) with the packages the pinned
# fixtures install, so a release that changes behaviour is only noticed when a
# fixture is bumped. This script installs the newest release into a copy of
# e2e/fixtures/start-app and hands it to those tests through
# OJ_TANSTACK_CANARY_FIXTURE, which makes each of them check that install
# beside the pinned ones and print one `canary:` line with its verdict. A test
# whose port does not admit the installed version declines it on that line; a
# parity difference fails the test. .github/workflows/tanstack-canary.yml runs
# this weekly.
#
#   e2e/scripts/tanstack-canary.sh [dir]
#
# `dir` is where the copy is installed (empty or absent; a mktemp directory
# without it); the fixtures under e2e/fixtures are never written. Set
# OJ_TANSTACK_CANARY_VERSION to a dist-tag or a version of @tanstack/react-start
# (`latest` by default) to reproduce a run; @tanstack/react-router follows the
# version react-start depends on, so the tree holds one copy of each router
# package. vite and @vitejs/plugin-react install at latest. The `canary:` lines
# are summarized at the end, and into $GITHUB_STEP_SUMMARY when set. Exits
# non-zero iff a test command failed.
set -euo pipefail

cd "$(dirname "$0")/../.."
repo=$PWD
fixture=$repo/e2e/fixtures/start-app
version=${OJ_TANSTACK_CANARY_VERSION:-latest}

if [ $# -gt 0 ]; then
  dir=$1
  mkdir -p "$dir"
  dir=$(cd "$dir" && pwd -P)
  if [ -n "$(ls -A "$dir")" ]; then
    echo "tanstack-canary: $dir is not empty" >&2
    exit 2
  fi
else
  dir=$(mktemp -d)
fi
case $dir in
  "$repo"/e2e/fixtures/*)
    echo "tanstack-canary: $dir is inside e2e/fixtures; the fixtures are pinned installs" >&2
    exit 2
    ;;
esac

echo "tanstack-canary: copying e2e/fixtures/start-app to $dir"
tar -C "$fixture" --exclude=./node_modules -cf - . | tar -C "$dir" -xf -
# The fixture pins rolldown for its golden builds; the latest vite brings the
# rolldown it was released with. The lockfile stays, so everything else in the
# tree is what the fixture resolved.
node -e '
  const fs = require("fs");
  const [file] = process.argv.slice(1);
  const pkg = JSON.parse(fs.readFileSync(file, "utf8"));
  delete pkg.overrides;
  fs.writeFileSync(file, JSON.stringify(pkg, null, 2) + "\n");
' "$dir/package.json"

install() {
  npm install --prefix "$dir" --no-audit --no-fund --legacy-peer-deps "$@"
}
echo "tanstack-canary: installing @tanstack/react-start@$version, vite@latest, @vitejs/plugin-react@latest"
install "@tanstack/react-start@$version" vite@latest @vitejs/plugin-react@latest
# react-start depends on an exact react-router; the root copy must be that one
# or npm nests a second router under react-start.
router=$(node -p '
  JSON.parse(require("fs").readFileSync(process.argv[1], "utf8")).dependencies["@tanstack/react-router"]
' "$dir/node_modules/@tanstack/react-start/package.json")
echo "tanstack-canary: installing @tanstack/react-router@$router (what react-start depends on)"
install "@tanstack/react-router@$router"

# Every installed copy of the packages the ports stand in for, nested ones
# included: a second copy of a router package is itself worth knowing.
# shellcheck disable=SC2016 # the `${}` are the script's template literals
versions=$(node -e '
  const fs = require("fs");
  const path = require("path");
  const [root] = process.argv.slice(1);
  const wanted = new Set([
    "@tanstack/react-start", "@tanstack/react-router", "@tanstack/router-plugin",
    "@tanstack/router-generator", "@tanstack/start-plugin-core", "@tanstack/router-core",
    "vite", "@vitejs/plugin-react",
  ]);
  const found = [];
  const walk = (modules) => {
    if (!fs.existsSync(modules)) return;
    for (const entry of fs.readdirSync(modules)) {
      if (entry.startsWith(".")) continue;
      const dirs = entry.startsWith("@")
        ? fs.readdirSync(path.join(modules, entry)).map((e) => path.join(modules, entry, e))
        : [path.join(modules, entry)];
      for (const dir of dirs) {
        const manifest = path.join(dir, "package.json");
        if (!fs.existsSync(manifest)) continue;
        const pkg = JSON.parse(fs.readFileSync(manifest, "utf8"));
        if (wanted.has(pkg.name)) found.push([pkg.name, pkg.version, path.relative(root, dir)]);
        walk(path.join(dir, "node_modules"));
      }
    }
  };
  walk(path.join(root, "node_modules"));
  found.sort((a, b) => a[2].split("/").length - b[2].split("/").length || a[0].localeCompare(b[0]));
  for (const [name, version, where] of found) {
    const nested = where.split("node_modules/").length > 2 ? `  (${where})` : "";
    console.log(`${name} ${version}${nested}`);
  }
' "$dir")
echo "tanstack-canary: installed"
while IFS= read -r line; do echo "  $line"; done <<<"$versions"

export OJ_TANSTACK_CANARY_FIXTURE=$dir
log=$(mktemp)
trap 'rm -f "$log"' EXIT
failed=0
# One package set on every cargo run: a `-p` set of its own resolves features
# differently and rebuilds what the previous run built (see ci.yml). The
# splitter's test is a unit test, filtered by name; the other four are test
# targets. --nocapture, so the `canary:` lines reach the log.
run() {
  echo "tanstack-canary: cargo test $*"
  if ! cargo test -p oj_compiler -p oj -p oj_js --no-fail-fast "$@" 2>&1 | tee -a "$log"; then
    failed=1
  fi
}
run --lib -- the_splitter_matches_the_installed_package --nocapture
run --test start_route_tree_installed_parity --test start_static_config_parity \
  --test stand_ins --test route_tree_gate -- --nocapture

canary=$(grep -E '^[[:space:]]*canary:' "$log" | sed -E 's/^[[:space:]]+//' || true)
{
  echo "## TanStack canary"
  echo
  echo "@tanstack/react-start@$version installed at $dir:"
  echo
  echo '```'
  echo "$versions"
  echo '```'
  echo
  if [ -n "$canary" ]; then
    echo '```'
    echo "$canary"
    echo '```'
  else
    echo "No \`canary:\` line: the parity tests did not read OJ_TANSTACK_CANARY_FIXTURE, so only the pinned fixtures were checked."
  fi
  echo
  if [ "$failed" -eq 0 ]; then
    echo "Every test passed."
  else
    echo "A cargo test run failed; its output above names the test and the difference."
  fi
} | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"

exit "$failed"
