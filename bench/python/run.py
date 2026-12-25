"""The measurements from Python, in one command.

    python bench/python/make_wheel.py
    <the python it names> bench/python/run.py --note "nothing else running"

A whole run writes a file for each part to bench/results/python/, and refuses to
start if one of them is there. A file that does not end in `# complete` is of a
run that was cut short, and says why if it could. The parts:

    diff       what Snapshot.diff costs                             diff.txt
    tests      what one test costs, by the way it gets its state    tests.txt
    states     how many states a second                             states.txt
    memory     what the ways hold, in processes of their own        memory.txt
    processes  processes.py, on bases of 10 MB, 100 MB and 1 GB     processes.txt

    --only PART    one of them, or `checker` for the checks alone, which come
                   before every run
    --estimate     tries every cell and says how long a run would take with all
                   that is in it. It writes no record, and with the present cells
                   about 45 GB of copies of files, which it says only at its end
    --trial        small bases, a few samples, one round, nothing written: it
                   shows that the scripts work and says nothing of speed
"""

import argparse
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import bases
import checker
import diffs
import held
import loop
import machine
import rounds
import states
import ways
from make_wheel import ROOT, WORK

NOTE = "what else the machine is doing, in plain words with no /; a recorded run needs it"
PARTS = {"diff": diffs, "tests": loop, "states": states, "memory": held, "processes": None}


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
    right, wrong = checker.check(ways.CHECKED, base, work, seed)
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
    head = machine.head(asked.note)  # before a record is a change of the tree
    work = Path(tempfile.mkdtemp(prefix="run-", dir=WORK))
    began, rounds_of = time.perf_counter(), {}  # the minutes of each part
    try:
        store = bases.Bases(work)
        checked = []
        check(work, asked.seed, lambda text: (print(text, flush=True), checked.append(text)))
        for part in parts:
            if part == "checker":
                continue
            if written:
                asked.out.mkdir(parents=True, exist_ok=True)
            if part == "processes" and asked.estimate:
                before = time.perf_counter()
                rounds_of[part] = estimate_of_processes(asked, store, work)
                began += time.perf_counter() - before  # a run does not do this
            elif part == "processes":
                processes(asked, store, work, files.get(part))
            elif written:
                with open(files[part], "x", encoding="utf-8", newline="\n") as file:
                    measure(part, asked, work, store, head, checked, file)
            else:
                rounds_of[part] = measure(part, asked, work, store, head, checked, None)
        if asked.estimate:
            # This run made the bases, checked the ways and tried the cells, as
            # the whole one does before it measures.
            rounds_of["the bases, the checker and the tries"] = (time.perf_counter() - began) / 60
            for part, minutes in rounds_of.items():
                print(f"# {part}: {minutes:.1f} minutes")
            copies = f"{sum(rounds.COPIES) / 1e9:.0f} GB of copies written to the disk"
            print(f"# all of it: {sum(rounds_of.values()):.0f} minutes, and about {copies}")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def estimate_of_processes(asked, store, work):
    """Minutes, from trials on 10 and 100 MB: what a base costs is taken to grow
    evenly with its size, up to the 1 GB no trial may load."""
    program, took = Path(__file__).with_name("processes.py"), {}
    for mb in (10, 100):
        words = [store(bases.Shape(mb)).path, "--commit", "none", "--trial"]
        words += ["--processes", "1", "4", "12", "--out", work / f"processes-{mb}.txt"]
        began = time.perf_counter()
        subprocess.run([sys.executable, program, *words], check=True, stdout=subprocess.DEVNULL)
        took[mb] = time.perf_counter() - began
    of_1000 = took[100] + 10 * max(took[100] - took[10], 0)
    return (took[10] + took[100] + of_1000) / 60 * asked.rounds / 3


def processes(asked, store, work, file):
    """processes.py is a program of its own, with its own head and checks."""
    made = [store(bases.Shape(mb)).path for mb in ([1, 10] if asked.trial else [10, 100, 1000])]
    words = ["--commit", (machine.wheel() or ("", "not known"))[1], "--seed", str(asked.seed)]
    words += ["--note", asked.note or "not said"]
    if asked.trial:
        words += ["--trial", "--out", work / "processes.txt"]
    else:
        words += ["--rounds", str(asked.rounds), "--out", file]
    program = Path(__file__).with_name("processes.py")
    subprocess.run([sys.executable, program, *made, *words], check=True)


def measure(part, asked, work, store, head, checked, file, parts=None):
    part_of = (parts or PARTS)[part]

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
    cells = part_of.cells(store, work, asked.trial)
    say("# the bases")
    for base in store.asked.values():
        say(f"  {base}")
    for text in part_of.notes(store, asked.trial):
        say(f"  {text}")
    if asked.trial:
        minutes = rounds.run(cells, 1, asked.seed, 0.5, say)
    else:
        minutes = rounds.run(cells, asked.rounds, asked.seed, 5, say, asked.estimate)
    say("# complete")
    diffs.ends.cache_clear()
    return minutes


if __name__ == "__main__":
    main()
