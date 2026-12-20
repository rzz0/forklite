#!/usr/bin/env bash
# Runs the whole benchmark matrix once and writes the raw output to a file.
#
#   cargo build --release -p forklite-bench
#   for mb_tables in "10 5" "100 20" "100 200" "1000 20"; do
#     target/release/forklite-bench gen $mb_tables
#   done
#   bench/run_matrix.sh bench/out/run1.txt
#
# Every run needs a file of its own: an existing file is not overwritten.
# bench/results/ holds the recorded runs; keep new ones out of it.
#
# The copy baselines use frontiers that fit in about 5 GiB of free memory.
set -euo pipefail
out=${1:?usage: run_matrix.sh <output file>}
if [ -e "$out" ]; then
  echo "$out already exists; give every run a file of its own" >&2
  exit 1
fi
B=target/release/forklite-bench
mkdir -p "$(dirname "$out")"
{
  for db in 10mb_5t 100mb_20t 1000mb_20t; do
    $B baseline data/$db.db
  done
  for db in 10mb_5t 100mb_20t 100mb_200t 1000mb_20t; do
    $B floor data/$db.db
    $B fork data/$db.db
    $B extra data/$db.db
    $B search forklite beam data/$db.db 100 20000
    $B search forklite mcts data/$db.db 1000 20000
    $B search forklite dfs data/$db.db 0 0
  done
  $B search forklite mcts data/1000mb_20t.db 10000 40000
  FORKLITE_POOL=0 $B search forklite mcts data/100mb_20t.db 1000 20000

  $B search memcpy beam data/10mb_5t.db 100 800
  $B search memcpy mcts data/10mb_5t.db 300 1000
  $B search memcpy dfs data/10mb_5t.db 0 0
  $B search backup beam data/10mb_5t.db 100 800
  $B search memcpy beam data/100mb_20t.db 20 240
  $B search memcpy mcts data/100mb_20t.db 40 300
  $B search memcpy mcts data/1000mb_20t.db 4 30
  for db in 10mb_5t 100mb_20t 1000mb_20t; do
    $B search savepoint dfs data/$db.db 0 0
  done

  for db in 100mb_20t 1000mb_20t; do
    for threads in 1 2 4 6 12; do
      $B parallel data/$db.db $threads 30000
    done
  done
} > "$out" 2>&1
