#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
# Compares `oj typecheck` timings on pinned excalidraw and twenty-front fixtures.
#
#   bench/typecheck-ab.sh <dir> <runs> <before oj> <after oj>
#
# Needs git, python3, pnpm, yarn via corepack, Node 26 for twenty's install,
# and GNU time on PATH.
set -euo pipefail
unset LD_PRELOAD GLIBC_TUNABLES
while IFS= read -r v; do
  case $v in
    [Mm][Ii][Mm][Aa][Ll][Ll][Oo][Cc]_*|MALLOC_*|TSRS_*|RAYON_*) unset "$v" ;;
  esac
done < <(compgen -e)
if [[ $# != 4 || ! $2 =~ ^[1-9][0-9]*$ ]]; then
  echo "Usage: $0 <dir> <runs> <before oj> <after oj>" >&2
  exit 2
fi
DIR=$1 RUNS=$2
before=$(realpath -- "$3")
after=$(realpath -- "$4")
[[ -f $before && -x $before ]] || { echo "not an executable: $3" >&2; exit 1; }
[[ -f $after && -x $after ]] || { echo "not an executable: $4" >&2; exit 1; }
if [[ $before -ef $after ]]; then
  echo "before and after resolve to the same executable: $before" >&2
  exit 1
fi

time_bin=$(type -P time || true)
if [[ -z $time_bin ]] || ! time_version=$(LC_ALL=C "$time_bin" --version 2>&1) ||
  [[ ! $time_version =~ GNU[[:space:]]+[Tt]ime ]]; then
  echo 'GNU time is required on PATH.' >&2
  exit 1
fi
time_bin=$(realpath -- "$time_bin")

EXCALIDRAW=0d0121807d4ba7ec50b87f70f2cfcb9dc8817a91
TWENTY=5ca0751e7d050cf6a0a4723fbae5f844ad339f72

fetch() {
  local name=$1 url=$2 commit=$3
  local changes
  if [ ! -d "$DIR/$name" ]; then
    git init -q "$DIR/$name"
    git -C "$DIR/$name" fetch -q --depth 1 "$url" "$commit"
    git -C "$DIR/$name" checkout -q FETCH_HEAD
  fi
  [ "$(git -C "$DIR/$name" rev-parse HEAD)" = "$commit" ] || { echo "$DIR/$name is not at $commit" >&2; exit 1; }
  changes=$(git -C "$DIR/$name" status --porcelain --untracked-files=all)
  if [[ -n $changes ]]; then
    echo "$DIR/$name has local changes; use a fresh <dir>" >&2
    exit 1
  fi
}

setup() {
  local app=$1
  shift
  local log=$DIR/$app-setup.log
  if ! (cd "$DIR/$app" && "$@") >"$log" 2>&1; then
    echo "$app setup failed. See $log" >&2
    exit 1
  fi
}

setup_twenty() {
  yarn install --immutable &&
    yarn nx run-many -t build -p twenty-shared twenty-ui twenty-sdk twenty-client-sdk twenty-front-component-renderer
}

mkdir -p -- "$DIR"
DIR=$(realpath -- "$DIR")
fetch excalidraw https://github.com/excalidraw/excalidraw.git "$EXCALIDRAW"
setup excalidraw pnpm install --frozen-lockfile --ignore-scripts
fetch twenty https://github.com/twentyhq/twenty.git "$TWENTY"
setup twenty setup_twenty

bench_config=
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"; [[ -z $bench_config ]] || rm -f "$DIR/excalidraw/$bench_config"' EXIT
tmp=$(realpath -- "$tmp")

# excalidraw's tsconfig.json relies on baseUrl, which TypeScript 7 removed.
bench_config=$(python3 - "$DIR/excalidraw" <<'PY'
import json, sys, tempfile
from pathlib import Path

root = Path(sys.argv[1])
with (root / "tsconfig.json").open() as config:
    cfg = json.load(config)
cfg["compilerOptions"].pop("baseUrl", None)
cfg["compilerOptions"]["paths"] = {"*": ["./*"]}
with tempfile.NamedTemporaryFile("w", dir=root, prefix="tsconfig.bench.", suffix=".json", delete=False) as out:
    json.dump(cfg, out, indent=2)
print(Path(out.name).name)
PY
)

fail_run() { # <output> <saved output> <message>
  cp "$1" "$2"
  printf '%s (%s)\n' "$3" "$2" >&2
  exit 1
}

run() {
  local app=$1 cwd=$2 label=$3 bin=$4 iteration=$5
  local stem=$app.$label.$iteration
  local out=$tmp/$stem.out timing=$tmp/$stem.time saved_out=$DIR/$stem.out
  local code=0 wall rss user sys
  (cd "$cwd" && "$time_bin" -f '%e %M %U %S' -o "$timing" "$bin" "${typecheck_args[@]}") >"$out" 2>&1 || code=$?
  if [[ $code != 0 && $code != 1 ]]; then
    fail_run "$out" "$saved_out" "$app $label run $iteration: exit $code"
  fi
  if [[ $label == before && $iteration == warm ]]; then
    if grep -qF 'error TS2307' "$out"; then
      fail_run "$out" "$saved_out" "$app $label run $iteration: fixture setup is incomplete (error TS2307)"
    fi
    cp "$out" "$tmp/$app.base"
    printf '%s\n' "$code" >"$tmp/$app.base.code"
  elif [[ $code != "$(cat "$tmp/$app.base.code")" ]] || ! cmp -s "$out" "$tmp/$app.base"; then
    fail_run "$out" "$saved_out" "$app $label run $iteration: exit $code or output differs from before's warm run"
  fi
  if ! read -r wall rss user sys < <(tail -n 1 "$timing"); then
    fail_run "$out" "$saved_out" "$app $label run $iteration: missing GNU time measurements"
  fi
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$app" "$label" "$iteration" "$wall" "$((rss / 1024))" "$code" "$user" "$sys" "$(wc -l <"$out")"
}
bench() {
  local app=$1 cwd=$2 tsconfig=$3 min_files=$4
  local label bin out saved_out code files check before_files i
  local -a typecheck_args=(typecheck --noEmit --pretty false -p "$tsconfig")
  for label in before after; do
    bin=$before
    if [[ $label == after ]]; then
      bin=$after
    fi
    out=$tmp/$app.$label.preflight.out saved_out=$DIR/$app.$label.preflight.out
    code=0
    (cd "$cwd" && "$bin" "${typecheck_args[@]}" --extendedDiagnostics) >"$out" 2>&1 || code=$?
    if (( code != 0 && code != 1 )); then
      fail_run "$out" "$saved_out" "$app $label: preflight exited with code $code"
    fi
    read -r files check < <(awk '
      /^Files: +[0-9]+$/ { files = $2 }
      /^Check time: +[0-9]+\.[0-9][0-9][0-9]s$/ { check = $3 }
      END { print files + 0, (check ? check : "missing") }
    ' "$out")
    if [[ $label == before ]]; then
      before_files=$files
    elif [[ $files != "$before_files" ]]; then
      fail_run "$out" "$saved_out" "$app: preflight Files counts differ (before $before_files, after $files)"
    fi
    if (( files < min_files )) || [[ $check == missing || $check == 0.000s ]]; then
      fail_run "$out" "$saved_out" "$app $label: preflight checked $files files (check time $check), expected at least $min_files files and a nonzero check time"
    fi
  done
  run "$app" "$cwd" before "$before" warm >/dev/null
  run "$app" "$cwd" after "$after" warm >/dev/null
  for i in $(seq 1 "$RUNS"); do
    run "$app" "$cwd" before "$before" "$i"
    run "$app" "$cwd" after "$after" "$i"
  done
}

thp=/sys/kernel/mm/transparent_hugepage
thp_enabled=n/a thp_defrag=n/a normal_free=n/a
if [[ $(uname -s) == Linux ]]; then
  if [[ -r $thp/enabled ]]; then
    thp_enabled=$(cat "$thp/enabled")
  fi
  if [[ -r $thp/defrag ]]; then
    thp_defrag=$(cat "$thp/defrag")
  fi
  if [[ -r /proc/buddyinfo ]]; then
    normal_free=$(awk '$4 == "Normal" { blocks += $14 + $15 } END { print blocks + 0 }' /proc/buddyinfo)
  fi
fi
printf '# THP enabled: %s\n# THP defrag: %s\n# Normal free blocks (orders 9 and 10): %s\n' "$thp_enabled" "$thp_defrag" "$normal_free"

{
  printf 'app\tarm\trun\twall_s\tmax_rss_mib\texit\tuser_s\tsys_s\toutput_lines\n'
  bench excalidraw "$DIR/excalidraw" "$bench_config" 1000
  bench twenty "$DIR/twenty/packages/twenty-front" tsconfig.json 10000
} | tee "$tmp/rows"

python3 - "$tmp/rows" <<'PY2'
import collections, statistics, sys
runs = collections.defaultdict(list)
with open(sys.argv[1]) as rows:
    next(rows)
    for line in rows:
        app, label, _, wall, rss, _, _, sys_s, _ = line.split("\t")
        runs[app, label].append((float(wall), int(rss), float(sys_s)))
for (app, label), rs in runs.items():
    walls = sorted(w for w, _, _ in rs)
    print(f"# {app}\t{label}\tmedian {statistics.median(walls):.2f} s\t{walls[0]:.2f}-{walls[-1]:.2f} s"
          f"\t{statistics.median(r for _, r, _ in rs):.0f} MiB\tsys {statistics.median(s for _, _, s in rs):.2f} s")
PY2
