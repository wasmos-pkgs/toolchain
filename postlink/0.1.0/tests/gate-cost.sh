#!/bin/sh
# Measure the cost of a dynamic-call gate per indirect call, in instructions and CPU cycles.
#
# Runs the `gate_cost` example with two call counts for each variant. The difference between
# the two runs is the cost of the extra calls alone, without start-up and compilation.
# macOS only: it reads the counters that `/usr/bin/time -l` prints.
#
# usage: gate-cost.sh        (from anywhere)
set -eu
SRC="$(cd "$(dirname "$0")/../src" && pwd)"
cargo build --release --manifest-path "$SRC/Cargo.toml" --example gate_cost >&2
BIN="$SRC/target/release/examples/gate_cost"
LOW=100000000
HIGH=300000000

# counter <variant> <calls> <label in time's output>
counter() {
  /usr/bin/time -l "$BIN" "$1" "$2" 2>&1 >/dev/null | awk -v label="$3" '$0 ~ label { print $1 }'
}

# per_call <variant> <label>: (counter(HIGH) - counter(LOW)) / (HIGH - LOW), lowest of three
per_call() {
  best=""
  for _ in 1 2 3; do
    low=$(counter "$1" "$LOW" "$2")
    high=$(counter "$1" "$HIGH" "$2")
    value=$(awk -v l="$low" -v h="$high" -v n="$((HIGH - LOW))" 'BEGIN { printf "%.2f", (h - l) / n }')
    if [ -z "$best" ] || awk -v a="$value" -v b="$best" 'BEGIN { exit !(a < b) }'; then
      best=$value
    fi
  done
  echo "$best"
}

printf '%-12s %14s %10s\n' variant instructions cycles
for variant in plain gated gated-call; do
  printf '%-12s %14s %10s\n' "$variant" \
    "$(per_call "$variant" 'instructions retired')" \
    "$(per_call "$variant" 'cycles elapsed')"
done
