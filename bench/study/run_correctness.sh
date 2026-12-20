#!/usr/bin/env bash
# Runs the correctness matrix of docs/correctness.md and stores its output.
#
#   bash bench/study/run_correctness.sh
#
# Output goes to bench/out/correctness/, or to $STUDY_OUT/correctness/ when
# STUDY_OUT is set; files there are replaced. correctness_matrix.py turns
# variant_matrix.txt into the table.
set -euo pipefail
cd "$(dirname "$0")/../.."
export PATH="$HOME/.cargo/bin:$PATH"
out=${STUDY_OUT:-bench/out}/correctness
mkdir -p "$out"

# The test harness prints "test <name> ... " in front of a test's first line.
rows() { sed 's/^test [a-z_]* \.\.\. //' | grep -E "^($1)" | tr -d '\r'; }

cargo test -p forklite --release --test schema_reuse variant_matrix -- --ignored --nocapture \
  | rows "MATRIX|SUMMARY" > "$out/variant_matrix.txt"
cargo test -p forklite --release --test schema_reuse minimal_counterexamples -- --ignored --nocapture \
  | rows "REPRO" > "$out/minimal_counterexamples.txt"
python bench/study/stock_two_connections.py > "$out/stock_two_connections.txt"
echo "wrote $out: $(grep -c '^MATRIX' "$out/variant_matrix.txt") cells, $(grep -c '^REPRO' "$out/minimal_counterexamples.txt") counterexample lines"
