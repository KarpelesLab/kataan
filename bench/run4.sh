#!/bin/bash
# Compare kataan against node on the code-pattern programs in bench/js4
# (switch dispatch, derived-class construction, destructuring swaps, accessor
# loops, for-in). Same options as run.sh:
#
#   bench/run4.sh [N] [filter]    best-of-N wall clock per engine (default 3)
#
# Loops are scaled so steady state dominates startup; the whole output must
# match node's or the row is marked WRONG.
exec env BENCH_DIR="${BENCH_DIR:-bench/js4}" OUT_LINES="${OUT_LINES:-100}" "$(dirname "$0")/run.sh" "$@"
