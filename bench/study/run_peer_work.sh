#!/usr/bin/env bash
# Transaction-size sweep on both systems, alternating process by process so
# that neither system gets a quieter machine than the other.
#
#   bash bench/study/run_peer_work.sh [db] [rounds]
#
# Each system runs three arms: with a fork per transaction, with no fork on
# its own storage layer, and on SQLite's own in-memory database.
#
# Also records what a fair comparison has to match (SQLite version, compile
# options, pragmas of both builds) in bench/results/build_info.txt.
set -euo pipefail
case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) EXE=.exe ;; *) EXE= ;; esac
cd "$(dirname "$0")/../.."
export PATH="$HOME/.cargo/bin:/c/Program Files/Go/bin:$PATH"
db=${1:-data/100mb_20t.db}
rounds=${2:-5}
out=bench/results${STUDY_PLATFORM:+/$STUDY_PLATFORM}
mkdir -p "$out/study"

cargo build --release -p forklite-bench --bin study
cp target/release/study$EXE target/release/study_plain$EXE
cargo build --release -p forklite-bench --bin study --features probe
cp target/release/study$EXE target/release/study_probe$EXE
(cd bench/peers/ncruces && go build -o peerbench$EXE .)
peer=bench/peers/ncruces/peerbench$EXE

{ target/release/study_plain$EXE info; "$peer" info; } > "$out/build_info.txt"

for round in $(seq 1 "$rounds"); do
  echo "# $(date -u +%Y-%m-%dT%H:%M:%SZ) pass $round on $db" | tee -a "$out/study/work_plain.txt" "$out/study/work_peer.txt" >> "$out/study/work_probe.txt"
  # Another cell order in every pass, and the two systems take turns going
  # first, so that neither always follows the other.
  export STUDY_ORDER_SEED=$((54 + round))
  if (( round % 2 )); then
    target/release/study_plain$EXE work "$db" 1 >> "$out/study/work_plain.txt"
    "$peer" work "$db" 1 >> "$out/study/work_peer.txt"
  else
    "$peer" work "$db" 1 >> "$out/study/work_peer.txt"
    target/release/study_plain$EXE work "$db" 1 >> "$out/study/work_plain.txt"
  fi
  target/release/study_probe$EXE work "$db" 1 >> "$out/study/work_probe.txt"
  echo "pass $round done"
done
