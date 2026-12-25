"""What the ways hold in memory, with one state alive at a time and with many.

Each cell is a process of its own, started fresh, that loads the base and runs
some tests; `memory.py` reads it at four points. Nothing here is timed.
"""

import shutil
import sys
from functools import partial

import memory
import ways
from bases import Shape
from rounds import Cell, DoesNotFit

TESTS = 50  # in each process, however many states it holds at once
MANY = 50
KEPT_FREE = 2**30
# These hold a whole copy in memory for each state. SQLite can double the
# buffer of one that gains a page, so each is counted as two.
COPIES = (ways.Deserialize, ways.DeserializeMapping, ways.Backup, ways.WrittenAgain)
# What the process has for itself, and the word that has a peak, by system.
HELD = "private" if "private" in memory.read() else "committed"
PEAK = "committed" if sys.platform == "win32" else "resident"
POINTS = [
    "after the imports",
    "after the load",
    "after the tests",
    "after what the tests made is dropped",
]
FIGURES = (
    *(f"{HELD}, {point}" for point in POINTS),
    f"{PEAK}, peak of the load",
    f"{PEAK}, peak of the tests",
)
PAGES = "allocated by forklite, after the tests"


# Called in the new process, so by name and not as a lambda.


def give(way):
    return way, way.open()


def take_back(state):
    way, db = state
    way.close(db)


def run_test(name, jobs, state, number):
    ways.TESTS[name].run(state[1], jobs[number])


def measured(base, way_class, name, held, directory):
    test = partial(run_test, name, ways.jobs(base, TESTS, f"held {name}"))
    load = partial(way_class, base, name, directory)
    return memory.in_fresh_process(
        memory.four_points, load, (give, take_back), test, TESTS, held
    )


def cell(base, way_class, name, held, directory):
    counts_pages = way_class.name.startswith("forklite")

    def sample(i):
        if way_class is ways.CopyOfFile:
            free = shutil.disk_usage(directory).free - KEPT_FREE
            if held * base.bytes > free:
                raise DoesNotFit(
                    f"{held} copies of the file are {held * base.bytes / 2**30:.1f} GiB, and "
                    f"{max(free, 0) / 2**30:.1f} are free on the disk with 1 kept"
                )
        if issubclass(way_class, COPIES):
            free = memory.free() - KEPT_FREE
            need = 2 * (held + 1) * base.bytes
            if need > free:
                raise DoesNotFit(
                    f"{held} states can take {need / 2**30:.1f} GiB, and "
                    f"{max(free, 0) / 2**30:.1f} are free with 1 kept"
                )
        found = measured(base, way_class, name, held, directory)
        points = found["points"]
        figures = [points[point][HELD] for point in POINTS]
        figures += [found["peak of the load"][PEAK], found["peak of the tests"][PEAK]]
        if counts_pages:
            figures.append(points[POINTS[2]]["allocated"])
        return tuple(figures)

    not_run = ""
    if name in way_class.cannot:
        not_run = f"cannot: {way_class.cannot[name]}"
    elif held > 1 and issubclass(way_class, ways.Rollback):
        not_run = "cannot: it holds one state at a time"
    elif way_class is ways.WrittenAgain and base.shape.mb >= 100:
        not_run = "not run, to keep the run short: see 10 MB"
    copied = base.bytes if way_class is ways.CopyOfFile else 0
    states = "one state at a time" if held == 1 else f"{held} states at once"
    return Cell(
        f"{base.shape}: {ways.TESTS[name].what}, {states}",
        way_class.name,
        lambda: (sample, lambda: None),
        ((1, 300),),
        FIGURES + ((PAGES,) if counts_pages else ()),
        unit="MiB",
        not_run=not_run,
        copies=lambda samples: samples * TESTS * copied,
    )


def cells(bases, directory, small):
    return [
        cell(bases(Shape(mb)), way, name, held, directory)
        for mb in ([1] if small else [10, 100])
        for name in ["read", "commit"]
        for held in [1, MANY]
        for way in [*ways.WAYS, *ways.FROM_THE_FILE]
    ]


def notes(bases, small):
    return [f"{TESTS} tests in each process, {HELD} memory at each point"]
