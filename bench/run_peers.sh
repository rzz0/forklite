#!/usr/bin/env bash
# Runs the peer comparison once and writes the raw output to a file.
# Needs Go; it builds both programs first. Run it from the repository root.
#
#   bench/run_peers.sh bench/out/peers_run1.txt
#
# Every run needs a file of its own: an existing file is not overwritten.
#
# Engines, all on the same datasets, workload and random sequence:
#   forklite            pooled connections (the default)
#   forklite, pool 0    a new connection for every expansion
#   forklite, fcntl     pooled, cache purged with SQLITE_FCNTL_RESET_CACHE
#
# The runs under bench/results/ were recorded when the default purged the
# cache with a forged change-counter read. The default is now the file
# control, so today the rows "forklite" and "forklite, fcntl" run the same
# code; FORKLITE_CACHE_RESET=counter selects the forged read.
#   ncruces             go-sqlite3 vfs/mvcc as shipped
#   ncruces+reuse       the same VFS with an 11-line patch (bench/peers/ncruces/mvccx)
# Lines that print the same checksum ran the same reads and writes.
set -euo pipefail
out=${1:?usage: run_peers.sh <output file>}
if [ -e "$out" ]; then
  echo "$out already exists; give every run a file of its own" >&2
  exit 1
fi
case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) EXE=.exe ;; *) EXE= ;; esac
export PATH="$HOME/.cargo/bin:/c/Program Files/Go/bin:$PATH"
cargo build --release -p forklite-bench
(cd bench/peers/ncruces && go build -o peerbench$EXE .)
B=target/release/forklite-bench
P=bench/peers/ncruces/peerbench$EXE
mkdir -p "$(dirname "$out")"
{
  for db in 10mb_5t 100mb_20t 100mb_200t 1000mb_20t; do
    $B fork data/$db.db | grep -E "^(#|import|snapshot|fork to first query|expand node|read one row|memory per snapshot|forklite fork)"
    FORKLITE_CACHE_RESET=fcntl $B fork data/$db.db | grep -E "^(expand node|read one row)" | sed 's/^/fcntl reset: /'
    $P fork data/$db.db
    $P fork-reuse data/$db.db
    for shape in beam mcts; do
      if [ $shape = beam ]; then frontier=100; else frontier=1000; fi
      $B search forklite $shape data/$db.db $frontier 20000
      FORKLITE_POOL=0 $B search forklite $shape data/$db.db $frontier 20000
      FORKLITE_CACHE_RESET=fcntl $B search forklite $shape data/$db.db $frontier 20000 | sed 's/^search forklite /search fl-fcntl /'
      $P search $shape data/$db.db $frontier 20000
      $P search-reuse $shape data/$db.db $frontier 20000
    done
  done
  $B search forklite mcts data/1000mb_20t.db 10000 40000
  $P search mcts data/1000mb_20t.db 10000 40000
  $P search-reuse mcts data/1000mb_20t.db 10000 40000
} > "$out"
echo "wrote $out"
