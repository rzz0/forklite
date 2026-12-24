"""Fixtures of pytest: a database for each test, and that of a test that failed
kept in files.

A suite names the module, in its top `conftest.py` or with
`-p forklite.pytest_plugin`, and defines the base:

    import forklite
    import pytest

    pytest_plugins = ["forklite.pytest_plugin"]

    @pytest.fixture(scope="session")
    def forklite_base():
        return forklite.load("app.db").head

A test then takes `forklite_fork`. With the option `--forklite-keep` the state
a failed test started from and the one it ended with are written to files.

Under pytest-xdist each worker is a process with a base, forks and a budget of
its own. A worker prints nothing, so it notes what became of each failure in a
file, and the process that started it reads these at the end. Of xdist only the
hook `pytest_configure_node` and `config.workerinput` are used, which are not
there without it.
"""

import json
import os
import tempfile

import pytest

if getattr(pytest, "version_tuple", (0,))[0] < 8:
    # Before anything below that an older one does not have.
    raise pytest.UsageError(
        f"forklite.pytest_plugin needs pytest 8.0 or later, and this is {pytest.__version__}"
    )

from . import Snapshot, TransactionOpenError
from ._writer import Writer

# The budget of a run, or of each worker, that of a `forklite.env.Keep`.
_MAX_FILES = 20
_MAX_BYTES = 268_435_456

# The most tests the end of a run names whose states could not be kept.
_NAMED = 20

_EXAMPLE = """Define it in a conftest.py:

    @pytest.fixture(scope="session")
    def forklite_base():
        return forklite.load("app.db").head"""

_KEEPER = pytest.StashKey()

# In what xdist hands to a worker: the file for its notes.
_NOTES = "forklite_notes"


def pytest_addoption(parser):
    parser.getgroup("forklite").addoption(
        "--forklite-keep",
        nargs="?",
        const=True,
        metavar="DIRECTORY",
        help="keep the databases of the tests that fail and take forklite_fork, in "
        "--forklite-keep=DIRECTORY or below pytest's temporary directory",
    )
    parser.addini(
        "forklite_keep",
        "the same as --forklite-keep: a directory, from that of this file, or nothing",
        default=False,
    )


def pytest_configure(config):
    # The command line comes first: `None` if it does not ask, `True` if it
    # names no directory. Pytest 8.0 has no such option there if a test module
    # named the plugin, which is after the line was read.
    directory = config.getoption("forklite_keep", None)
    start = config.invocation_params.dir
    if directory is None:
        directory = config.getini("forklite_keep")
        if directory is False:
            return
        if config.inipath is not None:
            start = config.inipath.parent
    if isinstance(directory, str) and directory.lower() in ("true", "false"):
        # The file gives text, and one who writes `false` wants nothing kept.
        raise pytest.UsageError(
            f"forklite_keep is a directory or nothing, not {directory!r}: "
            "to keep no failures leave it out"
        )
    if directory in (True, ""):
        if not config.pluginmanager.hasplugin("tmpdir"):
            raise pytest.UsageError(
                "forklite keeps failures below pytest's temporary directory, which "
                "`-p no:tmpdir` turns off: name one, as --forklite-keep=DIRECTORY"
            )
        directory = None
    else:
        directory = os.path.join(start, directory)
    notes = None
    if hasattr(config, "workerinput"):
        notes = config.workerinput.get(_NOTES)
        if notes is None:
            raise pytest.UsageError(
                "forklite cannot tell which failures a worker kept, for the process that "
                "started it does not have the plugin: name forklite.pytest_plugin in the "
                "top conftest.py or with -p, and not in a test module"
            )
    keeper = _Keeper(directory, notes)
    config.stash[_KEEPER] = keeper
    config.pluginmanager.register(keeper)


@pytest.fixture(scope="session")
def forklite_base():
    """The snapshot each `forklite_fork` starts from. The suite defines it."""
    pytest.fail(f"The fixture forklite_base is not defined. {_EXAMPLE}", pytrace=False)


@pytest.fixture
def forklite_fork(forklite_base, request):
    """A fork of `forklite_base` for one test, closed when the test ends."""
    if not isinstance(forklite_base, Snapshot):
        pytest.fail(
            "The fixture forklite_base gives a forklite.Snapshot, not a "
            f"{type(forklite_base).__name__}. {_EXAMPLE}",
            pytrace=False,
        )
    keeper = request.config.stash.get(_KEEPER, None)
    with forklite_base.fork() as fork:
        if keeper is None:
            yield fork
        else:
            keeper.begins(request)
            yield fork
            keeper.ends(request.node, forklite_base, fork)


class _Keeper:
    """What a run that keeps the states of its failures knows, and the hooks
    that only such a run has."""

    def __init__(self, directory, notes=None):
        self._directory = directory
        self._temporary = None  # the factory of pytest's temporary directories
        self._writer = None
        self._item = None  # the test under way
        self._failed = False  # if pytest reported a failure of it
        self._states = None  # its states and a note, or why there are none
        # What became of the failures: the name of each test, and where its
        # states are or why they are not.
        self._ends = {"kept": [], "not kept": [], "left out": []}
        self._notes = notes  # in a worker: the file this goes to instead
        self._number = 0  # of the last failure, which its notes have
        self._workers = []  # in the process that started some: their files
        self._shared = None  # and the directory of these

    def begins(self, request):
        # Unless the fork is closed before the test is over for pytest.
        self._states = "the fork was not closed when the test ended"
        if self._directory is None and self._temporary is None:
            self._temporary = request.getfixturevalue("tmp_path_factory")

    def ends(self, item, base, fork):
        # After an interrupt the fixtures end when the test is over for pytest,
        # and nobody would let go of the states.
        if item is self._item:
            self._states = _states(base, fork)

    # Around what runs a test and tells its reports, so that they are all there.

    @pytest.hookimpl(wrapper=True)
    def pytest_runtest_protocol(self, item):
        self._item, self._failed = item, False
        try:
            return (yield)
        finally:
            states, self._item, self._states = self._states, None, None
            if self._failed and states is not None:
                self._keep(item.nodeid, states)

    def pytest_runtest_setup(self):
        # A plugin that runs a test again does so within the protocol.
        self._states = None

    def pytest_runtest_logreport(self, report):
        if report.failed:
            self._failed = True

    def _keep(self, name, states):
        self._number += 1
        if isinstance(states, str):
            self._note("not kept", name, states)
            return
        before, after, note = states
        told = []
        try:
            directory = self._directory or self._temporary.getbasetemp() / "forklite"
            if self._notes is not None:
                # First, for a worker can be killed at any place after this.
                self._note("begun", name, str(directory))
            if self._writer is None:
                self._writer = Writer(directory, _MAX_FILES, _MAX_BYTES)
            self._writer.write_failure(name, before, after, told, note)
            if not told:
                self._note("left out", name, None)
        except Exception as error:
            # As text: its traceback has both states.
            if not told:
                self._note("not kept", name, _text(error))
        finally:
            for path in told:
                self._note("kept", name, os.path.dirname(path))

    def _note(self, end, name, what):
        if self._notes is None:
            self._ends[end].append((name, what))
            return
        note = json.dumps([self._number, end, name, what])
        try:
            with open(self._notes, "a", encoding="ascii", newline="\n") as notes:
                # On a line of its own, also after one that was cut.
                notes.write(f"\n{note}\n")
        except OSError:
            # It changes no result of a test. A failure with one of its two
            # notes is named or said to be in doubt. The end of the run does not
            # know of one with none.
            pass

    # Of xdist, before it starts a worker, also one in the place of another
    # that died.
    @pytest.hookimpl(optionalhook=True)
    def pytest_configure_node(self, node):
        spec = node.gateway.spec
        if not spec.popen or spec.via:
            raise pytest.UsageError(
                f"forklite keeps the failures of workers of this machine, and not of {spec}: "
                "leave --forklite-keep and forklite_keep out"
            )
        if self._shared is None:
            self._shared = tempfile.TemporaryDirectory(
                prefix="forklite-", ignore_cleanup_errors=True
            )
        self._workers.append(os.path.join(self._shared.name, str(len(self._workers))))
        node.workerinput[_NOTES] = self._workers[-1]

    def pytest_unconfigure(self):
        if self._shared is not None:
            self._shared.cleanup()

    def pytest_terminal_summary(self, terminalreporter):
        # When the workers have ended: xdist waits for that, or kills them, as
        # the session finishes, and this comes after.
        doubts = [doubt for notes in self._workers for doubt in self._read(notes)]
        kept, not_kept, left_out = self._ends.values()
        if not (kept or not_kept or left_out or doubts):
            return
        write = terminalreporter.write_line
        terminalreporter.section("forklite: databases of failed tests")
        for name, directory in kept:
            write(f"{name}: {directory}")
        for doubt in doubts:
            write(doubt)
        for name, why in not_kept[:_NAMED]:
            write(f"{name}: not kept: {why}")
        if len(not_kept) > _NAMED:
            write(f"and {len(not_kept) - _NAMED} more not kept")
        if left_out:
            write(
                f"{len(left_out)} left out: a {'worker' if self._workers else 'run'} keeps "
                f"{_MAX_FILES} failures and {_MAX_BYTES >> 20} MiB at most"
            )

    def _read(self, notes):
        """Adds what a worker noted, and gives a line for each failure it had
        begun and noted no end of. It takes any file: a note can be cut at any
        place, by a disk that is full or as its worker is killed."""
        try:
            with open(notes, encoding="ascii", errors="replace", newline="\n") as file:
                lines = file.read().split("\n")
        except FileNotFoundError:
            return []  # no test of it failed, or it could write no note
        except OSError as error:
            return [f"what a worker kept is not known: {_text(error)}"]
        begun = {}
        for line in lines:
            try:
                number, end, name, what = json.loads(line)
                if end == "begun":
                    begun[number] = name, what
                elif end in self._ends:
                    begun.pop(number, None)
                    self._ends[end].append((name, what))
            except (ValueError, TypeError, RecursionError):
                pass  # an empty line, or not a whole note
        # One of an earlier run, or of another worker, can name the same test.
        return [
            f"{name}: it is not known if this was kept. It was only if a failure.json below "
            f"{directory} names it, is of this run and is in no other line here"
            for name, directory in begun.values()
        ]


def _states(base, fork):
    if fork.closed:
        return "the test closed its fork"
    note = None
    try:
        try:
            after = fork.snapshot()
        except TransactionOpenError:
            fork.execute("ROLLBACK")
            after = fork.snapshot()
            note = "A transaction was open when the test ended. It was rolled back."
    except Exception as error:
        return _text(error)
    return base, after, note


def _text(error):
    return f"{type(error).__name__}: {error}"
