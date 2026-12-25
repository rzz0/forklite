"""Tests a second against the workers of pytest-xdist, each with a base of its own.

Two suites of suites.py: one whose tests write twenty rows and end, and one whose
tests also do a few milliseconds of work. Neither waits on anything. What the workers
hold in memory is not read here: processes.py does that.
"""

import statistics

import suites
import ways
from bases import Shape

WORKERS = [0, 1, 2, 4, 8]  # with none pytest-xdist is not loaded
GIVENS = [suites.IMPORTS, suites.of(ways.Savepoint), suites.of(ways.Deserialize), suites.PLUGIN]
TEST = "commit"
FIGURES = {
    "the whole process": "time",
    "tests a second": "/s",
    "setup of the first test, where the base is loaded, the slowest worker": "time",
    "call, p50 of a test": "time",
}
OF_WORKERS = FIGURES | {
    "from the first worker started to the last ready, its imports in it": "time",
    "and to the last that has collected the tests": "time",
}


def figures(count, took, found):
    seconds = max(found["first"].values()), statistics.median(found["took"]["call"])
    return (took, count / (took / 1e9), *(s * 1e9 for s in seconds))


def of_workers(count, took, found):
    return (*figures(count, took, found), *found["workers"].values())


def cells(bases, directory, small):
    base = bases(Shape(1 if small else 10))
    count = suites.A_FEW if small else suites.TESTS
    suites.held(GIVENS, bases, directory)
    made = []
    for work in [False, True]:
        what = "a write committed" + (", and a few milliseconds of work" if work else "")
        for given in GIVENS:
            for workers in WORKERS[:3] if small else WORKERS:
                name = {0: "no workers", 1: "1 worker"}.get(workers, f"{workers} workers")
                made.append(
                    suites.cell(
                        f"{count} tests, {base.shape}: {what}",
                        base,
                        given,
                        TEST,
                        count,
                        directory,
                        name_of_cell=f"{given.name}, {name}",
                        workers=workers,
                        work=work,
                        told=OF_WORKERS if workers else FIGURES,
                        figures=of_workers if workers else figures,
                    )
                )
    return made


def notes(bases, small):
    return [
        suites.versions("pytest", "pytest-xdist"),
        suites.CHECKED,
        "in the suites with no database the tests do the work alone, or nothing",
        "a worker is ready when it has imported conftest.py, and with it all the ways: "
        "forklite is in that time in the stock suites too",
        "each worker looks at one more state after its last test; they do so at about one "
        "time, so the time can be short by up to one look: the longest is taken off that of "
        "the process",
        "take one suite from another in the time of the process: tests a second do not subtract",
    ]
