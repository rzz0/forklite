"""Whole pieces of work, measured from Python, in one command.

    python bench/python/make_wheel.py
    <the python it names> bench/python/scenarios.py --note "nothing else running"

It is `run.py` for other parts, with the same rules: a file for each part in
bench/results/python/, none written over, and `# complete` at the end of one that
was not cut short. The parts:

    chain         eight states made one from the other, tests on each   chain.txt
    chain-memory  what those states hold, in processes of their own     chain-memory.txt
    stateful      a state machine of Hypothesis, examples a second      stateful.txt
    expectations  what forklite.testing adds to a diff                  expectations.txt
    kept          what keeping the database of a failure costs          kept.txt
    branches      groups of rollouts, and the shapes of BranchBench     branches.txt
    branches-memory  what their states hold, in processes of their own  branches-memory.txt

    --only PART    one of them, or `checker` for the checks alone, which come
                   before every run
    --estimate     tries every cell and says how long a run would take. It writes
                   no record, and about 7 GB of bases and copies of files
    --trial        small bases, a few samples, one round, nothing written: it
                   shows that the scripts work and says nothing of speed
"""

import argparse
import shutil
import sys
import tempfile
import time
from pathlib import Path
from typing import Callable, NamedTuple

import bases
import branches
import chain
import expectations
import kept
import machine
import rounds
import stateful
from make_wheel import ROOT, WORK
from run import NOTE, measure


class Part(NamedTuple):
    """What `run.measure` asks of a part, where a module has two of them."""

    cells: Callable
    notes: Callable


PARTS = {
    "chain": Part(chain.time_cells, chain.notes),
    "chain-memory": Part(chain.memory_cells, chain.memory_notes),
    "stateful": stateful,
    "expectations": expectations,
    "kept": kept,
    "branches": Part(branches.time_cells, branches.notes),
    "branches-memory": Part(branches.memory_cells, branches.memory_notes),
}


def checks(base, work):
    """What is checked before a run, each with a name and what is wrong."""
    for way in chain.WAYS:
        yield f"a chain, {way.name}", chain.check(way, base, work)
    for way in stateful.WAYS:
        yield f"a state machine, {way.name}", stateful.check(way, base, work)
    yield from expectations.checks(base)
    yield "keeping a failure", kept.check(base, work)
    for way in branches.ALL:
        yield f"many states, {way.name}", branches.check(way, base)


def check(work, say):
    base = bases.make(bases.Shape(1), work)
    say(f"# the checks, on {base}")
    failed = False
    for name, wrong in checks(base, work):
        say(f"  {name}: {'WRONG' if wrong else 'held'}")
        for sentence in wrong:
            say(f"    {sentence}")
        failed = failed or bool(wrong)
    if failed:
        sys.exit("a way does not hold what it should: nothing is timed")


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
    asked = parser.parse_args()
    if asked.trial and asked.estimate:
        parser.error("--trial and --estimate are two runs: ask for one of them")
    if asked.rounds < 3 and not asked.trial:
        parser.error("a run has three rounds or more")
    return asked


def main():
    asked = arguments()
    parts = [asked.only] if asked.only else list(PARTS)
    written = not (asked.trial or asked.estimate or asked.only == "checker")
    files = {part: asked.out / f"{part}.txt" for part in parts if written}
    for file in files.values():
        if file.exists():
            sys.exit(f"{file.name} is a recorded run and is not written over; name another --out")
    if written and not asked.note:
        sys.exit("--note: say what else the machine is doing, or that it is nothing")
    if written and machine.wheel() is None:
        sys.exit("the forklite installed here was not built by make_wheel.py")

    # Before a record is a change of the tree, and before there is a directory.
    head = machine.head(asked.note)
    WORK.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="scenarios-", dir=WORK))
    began, minutes = time.perf_counter(), {}
    try:
        store, checked = bases.Bases(work), []
        check(work, lambda text: (print(text, flush=True), checked.append(text)))
        for part in parts:
            if part == "checker":
                continue
            if not written:
                minutes[part] = measure(part, asked, work, store, head, checked, None, PARTS)
                continue
            asked.out.mkdir(parents=True, exist_ok=True)
            with open(files[part], "x", encoding="utf-8", newline="\n") as file:
                measure(part, asked, work, store, head, checked, file, PARTS)
        if asked.estimate:
            # This run made the bases, checked the ways and tried the cells, as
            # the whole one does before it measures.
            minutes["the bases, the checks and the tries"] = (time.perf_counter() - began) / 60
            for part, took in minutes.items():
                print(f"# {part}: {took:.1f} minutes")
            copies = f"{sum(rounds.COPIES) / 1e9:.0f} GB of copies written to the disk"
            print(f"# all of it: {sum(minutes.values()):.0f} minutes, and about {copies}")
            # Each base is made, and the copies its twins run on are up to twice as much.
            besides = 3 * sum(base.bytes for base in store.made.values()) / 1e9
            print(f"# besides, the bases and the copies for their twins: up to {besides:.1f} GB")
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
