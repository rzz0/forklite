"""What one test costs: its state made, the test run, the state let go.

The mechanism alone, called in a loop. pytest is not in any of it.
"""

from functools import cache
from time import perf_counter_ns as now

import checker
import ways
from bases import Shape
from rounds import Cell

# A thousand tests to a cell, and ten thousand where a thousand end in under
# a second. Where a thousand would not end in 90 s, a hundred.
COUNTS = ((10_000, 10), (1_000, 90), (100, 90))
A_FEW = ((20, 5),)
READ_AND_COMMIT = ["read", "commit"]  # the tests of every base
# The rows of the largest base, as Python objects, are more than the base.
TOO_MANY_ROWS = "not run: its rows would wait as millions of Python objects; see 100 MB"
# A hundred of these tests are a minute, and three rounds of five more kinds
# would be a quarter of an hour.
TOO_LONG = "not run, to keep the run short: see the read and the commit"


@cache
def at_the_end(base, name, directory):
    """What is asked when a cell has its last sample: what a glance sees in
    the file of the base, and what one test answers there."""
    test, job = ways.TESTS[name], ways.jobs(base, 1, f"after {name}")[0]
    answer, _ = checker.twin(base, test, job, directory, look=lambda rows: None)
    return checker.glance_at(base), job, answer


def cell(base, way_class, name, directory, counts):
    def open_():
        def look(way):
            db = way.open()
            if checker.glance(db.rows, base) != expected:
                raise SystemExit("a test finds another base than the file has")
            way.close(db)

        expected, last, answer = at_the_end(base, name, directory)
        way = way_class(base, name, directory)
        look(way)
        test = ways.TESTS[name].run
        made = ways.jobs(base, min(counts[0][0], 10_000), f"jobs {name}")

        def sample(i):
            job = made[i]
            start = now()
            db = way.open()
            test(db, job)
            way.close(db)
            del db  # what the test made is let go inside the time
            return (now() - start,)

        def end():
            try:
                look(way)
                db = way.open()
                if test(db, last) != answer:
                    raise SystemExit("a test reads other rows than its twin")
                way.close(db)
            finally:
                way.end()

        return sample, end

    group = f"{base.shape}: {ways.TESTS[name].what}"
    not_run = ""
    if name in way_class.cannot:
        not_run = f"cannot: {way_class.cannot[name]}"
    elif way_class is ways.WrittenAgain and base.shape.mb > 100:
        not_run = TOO_MANY_ROWS
    elif way_class is ways.WrittenAgain and base.shape.mb == 100 and name not in READ_AND_COMMIT:
        not_run = TOO_LONG
    copied = base.bytes if way_class is ways.CopyOfFile else 0
    return Cell(
        group,
        way_class.name,
        open_,
        counts,
        not_run=not_run,
        copies=lambda samples: (samples + 3) * copied,  # two looks, and the last test
    )


def cells(bases, directory, small):
    """The size and the number of tables, each moved alone, for a test that
    reads and one that commits; then every test on the middle base. The ways
    that keep one connection on each side run on every base."""
    if small:
        middle, sizes, many = Shape(10), [Shape(1)], Shape(10, tables=200)
    else:
        middle, sizes, many = Shape(100), [Shape(1), Shape(10), Shape(1000)], Shape(100, tables=200)
    counts = A_FEW if small else COUNTS
    plan = {}  # in the order of the report, each once
    for shape in [*sizes, middle, many]:
        for name in ways.TESTS if shape is middle else READ_AND_COMMIT:
            plan |= {(shape, name, way): None for way in ways.WAYS}
        for name in ["read", "write"]:
            plan |= {(shape, name, way): None for way in ways.KEPT}
    made = [cell(bases(shape), way, name, directory, counts) for shape, name, way in plan]
    group = "on every base and test"
    return made + [Cell(group, way, not_run=f"not run: {why}") for way, why in ways.NOT_RUN.items()]


def notes(bases, small):
    return [f"{name}: {test.what}" for name, test in ways.TESTS.items()]
