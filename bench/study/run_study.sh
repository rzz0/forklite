#!/usr/bin/env bash
# Runs the cost study and stores raw rows under bench/out/study/, or under
# $STUDY_OUT/study/ when STUDY_OUT is set. A file that already holds rows
# is never added to: rows of two runs in one file would be analysed as one
# run. bench/results/ holds the recorded runs; keep new ones out of it.
#
#   bash bench/study/run_study.sh [experiment ...]
#
# With no argument every experiment runs (about 40 minutes on a 6-core
# desktop). The transaction-size sweep against
# the peer is in run_peer_work.sh. Datasets must exist first:
#   cargo run --release -p forklite-bench -- gen <size_mb> <tables>   (see docs/benchmarks.md, "Reproducing")
#
# Nothing here changes the library's default behaviour: variants are chosen
# per database through forklite's hidden experiment options, and the phase
# timers exist only in the binary built with --features probe.
set -euo pipefail
case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) EXE=.exe ;; *) EXE= ;; esac
cd "$(dirname "$0")/../.."
export PATH="$HOME/.cargo/bin:$PATH"

out=${STUDY_OUT:-bench/out}/study
mkdir -p "$out"

cargo build --release -p forklite-bench --bin study
cp target/release/study$EXE target/release/study_plain$EXE
cargo build --release -p forklite-bench --bin study --features probe
cp target/release/study$EXE target/release/study_probe$EXE
plain=target/release/study_plain$EXE
probe=target/release/study_probe$EXE

stamp() { date -u +%Y-%m-%dT%H:%M:%SZ; }
started=""
run() { # name, binary, args...
  local name=$1 bin=$2; shift 2
  case " $started " in
    *" $name "*) ;;
    *)
      if [ -e "$out/$name.txt" ]; then
        echo "$out/$name.txt already holds a run; set STUDY_OUT to an empty directory" >&2
        exit 1
      fi
      started="$started $name" ;;
  esac
  echo "# $(stamp) $bin $*" >> "$out/$name.txt"
  "$bin" "$@" >> "$out/$name.txt"
  echo "$(stamp) done $name: $*"
}

wanted=${*:-schema schema-stat schema-rows decompose ddl pool breakeven stmtcache reset}
for experiment in $wanted; do
  case $experiment in
    schema)
      run schema "$plain" schema 10 ;;
    decompose)
      for db in 10mb_5t 100mb_20t 100mb_200t 1000mb_20t; do
        run decompose_probe "$probe" decompose data/$db.db 10 8000
        run decompose_plain "$plain" decompose data/$db.db 10 8000
      done ;;
    ddl)
      run ddl_plain "$plain" ddl data/100mb_20t.db 5 20000
      run ddl_probe "$probe" ddl data/100mb_20t.db 2 20000
      run ddl_plain "$plain" ddl data/100mb_200t.db 3 8000 ;;
    pool)
      run pool "$plain" pool data/100mb_20t.db 3 8000 ;;
    breakeven)
      run breakeven "$plain" breakeven data/10mb_5t.db 5
      run breakeven "$plain" breakeven data/100mb_20t.db 5 ;;
    reset)
      run reset "$plain" reset data/1000mb_20t.db 5
      run reset "$plain" reset data/100mb_20t.db 5 ;;
    schema-stat)
      run schema_stat "$plain" schema-stat 10 ;;
    schema-rows)
      run schema_rows "$plain" schema-rows 10 ;;
    stmtcache)
      run stmtcache "$plain" stmtcache data/100mb_200t.db 5 20000
      run stmtcache "$plain" stmtcache data/10mb_5t.db 5 20000 ;;
    *) echo "unknown experiment $experiment" >&2; exit 2 ;;
  esac
done
