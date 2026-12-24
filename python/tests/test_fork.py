"""A branch of a snapshot with a connection of its own."""

import contextlib
import gc
import sqlite3

import pytest

import forklite

SCHEMA = """
CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, age INTEGER);
INSERT INTO users VALUES (1, 'Ada', 36), (2, 'Grace', 45), (3, 'Edsger', NULL);
"""

NAMES = "SELECT name FROM users ORDER BY id"
BASE = [("Ada",), ("Grace",), ("Edsger",)]


@pytest.fixture
def db():
    stock = sqlite3.connect(":memory:")
    stock.executescript(SCHEMA)
    data = stock.serialize()
    stock.close()
    return forklite.loads(data)


def test_statements_on_a_fork_commit_one_by_one(db):
    base = db.head
    fork = base.fork()
    assert not fork.closed
    assert fork.execute("DELETE FROM users WHERE id = ?", (1,)) == 1
    assert fork.executemany("INSERT INTO users VALUES (?, ?, ?)", [(4, "Alan", 41), (5, "Kurt", 71)]) == 2
    assert fork.query(NAMES) == BASE[1:] + [("Alan",), ("Kurt",)]
    assert fork.query_dicts("SELECT id, name FROM users WHERE id = :id", {"id": 4}) == [
        {"id": 4, "name": "Alan"}
    ]
    # A statement that fails changes nothing, and the fork goes on.
    with pytest.raises(forklite.SqliteError, match="UNIQUE constraint failed"):
        fork.execute("UPDATE users SET name = 'Alan'")
    first = fork.snapshot()
    assert fork.executescript("DELETE FROM users WHERE id = 2; DELETE FROM users WHERE id = 3;") is None
    second = fork.snapshot()
    fork.execute("DELETE FROM users")
    # A snapshot does not move when the fork writes on.
    assert first.query(NAMES) == BASE[1:] + [("Alan",), ("Kurt",)]
    assert second.query(NAMES) == [("Alan",), ("Kurt",)]
    assert fork.query(NAMES) == []
    assert base.query(NAMES) == BASE
    assert db.head.same_as(base)
    fork.close()


def test_a_snapshot_needs_the_transaction_of_the_sql_to_end(db):
    with db.head.fork() as fork:
        fork.execute("BEGIN")
        fork.execute("DELETE FROM users WHERE id = 1")
        with pytest.raises(forklite.TransactionOpenError, match="transaction"):
            fork.snapshot()
        with pytest.raises(forklite.TransactionOpenError):
            fork.fork()
        fork.execute("ROLLBACK")
        assert fork.snapshot().query(NAMES) == BASE
        fork.executescript("BEGIN; DELETE FROM users WHERE id = 1; COMMIT;")
        assert fork.snapshot().query(NAMES) == BASE[1:]
    assert issubclass(forklite.TransactionOpenError, forklite.Error)
    assert not issubclass(forklite.TransactionOpenError, forklite.ClosedError)


def test_a_fork_has_settings_of_its_own(db):
    base = db.head
    with base.fork() as fork:
        before = fork.query("PRAGMA foreign_keys")
        fork.execute("PRAGMA foreign_keys = OFF")
        assert fork.query("PRAGMA foreign_keys") == [(0,)]
        fork.execute("PRAGMA foreign_keys = ON")
        assert fork.query("PRAGMA foreign_keys") == [(1,)]
        # The setting is the connection's, and so not another fork's.
        with base.fork() as other:
            assert other.query("PRAGMA foreign_keys") == before
        fork.executescript(
            """
            CREATE TABLE notes(id INTEGER PRIMARY KEY, user INTEGER REFERENCES users(id));
            INSERT INTO notes VALUES (1, 1);
            """
        )
        with pytest.raises(forklite.SqliteError, match="FOREIGN KEY constraint failed"):
            fork.execute("INSERT INTO notes VALUES (2, 99)")
        # A fork can run what a pooled call cannot keep: VACUUM is not
        # allowed inside a transaction.
        fork.execute("VACUUM")
        # The check is not for the SQL of a pooled call either.
        with fork.snapshot().fork() as check:
            assert check.query("PRAGMA integrity_check") == [("ok",)]
        assert fork.snapshot().query("SELECT count(*) FROM notes") == [(1,)]
    with pytest.raises(forklite.SqliteError, match="within a transaction"):
        base.execute("VACUUM")


def test_a_closed_fork_cannot_be_used_and_keeps_nothing(db):
    base = db.head
    assert db.stats()["live_forks"] == 0
    with base.fork() as fork:
        fork.execute("DELETE FROM users")
        assert db.stats()["live_forks"] == 1
    assert fork.closed
    assert db.stats()["live_forks"] == 0
    fork.close()
    for call in (
        lambda: fork.query("SELECT 1"),
        lambda: fork.query_dicts("SELECT 1"),
        lambda: fork.execute("SELECT 1"),
        lambda: fork.executemany("SELECT ?", [(1,)]),
        lambda: fork.executescript("SELECT 1"),
        fork.snapshot,
        fork.fork,
    ):
        with pytest.raises(forklite.ClosedError, match="the fork is closed"):
            call()
    assert base.query(NAMES) == BASE

    # A block that raises closes the fork too.
    with pytest.raises(ZeroDivisionError):
        with base.fork() as fork:
            raise ZeroDivisionError
    assert fork.closed
    # A transaction the SQL left open goes with the fork.
    fork = base.fork()
    fork.executescript("BEGIN; DELETE FROM users;")
    fork.close()
    # And a fork nobody closed is closed when it is collected.
    fork = base.fork()
    fork.execute("DELETE FROM users")
    del fork
    gc.collect()
    assert db.stats()["live_forks"] == 0
    assert base.query(NAMES) == BASE


def refused(make, words):
    """Holds `make` to the error of a state no snapshot is made of: the class
    an image has that cannot be loaded, and no code, for SQLite did not
    report it."""
    with pytest.raises(forklite.InvalidImageError, match=words) as error:
        make()
    assert type(error.value) is forklite.InvalidImageError
    assert not hasattr(error.value, "code") and not hasattr(error.value, "extended_code")


# More than a cache of five pages holds.
MUCH = """
CREATE TABLE t(v);
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
INSERT INTO t SELECT zeroblob(1000) FROM n;
"""


def test_a_fork_that_rolled_back_without_a_journal_gives_no_snapshot():
    with forklite.Database(cache_pages=5).fork() as fork:
        fork.executescript(f"PRAGMA journal_mode=OFF; BEGIN; {MUCH} ROLLBACK;")
        refused(fork.snapshot, "journal_mode=OFF")
        refused(fork.fork, "journal_mode=OFF")
        with pytest.raises(forklite.SqliteError, match="not a database"):
            fork.query("SELECT * FROM sqlite_schema")


def test_a_fork_in_wal_mode_gives_a_snapshot_once_it_is_taken_out_of_it(db):
    with db.head.fork() as fork:
        fork.executescript("PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=WAL;")
        refused(fork.snapshot, "`PRAGMA journal_mode=MEMORY` on the same connection")
        refused(fork.fork, "WAL mode")
        fork.executescript("PRAGMA journal_mode=MEMORY; DELETE FROM users WHERE id = 1;")
        after = fork.snapshot()
    assert after.query(NAMES) == BASE[1:]
    assert forklite.loads(after.to_bytes()).head.query(NAMES) == BASE[1:]


def test_a_script_that_ends_its_transaction_in_wal_mode_gives_no_snapshot(db):
    # Under every other policy the first word of it is refused.
    db = forklite.loads(db.head.to_bytes(), policy="trusted")
    script = "COMMIT; PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=WAL; BEGIN;"
    refused(lambda: db.head.executescript(script), "WAL mode")
    transaction = db.head.begin()
    transaction.executescript(script)
    refused(transaction.commit, "WAL mode")
    assert db.head.query(NAMES) == BASE


def test_a_commit_a_quota_refused_without_a_journal_gives_no_snapshot():
    db = forklite.Database(policy="trusted", quota_pages=8)
    transaction = db.head.begin()
    transaction.executescript(
        "COMMIT; PRAGMA journal_mode=OFF; BEGIN; CREATE TABLE t(v);"
        "INSERT INTO t VALUES (zeroblob(60000));"
    )
    with pytest.raises(forklite.SqliteError, match="full"):
        transaction.executescript("COMMIT;")
    # SQLite may have ended the transaction with the error, or not.
    with contextlib.suppress(forklite.SqliteError):
        transaction.executescript("ROLLBACK;")
    transaction.executescript("BEGIN;")
    refused(transaction.commit, "more pages than were written")
    assert db.head.size_bytes == 0
    assert db.head.execute("CREATE TABLE t(v)").query("SELECT * FROM t") == []


def test_a_fork_of_a_fork_starts_from_what_was_committed(db):
    with db.fork() as fork:
        fork.execute("DELETE FROM users WHERE id = 1")
        with fork.fork() as child:
            assert child.query(NAMES) == BASE[1:]
            child.execute("DELETE FROM users WHERE id = 2")
            fork.execute("DELETE FROM users WHERE id = 3")
            assert child.query(NAMES) == BASE[2:]
            assert fork.query(NAMES) == BASE[1:2]
            assert db.stats()["live_forks"] == 2
    assert db.head.query(NAMES) == BASE


def test_the_database_forks_its_head(db):
    child = db.head.execute("DELETE FROM users WHERE id = 1")
    db.promote(child)
    with db.fork() as fork:
        assert fork.query(NAMES) == BASE[1:]
        fork.execute("DELETE FROM users")
        db.promote(fork.snapshot())
    assert db.head.query(NAMES) == []


def test_a_fork_says_whether_it_is_open(db):
    fork = db.fork()
    assert repr(fork) == "<forklite.Fork, open>"
    fork.close()
    assert repr(fork) == "<forklite.Fork, closed>"
    with pytest.raises(TypeError):
        forklite.Fork()
