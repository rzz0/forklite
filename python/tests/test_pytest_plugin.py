"""The plugin of pytest, in suites that name it as a user does.

Each suite runs in a process of its own. That is slow, so one suite has many
cases, and what it is to leave is one table.
"""

import inspect
import json
import re
import subprocess
import sys
from pathlib import Path

import pytest

import forklite
from forklite import env

pytest_plugins = ["pytester"]

BASE = forklite.Database().head.executescript(
    "CREATE TABLE users(id INTEGER PRIMARY KEY, name); INSERT INTO users(name) VALUES ('Augusta');"
)
ROLLED_BACK = "A transaction was open when the test ended. It was rolled back."

# The database and what is alive in it as each test begins and at the end. What
# pytest shows of a failed test holds what the fixtures of that test gave until
# the collector of cycles runs, so a suite that makes a base for a test has to
# have it run, and no other has.
CONFTEST = """
import gc
import json
import sys
import forklite
import pytest
from _pytest.runner import runtestprotocol

pytest_plugins = ["forklite.pytest_plugin"]
DATABASE = forklite.load({app!r})
ALIVE = []

def alive():
    if {collects}:
        sys.last_exc = sys.last_value = sys.last_traceback = None
        gc.collect()
    stats = DATABASE.stats()
    ALIVE.append([stats["live_forks"], stats["live_pages"]])

def pytest_runtest_logstart():
    alive()

# As a plugin does that runs a test again, and reports the last attempt.
def pytest_runtest_protocol(item, nextitem):
    if item.name != "test_again":
        return None
    for _ in range(2):
        reports = runtestprotocol(item, log=False, nextitem=nextitem)
    for report in reports:
        item.ihook.pytest_runtest_logreport(report=report)
    return True

def pytest_unconfigure():
    alive()
    with open({alive!r}, "w") as out:
        json.dump(ALIVE, out)

@pytest.fixture(scope="session")
def forklite_base():
    return DATABASE.head
"""
FAILS = """
import pytest

@pytest.mark.parametrize("number", range({count}))
def test_fails(forklite_fork, number):
    forklite_fork.execute("UPDATE users SET name = ?", (number,))
    assert False
"""


@pytest.fixture(autouse=True)
def alone(monkeypatch):
    """Pytest starts in half the time without the plugins that are installed."""
    monkeypatch.setenv("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")


@pytest.fixture
def suite(pytester):
    """Runs a suite: `suite(source, *arguments)`. No fork and no page of a test
    is to be there when the next one begins."""
    app, alive = pytester.path / "app.db", pytester.path / "alive.json"
    BASE.save(app)

    def run(source, *arguments, collects=False, stdin=b""):
        conftest = CONFTEST.format(app=str(app), alive=str(alive), collects=collects)
        (pytester.path / "conftest.py").write_text(conftest, encoding="utf-8")
        path = pytester.path / "test_it.py"
        path.write_text(source, encoding="utf-8")
        command = [sys.executable, "-m", "pytest", f"--basetemp={pytester.path / 'temporary'}"]
        command += ["-p", "no:cacheprovider", "-W", "error", "--strict-config", path]
        result = pytester.run(*command, *arguments, stdin=stdin)
        result.stdout.no_fnmatch_line("*INTERNALERROR*")
        states = json.loads(alive.read_text())
        assert states == [states[0]] * len(states) and states[0][0] == 0
        return result

    return run


def names(path):
    database = forklite.load(path)
    return [name for (name,) in database.head.query("SELECT name FROM users ORDER BY id")]


def kept(directory):
    """By the test: the names before and after, and the note."""
    found = {}
    for path in Path(directory).iterdir():
        said = json.loads((path / "failure.json").read_text())
        states = names(path / "before.db"), names(path / "after.db")
        test = said["name"].partition("::")[2]
        assert test not in found and said["name"].startswith("test_it.py::")
        found[test] = (*states, said["note"])
    return found


def summary(result):
    """The lines of the section of the plugin, or none."""
    lines = iter(result.outlines)
    for line in lines:
        if "forklite: databases of failed tests" in line:
            break
    said = []
    for line in lines:
        if line.startswith("="):
            break
        if line:  # one with nothing comes before the word of an interrupt
            said.append(line)
    return said


EVERY_WAY = """
import forklite
import pytest
from hypothesis import given, strategies as st

NAMES = "SELECT name FROM users ORDER BY id"
BASE = [("Augusta",)]

def write(fork, name="Ada"):
    assert fork.query(NAMES) == BASE
    fork.execute("UPDATE users SET name = ?", (name,))

@pytest.mark.parametrize("name", ["one", "two", "one again"])
def test_passes(forklite_fork, name):
    write(forklite_fork, name)

def test_fails(forklite_fork):
    write(forklite_fork)
    assert False

@pytest.mark.parametrize("name", ["a/b", "a:b"])
def test_fails_for_each(forklite_fork, name):
    write(forklite_fork, name)
    assert False

def test_fails_with_no_fork():
    assert False

def test_skips(forklite_fork):
    write(forklite_fork)
    pytest.skip()

@pytest.mark.xfail
def test_xfails(forklite_fork):
    write(forklite_fork)
    assert False

@pytest.mark.xfail
def test_xpasses(forklite_fork):
    write(forklite_fork)

@pytest.mark.xfail(strict=True)
def test_xpasses_strictly(forklite_fork):
    write(forklite_fork)

@pytest.fixture
def broken():
    raise ValueError

def test_setup_before_the_fork(broken, forklite_fork):
    pass

ATTEMPTS = []

@pytest.fixture
def breaks_the_second_time():
    ATTEMPTS.append(None)
    assert len(ATTEMPTS) == 1

def test_again(breaks_the_second_time, forklite_fork):
    write(forklite_fork)
    assert False

@pytest.fixture
def writes_and_fails(forklite_fork):
    write(forklite_fork)
    raise ValueError

def test_setup_after_the_fork(writes_and_fails):
    pass

@pytest.fixture
def fails_at_the_end():
    yield
    raise ValueError

@pytest.fixture
def fails_first_at_the_end(forklite_fork):
    yield
    forklite_fork.execute("INSERT INTO users(name) VALUES ('at the end')")
    raise ValueError

def test_teardown_after_the_fork(fails_at_the_end, forklite_fork):
    write(forklite_fork)

def test_teardown_before_the_fork(forklite_fork, fails_first_at_the_end):
    write(forklite_fork)

def test_open_transaction(forklite_fork):
    write(forklite_fork)
    forklite_fork.executescript("BEGIN; SAVEPOINT s; DELETE FROM users;")
    assert False

def test_open_transaction_that_wrote_nothing(forklite_fork):
    write(forklite_fork)
    forklite_fork.execute("BEGIN IMMEDIATE")
    assert False

def test_open_transaction_that_only_read(forklite_fork):
    forklite_fork.execute("BEGIN")
    write_nothing = forklite_fork.query(NAMES)
    assert not write_nothing

def test_open_transaction_and_passes(forklite_fork):
    forklite_fork.executescript("BEGIN; DELETE FROM users;")

def test_closes(forklite_fork):
    forklite_fork.close()
    assert False

def test_closes_and_passes(forklite_fork):
    forklite_fork.close()

@pytest.fixture
def seeded(forklite_fork):
    write(forklite_fork, "seeded")
    return forklite_fork

def test_seeded(seeded):
    seeded.execute("INSERT INTO users(name) VALUES ('Ada')")
    assert False

@given(st.integers(0, 9))
def test_each_example(forklite_base, number):
    with forklite_base.fork() as fork:
        write(fork, number)

@given(st.none())
def test_each_example_on_one_fork(forklite_fork, nothing):
    pass
"""


def test_what_is_kept_is_what_pytest_reports_as_failed(suite, pytester, monkeypatch):
    # Hypothesis tells by its own plugin that a fixture is made once for a test.
    monkeypatch.delenv("PYTEST_DISABLE_PLUGIN_AUTOLOAD")
    result = suite(EVERY_WAY, "--forklite-keep")
    result.assert_outcomes(passed=8, failed=11, errors=5, skipped=1, xfailed=1, xpassed=1)
    base, ada = ["Augusta"], ["Ada"]
    directory = pytester.path / "temporary" / "forklite"
    found = kept(directory)
    assert found == {
        "test_fails": (base, ada, None),
        "test_fails_for_each[a/b]": (base, ["a/b"], None),
        "test_fails_for_each[a:b]": (base, ["a:b"], None),
        "test_xpasses_strictly": (base, ada, None),
        "test_setup_after_the_fork": (base, ada, None),
        "test_teardown_after_the_fork": (base, ada, None),
        "test_teardown_before_the_fork": (base, ["Ada", "at the end"], None),
        "test_open_transaction": (base, ada, ROLLED_BACK),
        "test_open_transaction_that_wrote_nothing": (base, ada, ROLLED_BACK),
        "test_open_transaction_that_only_read": (base, base, None),
        "test_seeded": (base, ["seeded", "Ada"], None),
        "test_each_example_on_one_fork": (base, base, None),
    }
    # Each path is said, in the order of the tests, and what has none.
    said = summary(result)
    assert said.pop() == "test_it.py::test_closes: not kept: the test closed its fork"
    assert {line.split(": ", 1)[0].partition("::")[2] for line in said} == set(found)
    assert {Path(line.split(": ", 1)[1]) for line in said} == set(directory.iterdir())
    assert said[0] == f"test_it.py::test_fails: {directory / 'test_it_py_test_fails'}"


STOPS = """
import pytest

def test_fails(forklite_fork):
    forklite_fork.execute("DELETE FROM users")
    assert False

class TestAnotherBase:
    @pytest.fixture(params=["x", "y"])
    def forklite_base(self, forklite_base, request):
        return forklite_base.execute("UPDATE users SET name = ?", (request.param,))

    def test_fails(self, forklite_fork):
        forklite_fork.execute("DELETE FROM users")
        assert False

def test_is_interrupted(forklite_fork):
    forklite_fork.execute("DELETE FROM users")
    raise KeyboardInterrupt

def test_is_not_reached(forklite_fork):
    pass
"""


def test_an_interrupted_run_keeps_what_had_failed(suite, pytester):
    # The command line comes before the file. The plugin is named twice, which
    # is once for pytest.
    (pytester.path / "pytest.ini").write_text("[pytest]\nforklite_keep = other\n")
    named = "-p", "forklite.pytest_plugin"
    result = suite(STOPS, *named, "--forklite-keep=kept", collects=True)
    assert result.ret == pytest.ExitCode.INTERRUPTED
    assert kept("kept") == {
        "test_fails": (["Augusta"], [], None),
        "TestAnotherBase::test_fails[x]": (["x"], [], None),
        "TestAnotherBase::test_fails[y]": (["y"], [], None),
    }
    assert len(summary(result)) == 3 and not (pytester.path / "other").exists()


STOPPED = """
import pytest

@pytest.fixture
def ends(forklite_fork):
    yield
    {ends}

def test_fails(ends, forklite_fork):
    forklite_fork.execute("DELETE FROM users")
    assert False
"""


@pytest.mark.parametrize(
    ("arguments", "ends"), [(["--pdb"], "pass"), ([], "raise KeyboardInterrupt")]
)
def test_a_failure_whose_test_did_not_end_is_told(arguments, ends, suite, pytester):
    # The debugger comes once the failure is reported, and is left with `q`.
    source = STOPPED.format(ends=ends)
    result = suite(source, "--forklite-keep=kept", *arguments, stdin=b"q\n")
    assert result.ret == pytest.ExitCode.INTERRUPTED
    assert summary(result) == [
        "test_it.py::test_fails: not kept: the fork was not closed when the test ended"
    ]
    assert not (pytester.path / "kept").exists()


def test_a_second_run_replaces_nothing_of_the_first(suite, pytester, monkeypatch):
    # From a directory below: a path of the command line is from there, and one
    # of the configuration file from where that is.
    (pytester.path / "below").mkdir()
    monkeypatch.chdir(pytester.path / "below")
    source = FAILS.format(count=2)
    suite(source, "--forklite-keep=../kept", "-x").assert_outcomes(failed=1)
    (first,) = (pytester.path / "kept").iterdir()
    before = {path.name: path.read_bytes() for path in first.iterdir()}
    assert kept(pytester.path / "kept") == {"test_fails[0]": (["Augusta"], [0], None)}
    (pytester.path / "pytest.ini").write_text("[pytest]\nforklite_keep = kept\n")
    suite(source, "-x").assert_outcomes(failed=1)
    assert {path.name: path.read_bytes() for path in first.iterdir()} == before
    assert {path.name for path in (pytester.path / "kept").iterdir()} == {
        first.name,
        f"{first.name}-2",
    }


def test_a_write_that_fails_is_told_at_the_end_and_changes_no_report(suite, pytester):
    (pytester.path / "file").write_bytes(b"no directory")
    result = suite(FAILS.format(count=22), "--forklite-keep=file")
    result.assert_outcomes(failed=22)
    assert result.ret == pytest.ExitCode.TESTS_FAILED
    *said, more = summary(result)
    assert more == "and 2 more not kept" and len(said) == 20
    for number, line in enumerate(said):
        assert line.startswith(f"test_it.py::test_fails[{number}]: not kept: FileExistsError: ")
    assert (pytester.path / "file").read_bytes() == b"no directory"


def test_no_more_is_kept_than_a_keep_would(suite, pytester):
    # A line with nothing in the file asks for it, below pytest's directory.
    (pytester.path / "pytest.ini").write_text("[pytest]\nforklite_keep =\n")
    result = suite(FAILS.format(count=22))
    result.assert_outcomes(failed=22)
    found = kept(pytester.path / "temporary" / "forklite")
    assert set(found) == {f"test_fails[{number}]" for number in range(20)}
    said = summary(result)
    assert len(said) == 21
    assert said[-1] == "2 left out: a run keeps 20 failures and 256 MiB at most"
    from forklite import pytest_plugin

    limits = inspect.signature(env.Keep).parameters
    assert pytest_plugin._MAX_FILES == limits["max_files"].default
    assert pytest_plugin._MAX_BYTES == limits["max_bytes"].default


def test_a_failure_that_was_written_is_kept_whatever_came_after(tmp_path):
    from forklite.pytest_plugin import _Keeper

    class Interrupted:
        """As a write that another thread sends an exception as it ends."""

        def write_failure(self, _name, _before, _after, told, _note):
            told.append(str(tmp_path / "test" / "failure.json"))
            raise ValueError

    keeper = _Keeper(tmp_path)
    keeper._writer = Interrupted()
    keeper._keep("test", (BASE, BASE, None))
    assert keeper._ends == {
        "kept": [("test", str(tmp_path / "test"))],
        "not kept": [],
        "left out": [],
    }


def test_with_no_directory_of_pytest_one_is_asked_for(pytester):
    result = pytester.runpytest_subprocess(
        "-p", "forklite.pytest_plugin", "-p", "no:tmpdir", "--forklite-keep"
    )
    assert result.ret == pytest.ExitCode.USAGE_ERROR
    result.stderr.fnmatch_lines(["ERROR: forklite keeps*name one, as --forklite-keep=DIRECTORY"])


def test_a_boolean_is_no_directory(pytester):
    files = {
        "toml": ("pyproject.toml", "[tool.pytest.ini_options]\nforklite_keep = false\n"),
        "ini": ("pytest.ini", "[pytest]\nforklite_keep = TRUE\n"),
        "line": ("pytest.ini", "[pytest]\n"),
    }
    for name, (file, text) in files.items():
        pytester.mkdir(name).joinpath(file).write_text(text)
    code = """
import pytest

for arguments in (["toml"], ["ini"], ["line", "--forklite-keep=false"]):
    arguments += ["-p", "forklite.pytest_plugin", "-p", "no:cacheprovider"]
    assert pytest.main(arguments) == pytest.ExitCode.USAGE_ERROR
"""
    done = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=60)
    assert done.returncode == 0, done.stderr
    assert [line for line in done.stderr.splitlines() if line] == [
        f"ERROR: forklite_keep is a directory or nothing, not {value}: "
        "to keep no failures leave it out"
        for value in ("'False'", "'TRUE'", "'false'")
    ]
    for name, (file, _) in files.items():
        assert [path.name for path in (pytester.path / name).iterdir()] == [file]


def test_an_older_pytest_is_refused_with_a_sentence(pytester):
    # Whoever names the plugin, and before what an older one does not have.
    line = 'pytest_plugins = ["forklite.pytest_plugin"]\n'
    for name, file in (("top", "conftest.py"), ("module", "test_it.py")):
        pytester.mkdir(name).joinpath(file).write_text(line + "def test_it(): pass\n")
    pytester.mkdir("nothing")
    code = """
import pytest

pytest.version_tuple, pytest.__version__ = (7, 4, 4), "7.4.4"
pytest.StashKey = None
for arguments in (["nothing", "-p", "forklite.pytest_plugin"], ["top"], ["module"]):
    print("ends with", int(pytest.main(["-p", "no:cacheprovider", *arguments])), flush=True)
"""
    # One stream for both, so that what a run said is before the line of its end.
    done = subprocess.run(
        [sys.executable, "-c", code],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=60,
    )
    *runs, rest = re.split(r"^ends with (\d+)\n", done.stdout, flags=re.MULTILINE)
    said, ends = runs[::2], runs[1::2]
    assert (len(said), rest, done.returncode) == (3, "", 0), done.stdout
    for output in said:
        # Once or more: the summary has it too, cut to the width except in CI.
        assert "forklite.pytest_plugin needs pytest 8.0 or later, and this is 7.4.4" in output
        assert "INTERNALERROR" not in output
    assert ends[:2] == ["4", "4"] and ends[2] != "0"


def test_nothing_is_kept_unless_asked_and_a_base_is_asked_for(pytester):
    BASE.save(pytester.path / "app.db")
    pytester.makepyfile(
        """
        import forklite
        import pytest

        # After the command line was read, and the fixtures are there.
        pytest_plugins = ["forklite.pytest_plugin"]

        def test_with_none(forklite_fork):
            pass

        @pytest.fixture(scope="session")
        def of_the_session(forklite_base):
            pass

        def test_with_none_for_the_session(of_the_session):
            pass

        class TestOfAnotherKind:
            @pytest.fixture
            def forklite_base(self):
                return forklite.load("app.db")

            def test_with_it(self, forklite_fork):
                pass

        class TestOfItsOwn:
            @pytest.fixture
            def forklite_base(self):
                return forklite.load("app.db").head

            def test_fails(self, forklite_fork):
                forklite_fork.execute("DELETE FROM users")
                assert False
        """
    )
    before = set(pytester.path.iterdir())
    result = pytester.runpytest_subprocess("-p", "no:cacheprovider")
    result.assert_outcomes(failed=1, errors=3)
    result.stdout.fnmatch_lines(
        [
            "The fixture forklite_base is not defined. Define it in a conftest.py:",
            '*return forklite.load("app.db").head',
            "The fixture forklite_base is not defined. Define it in a conftest.py:",
            "The fixture forklite_base gives a forklite.Snapshot, not a Database. Define *",
        ]
    )
    assert summary(result) == []
    made = {path.name for path in set(pytester.path.iterdir()) - before}
    # The second is a link to the first, where pytest may make one.
    assert made <= {"runpytest-0", "runpytest-current", "__pycache__", "stdout", "stderr"}
    assert not (pytester.path / "runpytest-0" / "forklite").exists()


def test_no_other_module_imports_pytest():
    code = """
import importlib, pkgutil, sys
import forklite
names = [found.name for found in pkgutil.iter_modules(forklite.__path__)]
names.remove("pytest_plugin")
for name in names:
    importlib.import_module(f"forklite.{name}")
assert "pytest" not in sys.modules and "_pytest" not in sys.modules
print(*names)
"""
    done = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=60)
    assert done.returncode == 0, done.stderr
    assert {"env", "_writer", "catalog"} <= set(done.stdout.split())
