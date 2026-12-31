"""A connection of the module `sqlite3` on a branch of a snapshot.

What it answers is held to the same module on `:memory:`, so both run one driver on one SQLite, and only the file
under them differs.
"""

import contextlib
import inspect
import os
import random
import sqlite3
import subprocess
import sys
import threading

import pytest
from test_differential import script, twin_dump

import forklite
from forklite import stdlib
from forklite.stdlib import StdlibFork

LOADS_EXTENSIONS = hasattr(sqlite3.Connection, "enable_load_extension")


@pytest.fixture(autouse=True)
def _able(request):
    if not LOADS_EXTENSIONS and request.function is not test_nothing_here_is_skipped_in_ci:
        pytest.skip("the module sqlite3 of this Python loads no extension")


@pytest.mark.skipif(
    os.environ.get("GITHUB_WORKFLOW") != "ci", reason="another Python may load no extension"
)
def test_nothing_here_is_skipped_in_ci():
    # In the workflow a merge waits for. A Python there that loads none would
    # leave this file untested, in green. Those of wheels.yml are of images and
    # installers that are not all built with it.
    assert LOADS_EXTENSIONS, sys.version

SCHEMA = """
CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
INSERT INTO users VALUES (1, 'Ada'), (2, 'Grace');
"""
NAMES = "SELECT name FROM users ORDER BY id"
# The ways the module has to begin a transaction.
MODES = {"legacy": {}, "none": {"isolation_level": None}}
if sys.version_info >= (3, 12):
    MODES |= {"autocommit": {"autocommit": True}, "always-open": {"autocommit": False}}
EACH_MODE = pytest.mark.parametrize("options", MODES.values(), ids=MODES)


@pytest.fixture
def base():
    return forklite.Database().head.executescript(SCHEMA)


@pytest.fixture
def fork(base):
    return StdlibFork(base)


def test_the_connection_is_that_of_the_module_and_the_base_stays(base, fork):
    before = base.to_bytes()
    conn = fork.connect()
    assert isinstance(conn, sqlite3.Connection)
    assert conn.execute(NAMES).fetchall() == [("Ada",), ("Grace",)]
    conn.execute("INSERT INTO users(name) VALUES ('Alan')")
    conn.commit()
    first = fork.snapshot()
    conn.execute("DELETE FROM users WHERE id < 3")
    conn.commit()
    second = fork.snapshot()
    conn.close()
    assert first.query(NAMES) == [("Ada",), ("Grace",), ("Alan",)]
    assert second.query(NAMES) == [("Alan",)]
    assert base.to_bytes() == before
    # It is a snapshot of the same database, and runs on its connections.
    assert first.execute("DELETE FROM users").query(NAMES) == []


def test_the_options_are_those_of_the_module():
    # Of the module on this Python. Its own signature is read, with the values
    # that hold when an option is not given.
    ours = inspect.signature(StdlibFork.connect).parameters
    assert set(ours) == {
        "self", "timeout", "detect_types", "isolation_level", "check_same_thread", "factory",
        "cached_statements", "autocommit",
    }  # fmt: skip
    legacy = getattr(sqlite3, "LEGACY_TRANSACTION_CONTROL", -1)
    assert ours["autocommit"].default == legacy
    assert ours["factory"].default is sqlite3.Connection
    fork, twin = StdlibFork(forklite.Database().head).connect(), sqlite3.connect(":memory:")
    assert fork.isolation_level == twin.isolation_level
    if sys.version_info >= (3, 12):
        assert fork.autocommit == twin.autocommit
    fork.close()
    twin.close()


def test_each_option_reaches_the_module(fork):
    options = dict(
        timeout=1.5, detect_types=sqlite3.PARSE_DECLTYPES, isolation_level="IMMEDIATE",
        check_same_thread=False, cached_statements=7,
    )  # fmt: skip
    if sys.version_info >= (3, 12):
        options["autocommit"] = True
    given = {}

    class Told(sqlite3.Connection):
        def __init__(self, database, **options):
            given.update(options)
            super().__init__(database, **options)

    fork.connect(factory=Told, **options).close()
    assert {name: given[name] for name in options} == options
    if sys.version_info < (3, 12):
        with pytest.raises(TypeError):
            fork.connect(autocommit=True)


def test_a_fork_is_made_of_a_snapshot():
    with pytest.raises(TypeError, match="not of Database"):
        StdlibFork(forklite.Database())


def test_a_fork_that_nothing_wrote_to_is_the_snapshot_it_was_made_of(base, fork):
    assert fork.snapshot().same_as(base)
    conn = fork.connect()
    conn.execute(NAMES).fetchall()
    assert fork.snapshot().same_as(base)
    conn.close()


def test_two_forks_of_a_snapshot_do_not_see_each_other(base):
    one, other = StdlibFork(base), StdlibFork(base)
    first, second = one.connect(), other.connect()
    first.execute("DELETE FROM users WHERE id = 1")
    second.execute("DELETE FROM users WHERE id = 2")
    first.commit()
    second.commit()
    assert first.execute(NAMES).fetchall() == [("Grace",)]
    assert second.execute(NAMES).fetchall() == [("Ada",)]
    first.close()
    second.close()


def test_a_fork_has_one_connection_at_a_time(fork):
    conn = fork.connect()
    with pytest.raises(forklite.Error, match="one at a time"):
        fork.connect()
    conn.execute("INSERT INTO users(name) VALUES ('kept')")
    conn.commit()
    conn.execute("DELETE FROM users")
    conn.close()
    # What was not committed went with the connection.
    assert fork.snapshot().query(NAMES) == [("Ada",), ("Grace",), ("kept",)]
    again = fork.connect()
    assert again.execute(NAMES).fetchall() == [("Ada",), ("Grace",), ("kept",)]
    again.close()


def test_a_name_that_is_not_used_does_not_hold_the_fork(fork):
    with pytest.raises(TypeError):
        fork.connect(cached_statements="many")
    # Neither does a connection that was refused after it was open.
    with pytest.raises(ZeroDivisionError):
        fork.connect(factory=type("Raises", (sqlite3.Connection,), {"cursor": lambda self: 1 / 0}))
    conn = fork.connect()
    # The name in the file list opens nothing a second time.
    ((_, _, file),) = conn.execute("PRAGMA database_list").fetchall()
    with pytest.raises(sqlite3.OperationalError, match="unable to open"):
        sqlite3.connect(f"file:{file}?vfs={stdlib._vfs}", uri=True).execute(NAMES)
    conn.close()


@EACH_MODE
def test_a_transaction_that_wrote_has_no_snapshot(fork, options):
    conn = fork.connect(**options)
    if not conn.in_transaction:
        conn.execute("BEGIN")
    conn.execute(NAMES).fetchall()
    # It only read, and what was committed is known.
    assert fork.snapshot().query(NAMES) == [("Ada",), ("Grace",)]
    conn.execute("DELETE FROM users")
    with pytest.raises(forklite.TransactionOpenError):
        fork.snapshot()
    conn.execute("ROLLBACK")
    assert fork.snapshot().query(NAMES) == [("Ada",), ("Grace",)]
    conn.close()


def test_a_large_transaction_has_no_snapshot_and_is_rolled_back(fork):
    # More than the page cache holds: pages reach the file before the commit.
    conn = fork.connect()
    conn.execute("PRAGMA cache_size = 10")
    before = fork.snapshot().to_bytes()
    rows = ((f"{n:0500}",) for n in range(2_000))
    conn.executemany("INSERT INTO users(name) VALUES (?)", rows)
    with pytest.raises(forklite.TransactionOpenError):
        fork.snapshot()
    conn.close()
    assert fork.snapshot().to_bytes() == before


def test_the_exclusive_locking_mode_has_no_snapshot_until_it_is_closed(fork):
    conn = fork.connect(isolation_level=None)
    conn.execute("PRAGMA locking_mode = EXCLUSIVE")
    conn.execute("DELETE FROM users WHERE id = 1")
    with pytest.raises(forklite.TransactionOpenError):
        fork.snapshot()
    conn.close()
    assert fork.snapshot().query(NAMES) == [("Grace",)]


def test_a_database_that_was_replaced_is_not_the_fork(base, fork):
    other = base.execute("DELETE FROM users").to_bytes()
    conn = fork.connect()
    # Refused, since nothing could tell after the connection is closed.
    with pytest.raises(forklite.Error, match="deserialize"):
        conn.deserialize(other)
    assert conn.execute(NAMES).fetchall() == [("Ada",), ("Grace",)]
    assert fork.snapshot().same_as(base)
    # And seen while it is open, when it was done past the refusal.
    sqlite3.Connection.deserialize(conn, other)
    with pytest.raises(forklite.Error, match="deserialize"):
        fork.snapshot()
    with pytest.raises(forklite.Error, match="deserialize"):
        fork.connect()
    conn.close()


def test_a_connection_is_opened_once_and_on_the_fork(base, fork):
    conn = fork.connect()
    with pytest.raises(forklite.Error, match="opened once"):
        conn.__init__(":memory:")
    assert conn.execute(NAMES).fetchall() == [("Ada",), ("Grace",)]
    assert fork.snapshot().same_as(base)
    conn.close()

    class Elsewhere(sqlite3.Connection):
        def __init__(self, database, **options):
            super().__init__(":memory:", **options)

    with pytest.raises(forklite.Error, match="another database"):
        fork.connect(factory=Elsewhere)
    fork.connect().close()


def test_a_factory_may_give_rows_of_its_own_kind(fork):
    class Dicts(sqlite3.Connection):
        def cursor(self, *args, **options):
            cursor = super().cursor(*args, **options)
            cursor.row_factory = lambda cursor, row: {"value": row[0]}
            return cursor

    conn = fork.connect(factory=Dicts)
    assert conn.cursor().execute("SELECT 1").fetchone() == {"value": 1}
    conn.close()


def test_a_cursor_left_in_its_rows_keeps_the_fork_open(fork):
    conn = fork.connect()
    cursor = conn.execute(NAMES)
    assert cursor.fetchone() == ("Ada",)
    conn.close()
    with pytest.raises(forklite.Error, match="one at a time"):
        fork.connect()
    # It is too late to close it, and it has to go.
    with pytest.raises(sqlite3.ProgrammingError):
        cursor.close()
    with pytest.raises(forklite.Error, match="one at a time"):
        fork.connect()
    del cursor
    conn = fork.connect()
    cursor = conn.execute(NAMES)
    cursor.fetchone()
    cursor.close()
    conn.close()
    fork.connect().close()


def test_another_file_is_reached_through_the_vfs_of_the_system(fork, tmp_path):
    conn = fork.connect(isolation_level=None)
    plain = tmp_path / "copy.db"
    with pytest.raises(sqlite3.OperationalError, match="unable to open"):
        conn.execute("VACUUM INTO ?", (str(plain),))
    vfs = "win32" if sys.platform == "win32" else "unix"
    conn.execute("VACUUM INTO ?", (f"{plain.as_uri()}?vfs={vfs}",))
    conn.close()
    with contextlib.closing(sqlite3.connect(plain)) as copy:
        assert copy.execute(NAMES).fetchall() == [("Ada",), ("Grace",)]


def test_a_factory_that_is_no_class_is_refused(fork):
    with pytest.raises(TypeError, match="is a class"):
        fork.connect(factory=lambda *args, **options: sqlite3.Connection(*args, **options))
    fork.connect().close()


def test_a_backup_into_the_connection_is_in_the_fork(fork):
    source = sqlite3.connect(":memory:")
    source.executescript("CREATE TABLE other(a); INSERT INTO other VALUES (7);")
    conn = fork.connect()
    source.backup(conn)
    assert fork.snapshot().query("SELECT a FROM other") == [(7,)]
    conn.close()
    source.close()


@pytest.mark.parametrize("mode", ["WAL", "DELETE", "PERSIST", "TRUNCATE"])
def test_a_journal_in_a_file_is_refused_and_loses_nothing(fork, mode):
    conn = fork.connect(isolation_level=None)
    try:
        conn.execute(f"PRAGMA journal_mode = {mode}").fetchone()
        conn.execute("DELETE FROM users")
        wrote = True
    except sqlite3.OperationalError:
        wrote = False
    now = conn.execute(NAMES).fetchall()
    assert now == ([] if wrote else [("Ada",), ("Grace",)])
    assert fork.snapshot().query(NAMES) == now
    conn.close()


def test_functions_and_row_factories_are_those_of_the_module(fork):
    class Named(sqlite3.Connection):
        def __init__(self, *args, **options):
            super().__init__(*args, **options)
            self.row_factory = sqlite3.Row

    conn = fork.connect(factory=Named)
    conn.create_function("twice", 1, lambda text: text * 2)
    # One that uses its own connection, as the module allows.
    conn.create_function("count", 0, lambda: conn.execute("SELECT 2").fetchone()[0])
    (row, _) = conn.execute("SELECT twice(name) AS two, count() AS n FROM users")
    assert (row["two"], row["n"]) == ("AdaAda", 2)
    conn.close()


def test_the_connection_outlives_the_fork(base):
    conn = StdlibFork(base).connect()
    conn.execute("DELETE FROM users WHERE id = 1")
    conn.commit()
    assert conn.execute(NAMES).fetchall() == [("Grace",)]
    conn.close()


def test_a_fork_counts_while_it_is_there():
    database = forklite.Database()
    before = database.stats()["live_forks"]
    fork = StdlibFork(database.head)
    assert database.stats()["live_forks"] == before + 1
    del fork
    assert database.stats()["live_forks"] == before


@EACH_MODE
@pytest.mark.parametrize("seed", range(6))
def test_random_work_is_that_of_the_module_in_memory(options, seed):
    """Each statement ends alike, in what it returns, counts and raises, and in
    whether a transaction is open after it. The contents are compared after
    each commit, in the connection and in the snapshot."""
    rng = random.Random(seed)
    twin = sqlite3.connect(":memory:", **options)
    fork = StdlibFork(forklite.Database().head)
    ours = fork.connect(**options)
    frozen = []

    def outcome(conn, sql):
        try:
            cursor = conn.execute(sql)
            told = cursor.fetchall(), cursor.rowcount, cursor.lastrowid, cursor.description
        except sqlite3.Error as error:
            told = type(error), str(error)
        return told, conn.in_transaction, conn.total_changes

    failed = 0
    for round_ in range(12):
        for sql in script(rng):
            expected = outcome(twin, sql)
            assert outcome(ours, sql) == expected, (round_, sql)
            failed += isinstance(expected[0][0], type)
        end = rng.choice(["commit", "commit", "rollback", "reopen"])
        if end == "reopen":
            for conn in (twin, ours):
                conn.commit()
            ours.close()
            ours = fork.connect(**options)
            # Counts of a connection begin again: a copy for the twin too.
            copy = sqlite3.connect(":memory:", **options)
            # An older SQLite gives no bytes of a database with nothing in it.
            if twin.execute("PRAGMA page_count").fetchone() != (0,):
                copy.deserialize(twin.serialize())
            twin.close()
            twin = copy
        else:
            for conn in (twin, ours):
                getattr(conn, end)()
        expected = twin_dump(twin)
        for conn in (twin, ours):
            conn.commit()
        assert twin_dump(ours) == expected
        snapshot = fork.snapshot()
        frozen.append((snapshot, expected))
        for conn in (ours, twin):
            conn.commit()
    assert failed, "no statement of this seed failed"
    ours.close()
    # The pool reads each one, in an order that goes between their schemas.
    rng.shuffle(frozen)
    for snapshot, expected in frozen:
        stock = sqlite3.connect(":memory:")
        if snapshot.to_bytes():
            stock.deserialize(snapshot.to_bytes())
        assert twin_dump(stock) == expected
        assert dict(expected).keys() - {"sqlite_schema"} == {
            name for (name,) in snapshot.query("SELECT name FROM sqlite_schema WHERE type='table'")
        }
        for name, rows in expected:
            if name != "sqlite_schema":
                assert snapshot.query(f"SELECT * FROM {name} ORDER BY id") == rows
        stock.close()


def test_a_snapshot_taken_from_another_thread_is_of_one_commit():
    fork = StdlibFork(forklite.Database().head)
    conn = fork.connect(check_same_thread=False, isolation_level=None)
    # Every commit writes many pages, through a cache that holds few of them.
    conn.executescript(
        "PRAGMA cache_size = 5; CREATE TABLE t(id INTEGER PRIMARY KEY, n INT, pad TEXT);"
    )
    conn.executemany("INSERT INTO t VALUES (?, 0, ?)", [(n, "p" * 900) for n in range(300)])
    done = threading.Event()

    def write():
        try:
            for _ in range(150):
                conn.execute("UPDATE t SET n = n + 1")
        finally:
            done.set()

    writer = threading.Thread(target=write)
    writer.start()
    taken = refused = 0
    while not done.is_set():
        try:
            snapshot = fork.snapshot()
        except forklite.TransactionOpenError:
            refused += 1
            continue
        ((low, high, rows),) = snapshot.query("SELECT min(n), max(n), count(*) FROM t")
        assert (low, rows) == (high, 300)
        taken += 1
    writer.join()
    assert taken, f"every one of {refused} was refused"
    assert fork.snapshot().query("SELECT DISTINCT n FROM t") == [(150,)]
    conn.close()


def test_threads_that_are_first_at_once_each_get_a_connection():
    # In a process of its own, where the VFS is not registered yet.
    code = """
import threading, forklite
from forklite.stdlib import StdlibFork
base = forklite.Database().head.execute("CREATE TABLE t(a)")
start, done = threading.Barrier(8), []
def one():
    start.wait()
    conn = StdlibFork(base).connect()
    conn.execute("INSERT INTO t VALUES (1)")
    done.append(conn.execute("SELECT count(*) FROM t").fetchone())
    conn.close()
threads = [threading.Thread(target=one) for _ in range(8)]
for thread in threads: thread.start()
for thread in threads: thread.join()
assert done == [(1,)] * 8, done
"""
    ran = subprocess.run([sys.executable, "-c", code], capture_output=True, encoding="utf-8")
    assert ran.returncode == 0, ran.stderr


def test_a_python_that_loads_no_extension_says_so(fork, monkeypatch):
    class Without:
        Connection = object

    monkeypatch.setattr(stdlib, "_vfs", None)
    monkeypatch.setattr(stdlib, "sqlite3", Without)
    with pytest.raises(forklite.Error, match="cannot load extensions"):
        fork.connect()
