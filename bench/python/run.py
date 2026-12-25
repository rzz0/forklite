"""The measurements from Python, in one command.

    python bench/python/make_wheel.py
    <the python it names> bench/python/run.py --note "nothing else running"

A whole run writes a file for each part to bench/results/python/, and refuses to
start if one of them is there. A file that does not end in `# complete` is of a
run that was cut short, and says why if it could. The parts:

    diff       what Snapshot.diff costs                             diff.txt
    tests      what one test costs, by the way it gets its state    tests.txt
    states     how many states a second                             states.txt

    --only PART    one of them, or `checker` for the checks alone, which come
                   before every run
    --estimate     tries every cell, says how long a run would take, and
                   writes nothing
    --trial        small bases, a few samples, one round, nothing written: it
                   shows that the scripts work and says nothing of speed
"""

import argparse
import shutil
import sys
import tempfile
from pathlib import Path

import bases
import checker
import diffs
import loop
import machine
import rounds
import states
import ways
from make_wheel import ROOT, WORK

NOTE = "what else the machine is doing, in plain words with no /; a recorded run needs it"
PARTS = {"diff": diffs, "tests": loop, "states": states}


def arguments():
    as_written = argparse.RawTextHelpFormatter
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=as_written)
    parser.add_argument("--seed", type=int, default=1, help="shuffles the order of the cells")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--only", choices=["checker", *PARTS])
    parser.add_argument("--out", type=Path, default=ROOT / "bench" / "results" / "python")
    parser.add_argument("--note", help=NOTE)
    parser.add_argument("--estimate", action="store_true")
    parser.add_argument("--trial", action="store_true")
    return parser.parse_args()


def check(work, seed, say):
    base = bases.make(bases.Shape(1), work)
    say(f"# the checker, on {base}")
    right, wrong = checker.check(list(dict.fromkeys([*ways.WAYS, *ways.KEPT])), base, work, seed)
    for sentence in [*right, *wrong]:
        say(f"  {sentence}")
    if wrong:
        sys.exit("a way does not hold what it should: nothing is timed")


def main():
    asked = arguments()
    if asked.trial and asked.estimate:
        sys.exit("--trial and --estimate are two runs: ask for one of them")
    if asked.rounds < 3 and not asked.trial:
        sys.exit("a run has three rounds or more")
    parts = [asked.only] if asked.only else list(PARTS)
    written = not (asked.trial or asked.estimate or asked.only == "checker")
    files = {part: asked.out / f"{part}.txt" for part in parts if written}
    for file in files.values():
        if file.exists():
            sys.exit(f"{file} is a recorded run and is not written over; name another --out")
    if written and not asked.note:
        sys.exit("--note: say what else the machine is doing, or that it is nothing")
    if written and machine.wheel() is None:
        sys.exit("the forklite installed here was not built by make_wheel.py")

    WORK.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="run-", dir=WORK))
    head = machine.head(asked.note)  # before a record is a change of the tree
    try:
        store = bases.Bases(work)
        checked = []
        check(work, asked.seed, lambda text: (print(text, flush=True), checked.append(text)))
        for part in parts:
            if part == "checker":
                continue
            if written:
                asked.out.mkdir(parents=True, exist_ok=True)
                with open(files[part], "x", encoding="utf-8", newline="\n") as file:
                    measure(part, asked, work, store, head, checked, file)
            else:
                measure(part, asked, work, store, head, checked, None)
    finally:
        shutil.rmtree(work, ignore_errors=True)


def measure(part, asked, work, store, head, checked, file):
    def say(text):
        print(text, flush=True)
        if file:
            print(text, file=file, flush=True)

    say(f"# {part}, seed {asked.seed}, bases from seed {bases.SEED}")
    if asked.trial:
        say("# A TRIAL: small bases and a few samples. No figure of it is one of speed.")
    for text in head:
        say(text)
    if file:
        for text in checked:
            print(text, file=file)
    store.asked.clear()
    cells = PARTS[part].cells(store, work, asked.trial)
    say("# the bases")
    for base in store.asked.values():
        say(f"  {base}")
    for text in PARTS[part].notes(store, asked.trial):
        say(f"  {text}")
    if asked.trial:
        rounds.run(cells, 1, asked.seed, 0.5, say)
    else:
        rounds.run(cells, asked.rounds, asked.seed, 5, say, asked.estimate)
    say("# complete")
    diffs.ends.cache_clear()


if __name__ == "__main__":
    main()
