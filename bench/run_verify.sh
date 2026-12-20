#!/usr/bin/env bash
# Repeats the searches of run_replay.sh with every state checked: before
# each expansion, the rows the path of the parent wrote are read back and
# compared with the last value written to each, and rows that other nodes
# wrote lately are compared with the dataset file. Nothing is timed. A
# search that reads an unexpected value stops with an error.
#
#   cargo build --release -p forklite-bench
#   bench/run_verify.sh bench/out/replay_verify.txt
#
# An existing file is not overwritten. bench/results/ holds the recorded
# run; keep new ones out of it.
set -euo pipefail
out=${1:?usage: run_verify.sh <output file>}
if [ -e "$out" ]; then
  echo "$out already exists; give every run a file of its own" >&2
  exit 1
fi
B=target/release/forklite-bench
mkdir -p "$(dirname "$out")"
{
  for db in 10mb_5t 100mb_20t 1000mb_20t; do
    for engine in forklite replay; do
      $B verify $engine beam data/$db.db 100 20000
      $B verify $engine mcts data/$db.db 1000 20000
      $B verify $engine dfs data/$db.db 0 0
    done
  done
  for engine in forklite replay; do
    $B verify $engine mcts data/1000mb_20t.db 10000 40000
  done
} > "$out" 2>&1
