"""What a whole suite costs that pytest runs, by the way its tests get their state.

A suite is a directory with a conftest.py and files of fifty tests, made here from
the ways and the tests of ways.py. pytest runs it in a process of its own. The time
of that process is taken from outside, and the rest is what pytest's reports say.

A test compares what it read with what the same statements read on a copy of the base
of its own. After the last test comes a look at one more state, which is asked for the
schema, for the number of rows and the two sums of each table, and to refuse a row
without its parent. So what is found of a leak is what changes one of these, or a row
that a later test reads. A change of a text that no test reads is not found. The time
of the look is taken off that of the process.

Before anything is timed each conftest.py runs six tests under pytest on the smallest
base, and those compare dumps of all of it, as checker.py does.
"""

import importlib.metadata
import itertools
import json
import os
import pickle
import shutil
import sqlite3
import statistics
import subprocess
import sys
from dataclasses import dataclass, field
from functools import cache
from pathlib import Path
from time import perf_counter_ns as now

import checker
import suite_reports
import ways
from bases import Shape
from rounds import Cell

HERE = Path(__file__).resolve().parent
TESTS = 1_000  # in a suite, and in a trial
A_FEW = 100
IN_A_FILE = 50
TRIED = 10  # tests of a suite that are run to guess how long it takes
BETWEEN = 0.0004  # seconds, about what pytest takes for a test outside its three phases
LIMIT = 900  # seconds a suite may take
NUMBERS = itertools.count(1)  # of the directories

# --- how a suite gives its tests their state


@dataclass(frozen=True)
class Given:
    name: str
    conftest: str
    takes: str = "db"  # the fixture a test asks for
    db: str = "db"  # and what the test makes of it
    cannot: dict = field(default_factory=dict, hash=False)


OF_A_WAY = """\
import pytest
from suite_data import BASE, TEST

from {module} import {way} as Way


@pytest.fixture(scope="session")
def way({asks}):
    way = Way(BASE, TEST, {directory})
    yield way
    way.end()


@pytest.fixture
def db(way):
    db = way.open()
    yield db
    way.close(db)
"""

OF_THE_PLUGIN = """\
import forklite
import pytest
from suite_data import BASE

pytest_plugins = ["forklite.pytest_plugin"]


@pytest.fixture(scope="session")
def forklite_base():
    return forklite.load(BASE.path).head
"""


def of(way, name=None):
    """The state and the base of a way as two fixtures, one of each test and one of
    the session. Only a copy of a file asks for a directory, which takes time to make."""
    files = issubclass(way, ways.CopyOfFile)
    text = OF_A_WAY.format(
        module=way.__module__,
        way=way.__qualname__,
        asks="tmp_path_factory" if files else "",
        directory='tmp_path_factory.mktemp("states")' if files else "None",
    )
    return Given(name or way.name, text, cannot=way.cannot)


ALONE = Given("no database, pytest alone", "", takes="")
# Every suite below imports all of ways.py, whichever way it uses.
IMPORTS = Given("no database, the imports of the others", "import suite_data\n", takes="")
PLUGIN = Given(
    "forklite, a fork, by its plugin",
    OF_THE_PLUGIN,
    takes="forklite_fork",
    db="OnFork(forklite_fork)",
    cannot=ways.AFork.cannot,
)
# Beside the plugin, for what it adds to a fork.
BY_HAND = of(ways.AFork, "forklite, a fork, by a fixture written by hand")
WAYS = [given for way in ways.WAYS for given in ([PLUGIN] if way is ways.AFork else [of(way)])]

# --- the files of a suite

DATA = '''\
import pickle
from pathlib import Path

HERE = Path(__file__).parent
BASE, TEST, JOBS, ANSWERS, FOUND, LEFT = pickle.loads((HERE / "data.pickle").read_bytes())


def work():
    """A few milliseconds of Python, which wait on nothing."""
    total = 0
    for number in range(150_000):
        total = (total * 31 + number) % 1_000_003
    return total
'''

HEAD = """\
from suite_data import ANSWERS, JOBS, TEST, work

from ways import TESTS, OnFork

run = TESTS[TEST].run
"""

HEAD_OF_DUMPS = """\
from checker import dump
from suite_data import FOUND, LEFT
"""

# It imports as it runs, so that its imports are in no suite's time.
LOOK = """\
def test_look({takes}):
    import pickle

    from checker import glance, refuses_an_orphan
    from suite_data import BASE, HERE
    from ways import OnFork

    db = {db}
    assert glance(db.rows, BASE) == pickle.loads((HERE / "look.pickle").read_bytes())
    assert refuses_an_orphan(db)
"""


def body(given, name, number, work, dumps):
    """What a test does, as lines of Python."""
    last = ["work()"] if work else []
    if not given.takes or name == "nothing":
        return last or ["pass"]
    lines = [f"db = {given.db}"] if given.db != "db" else []
    lines.append(f"assert run(db, JOBS[{number}]) == ANSWERS[{number}]")
    if dumps:
        lines.insert(-1, "assert dump(db.rows) == FOUND")
        if ways.TESTS[name].commits:
            lines.append("db.drop_open()")
        lines.append(f"assert dump(db.rows) == LEFT[{number}]")
    return lines + last


@cache
def expected(base, name, count):
    """The jobs of the tests, and what each should answer: each on a copy of its own,
    in memory, as many copies of a file would be much to write."""
    made, test, answers = ways.jobs(base, count, f"suite {name}"), ways.TESTS[name], []
    image = base.path.read_bytes()
    for job in made:
        conn = sqlite3.connect(":memory:", isolation_level=None)
        conn.deserialize(image)
        for sql, params in test.writes(job):
            conn.execute(sql, params)
        asked = test.answer(job)
        answers.append(conn.execute(*asked).fetchall() if asked else None)
        conn.close()
    return made, answers


glance_at = cache(checker.glance_at)


def write(home, base, given, name, data, files, each, work=False, dumps=False):
    """Makes the suite in the directory `home`: `files` files of `each` tests."""
    home.mkdir()
    (home / "pytest.ini").write_text("[pytest]\n")  # the root of it, whatever is above
    (home / "suite_data.py").write_text(DATA)
    (home / "data.pickle").write_bytes(pickle.dumps((base, name, *data)))
    if given.conftest:
        (home / "conftest.py").write_text(given.conftest)
    if given.takes:
        (home / "look.pickle").write_bytes(pickle.dumps(glance_at(base)))
        (home / "test_look.py").write_text(LOOK.format(takes=given.takes, db=given.db))
    bodies = [body(given, name, number, work, dumps) for number in range(each)]
    text = "" if bodies[0] == ["pass"] else HEAD
    text = HEAD_OF_DUMPS + text if dumps else text
    for number, lines in enumerate(bodies):
        inside = "".join(f"    {line}\n" for line in lines)
        text += f"\n\ndef test_{number:02}({given.takes}):\n{inside}"
    for number in range(files):
        (home / f"test_{number:02}.py").write_text(text.lstrip())


class SuiteFailed(Exception):
    """Something did not pass, or pytest ran another number of tests."""


def run(home, count, workers=0, few=False):
    """Runs the suite of `count` tests and returns the nanoseconds of the process,
    without those of the look, and what the reports said. With `few` pytest collects
    all of them and runs the first ones. `workers` are those of pytest-xdist, which is
    not loaded for 0; they look at one time, so the longest look is taken off."""
    said, states = home / "reports.json", home / "temporary"
    said.unlink(missing_ok=True)
    env = {name: value for name, value in os.environ.items() if not name.startswith("PYTEST_")}
    env.pop("PYTHONDONTWRITEBYTECODE", None)
    # No plugin that happens to be installed, such as that of Hypothesis.
    env |= {"PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1", "PYTHONPATH": str(HERE)}
    env[suite_reports.FILE] = str(said)
    if few:
        count = TRIED
        env[suite_reports.FEW] = str(count)
    command = [sys.executable, "-m", "pytest", "-q", "-p", "suite_reports"]
    command.append(f"--basetemp={states}")
    if workers:
        command += ["-p", "xdist", "-n", str(workers)]
    # What pytest prints has directories in it, and nobody reads it here.
    quiet = dict.fromkeys(["stdin", "stdout", "stderr"], subprocess.DEVNULL)
    start = now()
    try:
        code = subprocess.run(command, cwd=home, env=env, timeout=LIMIT, **quiet).returncode
    except subprocess.TimeoutExpired:
        raise SuiteFailed(f"it did not end in {LIMIT} s") from None
    took = now() - start
    shutil.rmtree(states, ignore_errors=True)
    if not said.exists():
        raise SuiteFailed(f"pytest ended with {code} and no report")
    found = json.loads(said.read_text(encoding="utf-8"))
    bad, ran, looks = found["not_passed"], len(found["took"]["call"]), found["looks"]
    if bad:
        raise SuiteFailed(f"{len(bad)} of {count} tests did not pass, the first {bad[0]}")
    if code or ran != count:
        raise SuiteFailed(f"pytest ended with {code} after {ran} of {count} tests")
    processes = workers or 1
    if found["lost"]:
        raise SuiteFailed(f"{len(found['lost'])} workers died, the first {found['lost'][0]}")
    if len(found["first"]) != processes:
        raise SuiteFailed(f"{len(found['first'])} processes ran tests, and not {processes}")
    if (home / "test_look.py").exists():
        if len(looks) != processes:
            raise SuiteFailed(f"{len(looks)} looks at the end, and not {processes}")
        if not all(look["passed"] for look in looks):
            raise SuiteFailed("the look at the end found another base, or no foreign keys")
        took -= max(look["ns"] for look in looks)
    return took, found


# --- the check of each conftest.py


@cache
def check(given, base, directory):
    """Six tests under pytest, that find the base and leave what their twins leave, by
    the dumps of the checker, and the look."""
    name = "write" if "commit" in given.cannot else "commit"
    made = ways.jobs(base, 3, f"check of suites {name}")
    twins = [checker.twin(base, ways.TESTS[name], job, directory) for job in made]
    _, found = checker.twin(base, ways.TESTS["nothing"], made[0], directory)
    home = Path(directory) / f"check-{next(NUMBERS)}"
    answers, left = zip(*twins)
    write(home, base, given, name, (made, answers, found, left), 2, 3, dumps=True)
    run(home, 6)


def held(givens, store, directory):
    """Ends the run if the `check` of one of these finds something. It is of one kind of
    test and of one base: the ways themselves are held by checker.py."""
    base = store(Shape(1))
    for given in givens:
        if given.takes:
            try:
                check(given, base, directory)
            except SuiteFailed as why:
                sys.exit(f"{given.name}: {why}: nothing is timed")


# --- the cells

FIGURES = {
    "the whole process": "time",
    "tests a second": "/s",
    "setup of the first test, where the base is loaded": "time",
    "setup, p50 of a test": "time",
    "call, p50 of a test": "time",
    "teardown, p50 of a test": "time",
    "setup, call and teardown of all tests": "time",
}


def medians(found):
    return [statistics.median(found["took"][when]) for when in ("setup", "call", "teardown")]


def figures(count, took, found):
    phases = found["took"]
    seconds = [max(found["first"].values()), *medians(found), sum(map(sum, phases.values()))]
    return (took, count / (took / 1e9), *(s * 1e9 for s in seconds))


def cell(group, base, given, name, count, directory, *, name_of_cell="", not_run="",
         workers=0, work=False, told=FIGURES, figures=figures):
    """One suite. It is written when it is first tried and stays, so that what pytest
    compiles of it is compiled before a round."""
    homes = []

    def home():
        if not homes:
            made, answers = expected(base, name, IN_A_FILE)
            homes.append(Path(directory) / f"suite-{next(NUMBERS)}")
            data = (made, answers, None, None)
            write(homes[0], base, given, name, data, count // IN_A_FILE, IN_A_FILE, work)
        return homes[0]

    def guess():
        took, found = run(home(), count, workers, few=True)
        rest = (count - TRIED) * (sum(medians(found)) + BETWEEN)
        return took / 1e9 + rest / (workers or 1)

    def open_():
        suite = home()
        return (lambda i: figures(count, *run(suite, count, workers))), lambda: None

    copied = base.bytes if given.name == ways.CopyOfFile.name else 0
    if name in given.cannot:
        not_run = f"cannot: {given.cannot[name]}"
    return Cell(
        group,
        name_of_cell or given.name,
        open_,
        figures=tuple(told),
        unit=tuple(told.values()),
        not_run=not_run,
        guess=guess,
        # A state for each test and one for the look.
        copies=lambda samples: ((count if samples else TRIED) + 1) * copied,
    )


def left_out(given, name, shape, count):
    """Why a suite is not run that could be, or nothing."""
    if given.name == ways.WrittenAgain.name and shape.mb > 1 and name != "nothing":
        return "not run, to keep the run short: see 1 MB, and nothing in the tests"
    if given.name == ways.CopyOfFile.name and shape.mb > 10:
        return f"not run: {count} copies are {count * shape.mb / 1000:.0f} GB written to the disk"
    if given.name == ways.CopyOfFile.name and shape.mb > 1 and name in ("read", "write"):
        return "not run, to write less to the disk: see the commit, and nothing in the tests"
    return ""


def cells(bases, directory, small):
    """The suites with nothing in their tests come first: they are the floor under
    the others. Then what the test does is moved on one base, and then the size, for
    a test that commits. The test with a second connection is on the smallest base,
    where each way that can run it is timed."""
    least, middle = Shape(1), Shape(1 if small else 10)
    count = A_FEW if small else TESTS
    held([*WAYS, BY_HAND], bases, directory)
    plan = []
    for name in ["nothing", "read", "write", "commit"]:
        floor = [ALONE, IMPORTS] if name == "nothing" else []
        plan += [(middle, name, given) for given in [*floor, *WAYS, BY_HAND]]
    for shape in [] if small else [least, Shape(100)]:
        plan += [(shape, "commit", given) for given in WAYS]
    plan += [(least, "second", given) for given in WAYS]
    made = []
    for shape, name, given in plan:
        group = f"{count} tests, {shape}: {ways.TESTS[name].what}"
        why = left_out(given, name, shape, count)
        made.append(cell(group, bases(shape), given, name, count, directory, not_run=why))
    return made


def versions(*names):
    return ", ".join(f"{name} {importlib.metadata.version(name)}" for name in names)


CHECKED = "each conftest.py ran six tests under pytest first, held to dumps of the 1 MB base"


def notes(bases, small):
    return [
        versions("pytest"),
        CHECKED,
        f"{A_FEW if small else TESTS} tests in a suite, in files of {IN_A_FILE}",
        "the time of the look after the last test is taken off that of the process",
        "every suite but `pytest alone` imports all the ways, forklite among them",
        "a suite whose tests are not empty also reads the rows they should answer; one with "
        "nothing in its tests does not, and the difference of the two has that in it",
        "take one suite from another in the time of the process: tests a second do not subtract",
        "a write committed twice and a change of the schema are in no suite, but in the loop",
    ]
