#!/bin/bash
# Generates a synthetic project for measuring the code cache on module graphs:
#
#   bench/gen_project.sh OUT_DIR [N]      (N modules per kind, default 300)
#
# OUT_DIR/cjs/main.js requires N CommonJS modules (a chain of `require`s, each
# module a few functions, a class, a template literal and an object table);
# OUT_DIR/esm/main.mjs imports N ES modules shaped the same way. Both mains
# print one checksum line, so a cached run can be checked against a cold one:
#
#   kataan run OUT_DIR/cjs/main.js
#   kataan run --cache-dir /tmp/kc OUT_DIR/cjs/main.js     (twice: miss, hit)
#
# See bench/cache.sh for the measurement.
set -eu
OUT=${1:?usage: gen_project.sh OUT_DIR [N]}
N=${2:-300}
rm -rf "$OUT/cjs" "$OUT/esm"
mkdir -p "$OUT/cjs/lib" "$OUT/esm/lib"

body() { # the shared module body for module number $1
  local i=$1
  cat <<EOF
function helper_$i(x) {
  let acc = 0;
  for (let k = 0; k < 4; k++) acc += (x * (k + $i)) % 97;
  return acc;
}
function describe_$i(items) {
  return items.map((it, j) => \`\${it.name}#\${j}:\${it.value.toFixed(2)}\`).join(", ");
}
class Widget$i {
  constructor(name, value) { this.name = name; this.value = value; }
  get doubled() { return this.value * 2; }
  scale(f) { return new Widget$i(this.name, this.value * f); }
  toString() { return "Widget$i(" + this.name + ")"; }
  static of(list) { return list.map((v, k) => new Widget$i("w" + k, v)); }
}
const table_$i = {
  alpha: $i, beta: $((i * 7 % 13)), gamma: "g$i",
  nested: { a: [1, 2, 3], b: { c: $i } },
  fn() { return this.alpha + this.beta; },
};
function unused_${i}_a(a, b) { if (a > b) { return a - b; } return [a, b].reduce((p, q) => p + q, 0); }
function unused_${i}_b(s) { return s.split("").reverse().join("").toUpperCase(); }
function unused_${i}_c(o) { const r = {}; for (const k of Object.keys(o)) r[k] = typeof o[k]; return r; }
const tag_$i = (strs, ...vals) => strs.raw.join("|") + vals.length;
function run_$i(seed) {
  const ws = Widget$i.of([seed, seed + 1, seed + 2]);
  const text = describe_$i(ws.map(w => w.scale(1.5)));
  return helper_$i(seed) + table_$i.fn() + text.length + tag_$i\`a\${seed}b\`.length;
}
EOF
}

for i in $(seq 1 "$N"); do
  next=$((i + 1))
  {
    body "$i"
    if [ "$i" -lt "$N" ]; then
      echo "const next = require(\"./m$next.js\");"
      echo "module.exports = { run: (s) => run_$i(s) + next.run(s + 1) % 1000, Widget$i };"
    else
      echo "module.exports = { run: (s) => run_$i(s), Widget$i };"
    fi
  } > "$OUT/cjs/lib/m$i.js"
  {
    if [ "$i" -lt "$N" ]; then
      echo "import { run as nextRun } from \"./m$next.mjs\";"
    fi
    body "$i"
    if [ "$i" -lt "$N" ]; then
      echo "export function run(s) { return run_$i(s) + nextRun(s + 1) % 1000; }"
    else
      echo "export function run(s) { return run_$i(s); }"
    fi
    echo "export { Widget$i };"
  } > "$OUT/esm/lib/m$i.mjs"
done

cat > "$OUT/cjs/main.js" <<'EOF'
const m = require("./lib/m1.js");
console.log("cjs checksum", m.run(1));
EOF
cat > "$OUT/esm/main.mjs" <<'EOF'
import { run } from "./lib/m1.mjs";
console.log("esm checksum", run(1));
EOF
echo "generated $N CommonJS + $N ES modules under $OUT"
