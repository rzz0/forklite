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
"""

import os

import pytest

if getattr(pytest, "version_tuple", (0,))[0] < 8:
    # Before anything below that an older one does not have.
    raise pytest.UsageError(
        f"forklite.pytest_plugin needs pytest 8.0 or later, and this is {pytest.__version__}"
    )

from . import Snapshot, TransactionOpenError
from ._writer import Writer

# The budget of a run, that of a `forklite.env.Keep`.
_MAX_FILES = 20
_MAX_BYTES = 268_435_456

# The most tests the end of a run names whose states could not be kept.
_NAMED = 20

_EXAMPLE = """Define it in a conftest.py:

    @pytest.fixture(scope="session")
    def forklite_base():
        return forklite.load("app.db").head"""

_KEEPER = pytest.StashKey()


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
        keeper = _Keeper(None)
    else:
        keeper = _Keeper(os.path.join(start, directory))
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

    def __init__(self, directory):
        self._directory = directory
        self._temporary = None  # the factory of pytest's temporary directories
        self._writer = None
        self._item = None  # the test under way
        self._failed = False  # if pytest reported a failure of it
        self._states = None  # its states and a note, or why there are none
        self._kept = []
        self._not_kept = []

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
        if isinstance(states, str):
            self._not_kept.append((name, states))
            return
        before, after, note = states
        told = []
        try:
            if self._writer is None:
                directory = self._directory or self._temporary.getbasetemp() / "forklite"
                self._writer = Writer(directory, _MAX_FILES, _MAX_BYTES)
            self._writer.write_failure(name, before, after, told, note)
        except Exception as error:
            # As text: its traceback has both states.
            if not told:
                self._not_kept.append((name, _text(error)))
        finally:
            self._kept += [(name, os.path.dirname(path)) for path in told]

    def pytest_terminal_summary(self, terminalreporter):
        left_out = 0 if self._writer is None else self._writer.left_out
        if not (self._kept or self._not_kept or left_out):
            return
        write = terminalreporter.write_line
        terminalreporter.section("forklite: databases of failed tests")
        for name, directory in self._kept:
            write(f"{name}: {directory}")
        for name, why in self._not_kept[:_NAMED]:
            write(f"{name}: not kept: {why}")
        if len(self._not_kept) > _NAMED:
            write(f"and {len(self._not_kept) - _NAMED} more not kept")
        if left_out:
            write(
                f"{left_out} left out: a run keeps {_MAX_FILES} failures "
                f"and {_MAX_BYTES >> 20} MiB at most"
            )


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
