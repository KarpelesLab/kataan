#!/bin/bash
# The code cache on module graphs: cold vs cached `kataan run` over a
# generated project (bench/gen_project.sh) of N CommonJS and N ES modules.
#
#   bench/cache.sh [N_RUNS] [N_MODULES]     best-of-N_RUNS ms (default 5, 300)
#
# Rows: `cold` (no cache), `first` (an empty cache: every module misses and is
# written), `cached` (every module hits). KATAAN (default
# ./target/release/kataan) picks the binary.
set -eu
cd "$(dirname "$0")/.."
N=${1:-5}
M=${2:-300}
KATAAN=${KATAAN:-./target/release/kataan}
WORK=${TMPDIR:-/tmp}/kataan-cache-bench
bash bench/gen_project.sh "$WORK" "$M" > /dev/null

ms() { # best-of-N milliseconds of "$@"; with PRE set, run it before each try
  local best=999999999 t0 t1 v
  for _ in $(seq "$N"); do
    [ -n "${PRE:-}" ] && eval "$PRE"
    t0=$(date +%s%N)
    "$@" > /dev/null
    t1=$(date +%s%N)
    v=$(( (t1 - t0) / 1000000 ))
    (( v < best )) && best=$v
  done
  echo "$best"
}

printf '| project | cold ms | first run ms | cached ms |\n|---|---:|---:|---:|\n'
for entry in cjs/main.js esm/main.mjs; do
  f="$WORK/$entry"
  cold=$(ms "$KATAAN" run "$f")
  first=$(PRE="rm -rf '$WORK/cache'" ms "$KATAAN" run --cache-dir "$WORK/cache" "$f")
  "$KATAAN" run --cache-dir "$WORK/cache" "$f" > /dev/null
  cached=$(ms "$KATAAN" run --cache-dir "$WORK/cache" "$f")
  printf '| %s (%s modules) | %s | %s | %s |\n' "${entry%%/*}" "$M" "$cold" "$first" "$cached"
done
