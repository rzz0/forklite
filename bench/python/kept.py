"""What it costs that pytest keeps the databases of a test that failed.

A sample is some processes of pytest, one after the other, on a suite written for
it, with `forklite.pytest_plugin`. The suite notes how long each test took, with all
that plugins do around it, and the files a run left are held to what they should be.
Nothing pytest prints is read.
"""

import json
import os
import shutil
import statistics
import subprocess
import sys
from pathlib import Path
from time import perf_counter_ns as now

import forklite

from bases import Shape
from rounds import Cell, DoesNotFit

FILES, BYTES = 20, 268_435_456  # what the plugin keeps of a run
TESTS = 5  # that fail in a process, where as many can be kept
PROCESSES = 2  # in a sample
WARM = 3  # tests before those that are timed: they load the base and open no fork
COUNTS = ((1, 300),)
UNIT = ("time", "time", "time")

CONFTEST = """
import json
from pathlib import Path
from time import perf_counter_ns as now

import forklite
import pytest

took = {{}}

@pytest.fixture(scope="session")
def forklite_base():
    return forklite.load({base!r}).head

@pytest.fixture
def recipe(forklite_base):
    with forklite_base.fork() as fork:
        yield fork

# Around the hook of the plugin, which writes when the test is over.
@pytest.hookimpl(wrapper=True, tryfirst=True)
def pytest_runtest_protocol(item):
    start = now()
    try:
        return (yield)
    finally:
        took[item.name] = now() - start

def pytest_sessionfinish():
    Path({times!r}).write_text(json.dumps(took))
"""

SUITE = """
import pytest

@pytest.mark.parametrize("number", range({warm}))
def test_warm(forklite_base, number):
    assert {passes}

@pytest.mark.parametrize("number", range({tests}))
def test_it({fixture}, number):
    {fixture}.execute("BEGIN")
    {fixture}.executemany(
        "UPDATE t0 SET n = n + 1 WHERE id = ?", [(id,) for id in range(1, {rows} + 1)]
    )
    {fixture}.execute("COMMIT")
    assert {passes}
"""


class Suite:
    def __init__(self, base, rows, tests, passes, directory, fixture="forklite_fork"):
        self.base, self.rows, self.tests, self.passes = base, rows, tests, passes
        self.home = Path(directory) / "suite"
        self.kept, self.times = self.home / "kept", self.home / "times.json"
        self.fixture = fixture

    def write(self):
        shutil.rmtree(self.home, ignore_errors=True)
        self.home.mkdir()
        (self.home / "pytest.ini").write_text("[pytest]\n")
        words = {"base": str(self.base.path), "times": str(self.times)}
        (self.home / "conftest.py").write_text(CONFTEST.format(**words), encoding="utf-8")
        suite = SUITE.format(
            warm=WARM, tests=self.tests, rows=self.rows, passes=self.passes, fixture=self.fixture
        )
        (self.home / "test_suite.py").write_text(suite, encoding="utf-8")

    def run(self, keep):
        """Nanoseconds: each test, and the whole process."""
        words = [sys.executable, "-m", "pytest", "-q", "-p", "no:cacheprovider"]
        if self.fixture == "forklite_fork":
            words += ["-p", "forklite.pytest_plugin"]
        words += [f"--forklite-keep={self.kept}"] if keep else []
        alone = {"PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1", "PYTEST_ADDOPTS": ""}
        start = now()
        ended = subprocess.run(
            words,
            cwd=self.home,
            env=os.environ | alone,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ).returncode
        whole = now() - start
        # 0 is a suite that passed, and 1 one with a test that failed.
        if ended != (0 if self.passes else 1):
            raise SystemExit(f"pytest ended with the code {ended}")
        took = json.loads(self.times.read_text())
        timed = [ns for name, ns in took.items() if name.startswith("test_it")]
        if len(timed) != self.tests or len(took) != self.tests + WARM:
            raise SystemExit("pytest did not run the tests of the suite")
        return timed, whole

    def look(self, keep):
        """Raises unless the run kept each failure, and nothing else: the base,
        and the base with the rows of the test changed."""
        expected = self.tests if keep and not self.passes else 0
        found = sorted(self.kept.iterdir()) if self.kept.exists() else []
        if len(found) != expected:
            raise SystemExit(f"{len(found)} failures were kept, and not {expected}")
        image = self.base.path.read_bytes() if found else b""
        base = forklite.load(self.base.path).head
        for directory in found:
            if {f.name for f in directory.iterdir()} != {"before.db", "after.db", "failure.json"}:
                raise SystemExit("a failure was not kept whole")
            if (directory / "before.db").read_bytes() != image:
                raise SystemExit("what was kept as the state before is not the base")
            diff = base.diff(forklite.load(directory / "after.db").head)
            rows = {table.name: [row.key[0] for row in table.updated] for table in diff.tables}
            others = [t for t in diff.tables if t.inserted or t.deleted]
            changed = {"t0": list(range(1, self.rows + 1))} if self.rows else {}
            if rows != changed or others or diff.schema_added or diff.schema_removed:
                raise SystemExit("what was kept as the state after is not what the test left")


def that_fit(base):
    """How many tests fail, all of which a run can keep: two databases each."""
    return min(TESTS, BYTES // (2 * base.bytes + 2**20))


def cell(group, name, suite, keep):
    one_run = 2 * suite.tests * suite.base.bytes if keep and not suite.passes else 0

    def open_():
        suite.write()

        def sample(i):
            if one_run > shutil.disk_usage(suite.home).free - 2**30:
                raise DoesNotFit("the files to keep do not fit on the disk with 1 GiB left")
            timed, together, whole = [], [], []
            for _ in range(PROCESSES):
                took, process = suite.run(keep)
                suite.look(keep)
                shutil.rmtree(suite.kept, ignore_errors=True)
                timed += took
                together.append(sum(took))
                whole.append(process)
            return tuple(round(statistics.median(of)) for of in (timed, together, whole))

        return sample, lambda: shutil.rmtree(suite.home, ignore_errors=True)

    figures = ("one test", "the tests of a process together", "the process")
    return Cell(
        group,
        name,
        open_,
        COUNTS,
        figures,
        UNIT,
        copies=lambda samples: samples * PROCESSES * one_run,
    )


OFF, ON = "without --forklite-keep", "with --forklite-keep"


def cells(bases, directory, small):
    """The size of the base, and what the test changed, each moved alone from a
    middle one; then a suite in which nothing fails."""
    asked = [(1, 20), (1, 0)] if small else [(10, 20), (1, 20), (100, 20), (10, 0), (10, 1000)]
    made = []
    for mb, rows in asked:
        base = bases(Shape(mb, tables=10))
        tests = that_fit(base)
        fail = "1 test that fails" if tests == 1 else f"{tests} tests that fail"
        group = f"{base.shape}, {fail}, {rows} rows changed in each"
        for name, keep in ((OFF, False), (ON, True)):
            made.append(cell(group, name, Suite(base, rows, tests, False, directory), keep))
    base, tests = bases(Shape(1 if small else 10, tables=10)), 20 if small else 500
    group = f"{base.shape}, {tests} tests that pass, 20 rows changed in each"
    recipe = Suite(base, 20, tests, True, directory, fixture="recipe")
    made.append(cell(group, "a fixture of the suite, no plugin", recipe, False))
    for name, keep in ((OFF, False), (ON, True)):
        made.append(cell(group, name, Suite(base, 20, tests, True, directory), keep))
    return made


def check(base, directory, suite=Suite):
    """What is wrong with what is kept, as sentences."""
    wrong = []
    for passes, keep in [(False, True), (False, False), (True, True)]:
        one = suite(base, 5, 2, passes, directory)
        one.write()
        try:
            one.run(keep)
            one.look(keep)
        except SystemExit as error:
            wrong.append(str(error))
        shutil.rmtree(one.home, ignore_errors=True)
    return wrong


def notes(bases, small):
    return [
        f"a sample is {PROCESSES} processes, and the figure of one test the median of all theirs",
        f"each process first runs {WARM} tests that take the base and no fork, so the load of "
        "the base is in none that is timed",
        f"a run keeps {FILES} failures and {BYTES >> 20} MiB at the most: at 100 MB that is one "
        "failure, so there the figure of a process is of one test",
        "no stock way of keeping a failure is measured: a suite in which each test has a copy "
        "of a file keeps its failure by not deleting it, at almost no cost",
    ]
