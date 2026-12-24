"""The plugin of pytest in the workers of pytest-xdist.

Each suite runs as a user runs it, in processes of its own: one that starts two
workers and prints, and the two. The tests of a suite wait for each other where
it matters that two run at once.
"""

import json
import os
import random
import re
import signal
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

import execnet  # It comes with xdist, which needs it.
import pytest
import xdist  # Not used: it is an error if it is not installed, and no test is skipped.

import forklite
from forklite import pytest_plugin
from forklite.pytest_plugin import _Keeper

# How long a suite may take, and a test of it wait for another.
WAIT = 90

BASE = forklite.Database().head.executescript(
    "CREATE TABLE users(id INTEGER PRIMARY KEY, name); INSERT INTO users(name) VALUES ('Augusta');"
)

# Each process says at its end what its base was and what is left of it.
CONFTEST = """
import hashlib
import json
import os
import sqlite3
import time
from pathlib import Path

import forklite
import pytest

pytest_plugins = ["forklite.pytest_plugin"]
HERE = Path(__file__).parent
WORKER = os.environ.get("PYTEST_XDIST_WORKER", "none")
WORKERS = int(os.environ.get("PYTEST_XDIST_WORKER_COUNT", "1"))

def digest(snapshot):
    path = HERE / f"dump-{WORKER}.db"
    snapshot.save(path)
    stock = sqlite3.connect(path)
    try:
        return hashlib.sha256("\\n".join(stock.iterdump()).encode()).hexdigest()
    finally:
        stock.close()

@pytest.fixture(scope="session")
def forklite_base():
    database = forklite.load(HERE / "app.db")
    before = database.stats()["live_pages"]
    first = digest(database.head)
    yield database.head
    said = [first, digest(database.head), before, database.stats()["live_forks"]]
    (HERE / f"said-{WORKER}.json").write_text(json.dumps(said))

MET = []

@pytest.fixture
def meet():
    def meet():
        # Each worker comes here as often as the others do.
        MET.append(None)
        (HERE / f"met-{len(MET)}-{WORKER}").touch()
        end = time.monotonic() + 60
        while len(list(HERE.glob(f"met-{len(MET)}-*"))) < WORKERS:
            assert time.monotonic() < end, "the other worker did not come"
            time.sleep(0.01)
    return meet
"""

FAILS = """
import os
import pytest

NAMES = "SELECT name FROM users ORDER BY id"

@pytest.mark.parametrize("number", range(2))
def test_fails(forklite_fork, meet, number):
    assert forklite_fork.query(NAMES) == [("Augusta",)]
    mine = f"{os.environ.get('PYTEST_XDIST_WORKER')} {__name__} {number}"
    forklite_fork.execute("UPDATE users SET name = ?", (mine,))
    meet()
    assert forklite_fork.query(NAMES) == [(mine,)]
    assert False
"""


def ended(process):
    """Ends a process and those it started."""
    if os.name == "nt":
        command = ["taskkill", "/T", "/F", "/PID", str(process.pid)]
        subprocess.run(command, capture_output=True, timeout=WAIT)
    else:
        os.killpg(process.pid, signal.SIGKILL)
    process.kill()
    return process.communicate(timeout=WAIT)[0]


class Suite:
    def __init__(self, path):
        self.path = path
        (path / "temp").mkdir()
        BASE.save(path / "app.db")
        self.write("conftest.py", CONFTEST)

    def write(self, name, text):
        (self.path / name).write_text(text, encoding="utf-8")

    def run(self, *arguments, plugins=("xdist",), strict=("--strict-config",)):
        """Runs the suite and gives what it printed, by lines."""
        command = [sys.executable, "-m", "pytest", "-p", "no:cacheprovider", "-W", "error"]
        command += [word for plugin in plugins for word in ("-p", plugin)]
        command += [*strict, f"--basetemp={self.path / 'temporary'}", *arguments]
        temp = str(self.path / "temp")
        env = {**os.environ, "TMPDIR": temp, "TEMP": temp, "TMP": temp}
        env = {name: value for name, value in env.items() if not name.startswith("PYTEST_")}
        env["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
        env["PYTHONIOENCODING"] = "utf-8"
        process = subprocess.Popen(
            command,
            cwd=self.path,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            encoding="utf-8",
            errors="replace",
            start_new_session=os.name != "nt",
        )
        try:
            # A worker has the same stream for its errors, so this ends when
            # the last of them has.
            output, _ = process.communicate(timeout=WAIT)
        except subprocess.TimeoutExpired:
            pytest.fail(f"the suite did not end:\n{ended(process)}")
        except BaseException:
            ended(process)
            raise
        self.code, self.output = process.returncode, output
        assert "INTERNALERROR" not in output, output
        # The files the workers write their notes to are gone.
        assert list((self.path / "temp").iterdir()) == [], output
        return output.splitlines()

    def said(self):
        """What each process said of its base."""
        return {
            path.stem.partition("-")[2]: json.loads(path.read_text())
            for path in self.path.glob("said-*.json")
        }


@pytest.fixture
def suite(tmp_path):
    return Suite(tmp_path)


def section(lines):
    """The lines of the section of the plugin, or none."""
    starts = [at for at, line in enumerate(lines) if "forklite: databases of failed" in line]
    if not starts:
        return []
    (start,) = starts
    rest = lines[start + 1 :]
    end = next(at for at, line in enumerate(rest) if line.startswith("="))
    return [line for line in rest[:end] if line]


def names(path):
    query = "SELECT name FROM users ORDER BY id"
    return [name for (name,) in forklite.load(path).head.query(query)]


DOUBT = re.compile(
    r"(.*): it is not known if this was kept\. It was only if a failure\.json below (.*) "
    "names it, is of this run and is in no other line here"
)


def whole(*directories):
    """The directory of each failure that is whole: the id of its test, and
    the names before and after."""
    found = {}
    for directory in directories:
        for path in Path(directory).iterdir():
            if (path / "failure.json").exists():
                test = json.loads((path / "failure.json").read_text())["name"]
                found[path] = test, names(path / "before.db"), names(path / "after.db")
    return found


def named(said):
    """The same directories, as the end of the run names them."""
    found = {}
    for line in said:
        test, path = line.split(": ", 1)
        assert Path(path) not in found, line
        found[Path(path)] = test
    return found


MODES = {
    "load": ["-n", "2"],
    "loadfile": ["-n", "2", "--dist", "loadfile"],
    "worksteal": ["-n", "2", "--dist", "worksteal"],
    "no workers": ["-n", "0"],
    "stops at the first": ["-n", "2", "-x"],
    "interrupted": ["-n", "2"],
    "without xdist": [],
}
# As Ctrl-C does it, in the process that prints, with a test under way.
INTERRUPTS = """
FAILED = []

def pytest_runtest_logreport(report):
    if WORKER == "none" and report.failed:
        FAILED.append(report)
        if len(FAILED) == 2:
            raise KeyboardInterrupt
"""
# To import a module that is `None` there is an error.
NO_XDIST = """
import sys
assert "xdist" not in sys.modules and "execnet" not in sys.modules
sys.modules["xdist"] = sys.modules["execnet"] = None
"""


@pytest.mark.parametrize("mode", MODES)
def test_workers_share_nothing_and_every_failure_is_named(mode, suite):
    after = {"interrupted": INTERRUPTS, "without xdist": NO_XDIST}.get(mode, "")
    suite.write("conftest.py", CONFTEST + after)
    for name in "test_one.py", "test_two.py":
        suite.write(name, FAILS)
    before = (suite.path / "app.db").read_bytes()
    plugins = () if mode == "without xdist" else ("xdist",)
    # Below pytest's directory each worker has its own, and one of a name is of all.
    asked = "--forklite-keep" if mode == "loadfile" else "--forklite-keep=kept"
    lines = suite.run(*MODES[mode], asked, plugins=plugins)

    workers = {"gw0", "gw1"} if "2" in MODES[mode] else {"none"}
    directories = [suite.path / "kept"]
    if mode == "loadfile":
        directories = [suite.path / "temporary" / f"popen-{name}" / "forklite" for name in workers]
    found = whole(*directories)
    assert named(section(lines)) == {path: test for path, (test, _, _) in found.items()}
    wrote = set()
    for test, started, (ended_with,) in found.values():
        assert started == ["Augusta"]
        worker, module, number = ended_with.split()
        assert test == f"{module}.py::test_fails[{number}]"
        wrote.add(worker.replace("None", "none"))
    assert wrote == workers
    if mode == "stops at the first":
        assert len(found) == 2 and suite.code == pytest.ExitCode.INTERRUPTED
    elif mode == "interrupted":
        assert 2 <= len(found) <= 4 and suite.code == pytest.ExitCode.INTERRUPTED
    else:
        assert len(found) == 4 and suite.code == pytest.ExitCode.TESTS_FAILED

    # One base, which each worker has whole in memory of its own.
    said = suite.said()
    assert set(said) == workers
    ((first, last, pages, forks),) = {tuple(of_one) for of_one in said.values()}
    assert (first, pages, forks) == (last, BASE.page_count, 0)
    assert (suite.path / "app.db").read_bytes() == before


def test_the_budget_is_of_each_worker(suite):
    suite.write(
        "test_it.py",
        "import pytest\n\n@pytest.mark.parametrize('number', range(21))\n"
        "def test_fails(forklite_fork, number):\n    assert False\n",
    )
    *said, last = section(suite.run("-n", "2", "--dist", "each", "--forklite-keep=kept"))
    assert last == "2 left out: a worker keeps 20 failures and 256 MiB at most"
    # Each worker runs each test, so two of them want one name.
    found = whole(suite.path / "kept")
    assert named(said) == {path: test for path, (test, _, _) in found.items()}
    tests = [f"test_it.py::test_fails[{number}]" for number in range(20)]
    assert sorted(named(said).values()) == sorted(tests * 2)


def test_what_a_worker_could_not_keep_is_told_as_that_of_a_run(suite):
    (suite.path / "file").write_bytes(b"no directory")
    suite.write(
        "test_it.py",
        "import pytest\n\n@pytest.mark.parametrize('number', range(12))\n"
        "def test_fails(forklite_fork, number):\n    assert False\n"
        "def test_closes(forklite_fork):\n    forklite_fork.close()\n    assert False\n",
    )
    *said, more = section(suite.run("-n", "2", "--dist", "each", "--forklite-keep=file"))
    assert len(said) == 20 and more == "and 6 more not kept"
    assert "test_it.py::test_closes: not kept: the test closed its fork" in said
    assert sum(": not kept: FileExistsError: " in line for line in said) == 19


# A process ends at once and runs nothing more: 9 is SIGKILL, and Windows takes
# any number for that. Each of the two workers begins with two of the tests, so
# both die, and the last one is run by a worker that took the place of one.
DIES = """
import os

def test_fails(forklite_fork):
    forklite_fork.execute("UPDATE users SET name = 'before the end'")
    assert False

def test_dies(forklite_fork):
    forklite_fork.execute("UPDATE users SET name = 'lost'")
    os.kill(os.getpid(), 9)

def test_águia(forklite_fork):
    assert False

def test_dies_as_it_is_kept(forklite_fork):
    assert False

def test_after(forklite_fork):
    assert forklite_fork.query("SELECT name FROM users") == [("Augusta",)]
    first = os.environ["PYTEST_XDIST_WORKER"] in ("gw0", "gw1")
    forklite_fork.execute("UPDATE users SET name = ?", ("first" if first else "later",))
    assert False
"""
DIES_IN_A_WRITE = """
import os
from _pytest.runner import runtestprotocol
from forklite import _writer

RENAME = os.rename

def rename(old, new):
    if "dies_as_it_is_kept" in old:
        os.kill(os.getpid(), 9)
    RENAME(old, new)

_writer.os.rename = rename

# As a plugin does that runs a test again, and reports the last attempt.
def pytest_runtest_protocol(item, nextitem):
    if item.name != "test_águia":
        return None
    for _ in range(2):
        reports = runtestprotocol(item, log=False, nextitem=nextitem)
    for report in reports:
        item.ihook.pytest_runtest_logreport(report=report)
    return True
"""


def test_a_worker_that_is_killed_takes_what_it_had_not_kept(suite):
    suite.write("conftest.py", CONFTEST + DIES_IN_A_WRITE)
    suite.write("test_it.py", DIES)
    lines = suite.run("-n", "2", "--forklite-keep=kept")
    kept = suite.path / "kept"
    *said, doubt = section(lines)
    found = whole(kept)
    assert named(said) == {path: test for path, (test, _, _) in found.items()}
    assert sorted((test, after) for test, _, (after,) in found.values()) == [
        ("test_it.py::test_after", "later"),
        ("test_it.py::test_fails", "before the end"),
        ("test_it.py::test_águia", "Augusta"),
    ]
    # The one that was being written is there in part, and not said to be kept.
    assert DOUBT.fullmatch(doubt).groups() == ("test_it.py::test_dies_as_it_is_kept", str(kept))
    (part,) = set(kept.iterdir()) - set(found)
    assert sorted(path.name for path in part.iterdir()) == [
        "after.db",
        "before.db",
        "failure.json.tmp",
    ]
    # That a worker died in a test is for xdist to say.
    assert "crashed while running 'test_it.py::test_dies'" in suite.output
    assert not any("test_dies:" in line for line in said)


def test_a_doubt_is_not_settled_by_the_failure_of_another(suite):
    suite.write("test_it.py", "def test_dies_as_it_is_kept(forklite_fork):\n    assert False\n")
    kept = suite.path / "kept"
    suite.run("-n", "1", "--forklite-keep=kept")
    earlier = whole(kept)
    assert len(earlier) == 1
    # Each of two workers fails the same test, and one dies before that is whole.
    dies = DIES_IN_A_WRITE.replace("if \"dies", "if WORKER == \"gw0\" and \"dies")
    suite.write("conftest.py", CONFTEST + dies)
    named_one, doubt = section(suite.run("-n", "2", "--dist", "each", "--forklite-keep=kept"))
    # Three directories have the id of the test. The one that is whole and that
    # no line names is of the earlier run, as the line in doubt leaves open.
    test = "test_it.py::test_dies_as_it_is_kept"
    assert DOUBT.fullmatch(doubt).groups() == (test, str(kept))
    (other,) = set(whole(kept)) - set(earlier)
    assert named([named_one]) == {other: test} and len(list(kept.iterdir())) == 3


def test_a_base_that_is_cut_short_is_an_error_in_each_worker(suite):
    data = (suite.path / "app.db").read_bytes()
    (suite.path / "app.db").write_bytes(data[: len(data) // 2])
    suite.write(
        "test_it.py",
        "import pytest\n\n@pytest.mark.parametrize('number', range(4))\n"
        "def test_it(forklite_fork, number):\n    pass\n",
    )
    lines = suite.run("-n", "2", "--forklite-keep=kept", "-rE", "-v")
    assert suite.code == pytest.ExitCode.TESTS_FAILED
    assert "4 errors in" in lines[-1] and "crashed" not in suite.output
    assert {line[:5] for line in lines if " ERROR test_it.py" in line} == {"[gw0]", "[gw1]"}
    raised = [line for line in lines if line.startswith("E ")]
    assert len(raised) == 4
    assert all("InvalidImageError: " in line and "cut short" in line for line in raised)
    assert section(lines) == [] and not (suite.path / "kept").exists()


def test_what_the_end_of_the_run_could_not_name_is_refused(suite):
    # A plugin that a test module names is not in the process that prints.
    (suite.path / "conftest.py").unlink()
    suite.write("pytest.ini", "[pytest]\nforklite_keep = kept\n")
    suite.write(
        "test_it.py",
        'pytest_plugins = ["forklite.pytest_plugin"]\n\ndef test_it():\n    pass\n',
    )
    suite.run("-n", "1", "-W", "default", strict=())
    assert "name forklite.pytest_plugin in the top conftest.py" in suite.output
    assert suite.code != pytest.ExitCode.OK

    # A worker that is reached through another process may be on any machine.
    there = ["--dist", "load", "--px", "id=other//popen", "--tx", "popen//via=other"]
    suite.run(*there, plugins=("xdist", "forklite.pytest_plugin"))
    assert "ERROR: forklite keeps the failures of workers of this machine" in suite.output
    assert suite.code == pytest.ExitCode.USAGE_ERROR
    assert not (suite.path / "kept").exists()


@pytest.mark.parametrize("spec", ["socket=192.0.2.1:8888", "ssh=there", "popen//via=other"])
def test_a_worker_that_may_be_elsewhere_is_refused(spec, tmp_path):
    # As xdist calls it, with nobody there.
    def node(spec):
        return SimpleNamespace(
            gateway=SimpleNamespace(spec=execnet.XSpec(spec)), workerinput={}
        )

    keeper, here = _Keeper(tmp_path), node("popen//python=other")
    with pytest.raises(pytest.UsageError, match="of workers of this machine"):
        keeper.pytest_configure_node(node(spec))
    keeper.pytest_configure_node(here)
    keeper.pytest_unconfigure()
    assert list(here.workerinput.values()) == keeper._workers != []


# The disk is full as the worker writes its notes with these numbers, each of
# which is there in part, and has room again after.
FULL = """
import errno

NOTES = []

class Full:
    def __init__(self, *args, **options):
        self.file = open(*args, **options)
    def __enter__(self):
        return self
    def __exit__(self, *error):
        self.file.close()
    def write(self, text):
        NOTES.append(text)
        if len(NOTES) in {numbers}:
            self.file.write(text[:20])
            self.file.flush()
            raise OSError(errno.ENOSPC, "no room")
        self.file.write(text)

def pytest_sessionstart():
    if WORKER != "none":
        forklite.pytest_plugin.open = Full
"""


def test_notes_that_were_cut_hide_no_failure(suite):
    # The end of the first of four, and the beginning of the third.
    suite.write("conftest.py", CONFTEST + FULL.replace("{numbers}", "(2, 5)"))
    suite.write(
        "test_it.py",
        "import pytest\n\n@pytest.mark.parametrize('number', range(4))\n"
        "def test_fails(forklite_fork, number):\n    assert False\n",
    )
    said = section(suite.run("-n", "1", "--forklite-keep=kept"))
    assert suite.code == pytest.ExitCode.TESTS_FAILED
    found = {path: test for path, (test, _, _) in whole(suite.path / "kept").items()}
    assert sorted(found.values()) == [f"test_it.py::test_fails[{number}]" for number in range(4)]
    (doubt,) = (line for line in said if DOUBT.fullmatch(line))
    said.remove(doubt)
    first = suite.path / "kept" / "test_it_py_test_fails_0"
    assert DOUBT.fullmatch(doubt).groups() == (found.pop(first), str(suite.path / "kept"))
    assert named(said) == found


class Disk:
    """A worker, whose writes of a note can stop after some characters. A
    failure is on the disk once `write_failure` says so."""

    def __init__(self, path, stops):
        self.stops, self.lengths = stops, []
        self.whole, self.kept, self.others = set(), {}, set()
        self.keeper = _Keeper(path / "kept", path / "notes")
        self.keeper._writer = self
        self.notes = b""  # what is in the file

    def open(self, _path, mode, encoding, newline):
        assert (mode, newline) == ("a", "\n")
        self.encoding = encoding
        return self

    def __enter__(self):
        return self

    def __exit__(self, *_error):
        pass

    def write(self, text):
        stop = self.stops.get(len(self.lengths), len(text))
        self.lengths.append(len(text))
        self.notes += text[:stop].encode(self.encoding)
        # All but the end of the line, or that too.
        if stop >= len(text) - 1:
            self.whole.add(json.loads(text)[2])
        if stop < len(text):
            raise OSError("no room")

    def write_failure(self, name, _before, after, told, _note):
        if after == "fails":
            raise ValueError("why")
        if after != "left out":
            self.kept[name] = str(self.keeper._directory / str(len(self.kept)))
            told.append(os.path.join(self.kept[name], "failure.json"))


def the_end(*notes):
    """The lines a process prints that started workers with these notes."""
    keeper, lines = _Keeper("kept"), []
    keeper._workers = notes
    keeper.pytest_terminal_summary(SimpleNamespace(write_line=lines.append, section=str))
    return lines


# With what no codec of a file takes as it is, and the end of a line.
TESTS = [
    ("test_one[é]", "kept"),
    ("test_two[\udcff]", "fails"),
    ("test_three[\n]", "kept"),
    ("test_four", "left out"),
    ("test_five[🦊]", "kept"),
]


def held(path, stops, monkeypatch):
    """Runs a worker with these stops, holds the end of the run to its disk and
    gives how long each note was."""
    disk = Disk(path, stops)
    with monkeypatch.context() as patch:
        patch.setattr(pytest_plugin, "open", disk.open, raising=False)
        for name, end in TESTS:
            disk.keeper._keep(name, (None, end, None))
    (path / "notes").write_bytes(disk.notes)
    lines = the_end(path / "notes")
    said = {name for name in disk.kept if f"{name}: {disk.kept[name]}" in lines}
    doubts = {name for name, _ in TESTS if any(line.startswith(f"{name}: it is") for line in lines)}
    assert not said & doubts, stops
    # Each is named or in doubt, unless not one note of it is there.
    assert set(disk.kept) & disk.whole == (said | doubts) & set(disk.kept), stops
    if not stops:
        assert said == set(disk.kept) and not doubts and len(lines) == 5
    return disk.lengths


def test_the_end_holds_with_notes_that_stop_at_any_place(tmp_path, monkeypatch):
    lengths = held(tmp_path, {}, monkeypatch)
    assert len(lengths) == 10
    for number, length in enumerate(lengths):
        for stop in range(length):
            held(tmp_path, {number: stop}, monkeypatch)
    # And several of them, drawn with a seed, so that a failure is there again.
    draw = random.Random(21)
    for _ in range(300):
        stopped = draw.sample(range(len(lengths)), draw.randint(2, len(lengths)))
        held(tmp_path, {number: draw.randrange(lengths[number]) for number in stopped}, monkeypatch)


def test_a_doubt_is_of_one_failure_and_not_of_its_test(tmp_path, monkeypatch):
    # One worker fails a test twice, and has no second note of the first time.
    disk = Disk(tmp_path, {1: 5})
    monkeypatch.setattr(pytest_plugin, "open", disk.open, raising=False)
    for _ in range(2):
        disk.keeper._keep("test", (None, "kept", None))
    monkeypatch.undo()
    (tmp_path / "notes").write_bytes(disk.notes)
    kept = tmp_path / "kept"
    named_one, doubt = the_end(tmp_path / "notes")
    assert named_one == f"test: {kept / '1'}"
    assert DOUBT.fullmatch(doubt).groups() == ("test", str(kept))


def test_the_end_takes_any_file_for_notes(tmp_path):
    draw, notes = random.Random(21), tmp_path / "notes"
    parts = [b"\n", b"[", b"]", b",", b"1", b'"begun"', b'"kept"', b'"left out"', b"null", b"{}"]
    parts += [b"\xff", b"\0", b'[1, "kept", "test", "there"]', b'[[], "kept", "test", "there"]']
    parts += [b'[1, {}, "test", "there"]', b'{"1": 1, "2": 2, "3": 3, "4": 4}', b"[" * 100_000]
    for _ in range(200):
        notes.write_bytes(b"".join(draw.choices(parts, k=draw.randint(0, 20))))
        the_end(notes)
    assert the_end(tmp_path / "not there") == []
    # A directory is no file that can be read.
    ((line,), kept) = the_end(tmp_path), tmp_path / "kept"
    assert line.startswith("what a worker kept is not known: ")
    # A worker that can write no note keeps what it can all the same.
    keeper = _Keeper(kept, tmp_path / "not there" / "notes")
    keeper._keep("test", (BASE, BASE, None))
    assert set(whole(kept)) == {kept / "test"}
