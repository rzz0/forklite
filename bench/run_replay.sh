#!/usr/bin/env bash
# Runs the tree searches twice, once keeping states (forklite) and once
# keeping decisions and replaying them (one stock connection), and writes
# the raw output to a file. Needs the datasets of run_matrix.sh.
#
#   cargo build --release -p forklite-bench
#   bench/run_replay.sh bench/out/replay_run1.txt
#
# Every run needs a file of its own: an existing file is not overwritten.
# bench/results/ holds the recorded runs; keep new ones out of it.
set -euo pipefail
out=${1:?usage: run_replay.sh <output file>}
if [ -e "$out" ]; then
  echo "$out already exists; give every run a file of its own" >&2
  exit 1
fi
B=target/release/forklite-bench
mkdir -p "$(dirname "$out")"
{
  for db in 10mb_5t 100mb_20t 1000mb_20t; do
    for engine in forklite replay; do
      $B search $engine beam data/$db.db 100 20000
      $B search $engine mcts data/$db.db 1000 20000
      $B search $engine dfs data/$db.db 0 0
    done
    $B search savepoint dfs data/$db.db 0 0
  done
  for engine in forklite replay; do
    $B search $engine mcts data/1000mb_20t.db 10000 40000
  done
} > "$out" 2>&1
