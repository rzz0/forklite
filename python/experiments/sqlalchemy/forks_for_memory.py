"""A pytest plugin that puts a fork in the place of every `:memory:` database
SQLAlchemy opens. The suite it runs under is not changed.

    pytest -p forks_for_memory

It uses the event `do_connect`, so the engine, the dialect and the pool are
those of the suite, and only the connection is another. A database in a file
is left alone. At the end it says how many connections were on a fork, and
fails the run if there was none, or if one left a fork that does not freeze to
a sound snapshot.
"""

import sqlite3

import forklite
import pytest
from forklite._stdlib import StdlibFork
from sqlalchemy import event
from sqlalchemy.engine import Engine

_base = forklite.Database().head
_forks = []
_files = []


@event.listens_for(Engine, "do_connect")
def _connect(dialect, record, args, options):
    if dialect.driver != "pysqlite":
        return None
    database = args[0] if args else options.get("database")
    if database != ":memory:":
        _files.append(database)
        return None
    fork = StdlibFork(_base)
    _forks.append(fork)
    return fork.connect(**{name: options[name] for name in options if name != "database"})


@pytest.hookimpl(trylast=True)
def pytest_sessionfinish(session):
    unsound = []
    for fork in _forks:
        try:
            with fork.snapshot().fork() as opened:
                if opened.query("PRAGMA integrity_check") != [("ok",)]:
                    unsound.append("a fork is damaged")
        except (forklite.Error, sqlite3.Error) as error:
            unsound.append(f"{type(error).__name__}: {error}")
    session.config.stash[_said] = unsound
    if not _forks or unsound:
        session.exitstatus = pytest.ExitCode.TESTS_FAILED


_said = pytest.StashKey()


def pytest_terminal_summary(terminalreporter, config):
    terminalreporter.write_line(
        f"connections on a fork: {len(_forks)}; on a file, left alone: {len(_files)}; "
        f"snapshots that failed: {config.stash.get(_said, [])}"
    )
