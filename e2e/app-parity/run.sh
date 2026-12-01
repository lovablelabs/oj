#!/usr/bin/env bash
# App parity: one checkout of an app built under its own Vite and under oj, the two dists compared file
# for file by the app's own parity script. A golden models one mechanism of a large app's build; this runs
# the build itself, with the app's config, plugins and dependency tree as they are on its main branch, so
# a change to oj that the goldens do not model fails here before a release, not after a pin bump.
#
# Environment:
#   APP_ROOT   the app's checkout (its package-manager workspace root), installed
#   APP_DIR    the app's directory under APP_ROOT with its vite.config.* (default: web)
#   OJ         the oj binary held to Vite (default: target/release/oj of this checkout)
#   CHECK      the app's parity script, relative to APP_ROOT (default: web/scripts/check-dist-parity.mjs),
#              run as `node CHECK --vite <dist> --oj <dist>`; its exit status is this script's
#   BUILD_ENV  the environment of both builds, one KEY=VALUE per line (default: a CI production client
#              build with prerender off and fixed build stamps, so the two dists can agree)
#   OUT        where the dists, logs and report go (default: APP_ROOT/.app-parity)
#
# OJ_BINARY is exported to both builds: an app whose StyleX compiler runs `oj stylex serve` compiles with
# the same pass under Vite and under oj, as its Bazel targets stage it. `pnpm` is on PATH through corepack
# for a plugin that spawns it (a docs generator, a catalog compile).
set -euo pipefail

here=$(cd "$(dirname "$0")/../.." && pwd)
APP_ROOT=${APP_ROOT:?the app's checkout}
APP_DIR=${APP_DIR:-web}
OJ=${OJ:-$here/target/release/oj}
CHECK=${CHECK:-web/scripts/check-dist-parity.mjs}
OUT=${OUT:-$APP_ROOT/.app-parity}
default_env=
[ -x "$OJ" ] || { echo "app-parity: no oj binary at $OJ (cargo build --release --bin oj)" >&2; exit 2; }
[ -f "$APP_ROOT/$APP_DIR/package.json" ] || { echo "app-parity: no app at $APP_ROOT/$APP_DIR" >&2; exit 2; }
[ -f "$APP_ROOT/$CHECK" ] || { echo "app-parity: no parity script at $APP_ROOT/$CHECK" >&2; exit 2; }

mkdir -p "$OUT/bin"
printf '#!/usr/bin/env bash\nexec corepack pnpm "$@"\n' >"$OUT/bin/pnpm"
chmod +x "$OUT/bin/pnpm"
export PATH="$OUT/bin:$PATH"
export OJ_BINARY="$OJ"
while IFS= read -r line; do
  [ -n "$line" ] && export "$line"
done <<<"$BUILD_ENV"

cd "$APP_ROOT/$APP_DIR"
rm -rf dist "$OUT/dist-vite" "$OUT/dist-oj"

build() {
  local side=$1
  shift
  local started=$SECONDS
  echo "app-parity: $side build…"
  if "$@" >"$OUT/$side.log" 2>&1; then
    echo "app-parity: $side build took $((SECONDS - started))s"
  else
    echo "app-parity: $side build failed (exit $?); its log:" >&2
    tail -n 60 "$OUT/$side.log" >&2
    exit 1
  fi
  mv dist "$OUT/dist-$side"
}

build vite node node_modules/vite/bin/vite.js build
build oj "$OJ" build

echo "app-parity: comparing…"
cd "$APP_ROOT"
set +e
node "$CHECK" --vite "$OUT/dist-vite" --oj "$OUT/dist-oj" | tee "$OUT/report.txt"
status=${PIPESTATUS[0]}
set -e
echo "$status" >"$OUT/status"
exit "$status"
CI=true\nNODE_ENV=production\nSKIP_PRERENDER=1\nVITE_BUILD_TIME=1767225600000\nVITE_GIT_COMMIT_SHA=0000000000000000000000000000000000000000'
BUILD_ENV=${BUILD_ENV:-$default_env}

[ -x "$OJ" ] || { echo "app-parity: no oj binary at $OJ (cargo build --release --bin oj)" >&2; exit 2; }
[ -f "$APP_ROOT/$APP_DIR/package.json" ] || { echo "app-parity: no app at $APP_ROOT/$APP_DIR" >&2; exit 2; }
[ -f "$APP_ROOT/$CHECK" ] || { echo "app-parity: no parity script at $APP_ROOT/$CHECK" >&2; exit 2; }

mkdir -p "$OUT/bin"
printf '#!/usr/bin/env bash\nexec corepack pnpm "$@"\n' >"$OUT/bin/pnpm"
chmod +x "$OUT/bin/pnpm"
export PATH="$OUT/bin:$PATH"
export OJ_BINARY="$OJ"
while IFS= read -r line; do
  [ -n "$line" ] && export "$line"
done <<<"$BUILD_ENV"

cd "$APP_ROOT/$APP_DIR"
rm -rf dist "$OUT/dist-vite" "$OUT/dist-oj"

build() {
  local side=$1
  shift
  local started=$SECONDS
  echo "app-parity: $side build…"
  if "$@" >"$OUT/$side.log" 2>&1; then
    echo "app-parity: $side build took $((SECONDS - started))s"
  else
    echo "app-parity: $side build failed (exit $?); its log:" >&2
    tail -n 60 "$OUT/$side.log" >&2
    exit 1
  fi
  mv dist "$OUT/dist-$side"
}

build vite node node_modules/vite/bin/vite.js build
build oj "$OJ" build

echo "app-parity: comparing…"
cd "$APP_ROOT"
set +e
node "$CHECK" --vite "$OUT/dist-vite" --oj "$OUT/dist-oj" | tee "$OUT/report.txt"
status=${PIPESTATUS[0]}
set -e
echo "$status" >"$OUT/status"
exit "$status"
