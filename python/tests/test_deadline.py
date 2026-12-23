"""How long the SQL of a pooled call may run: the `deadline` of a database.

The library holds the deadline itself (`forklite/tests/sandbox.rs`). What is
held here is what this package adds: that the argument reaches the library
from each way to open a database, in seconds; that a statement stopped by it
says so with a code; and what the library says a deadline is not, seen from
Python, where the time between two statements is the program's own.
"""

import math
import sqlite3
import time

import pytest

import forklite

SCHEMA = """
CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
INSERT INTO users VALUES (1, 'Ada'), (2, 'Grace'), (3, 'Edsger');
"""
NAMES = "SELECT name FROM users ORDER BY id"
BASE = [("Ada",), ("Grace",), ("Edsger",)]
COUNT_TO = (
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < {}) "
    "SELECT count(*) FROM c"
)
# It runs for seconds, many times any deadline of this file, and it ends. A
# statement with no end would say the same of a deadline that works, and on
# the day one does not it would hang the run where this one fails it.
TOO_LONG = COUNT_TO.format(60_000_000)
# It ends, after more than any deadline of this file: the tests that use it
# measure that it did.
LONG = COUNT_TO.format(3_000_000)
# 2^64 nanoseconds, in seconds: some 584 years. The library counts a deadline
# in nanoseconds in 64 bits and takes this much, or more, for no deadline at
# all, so the package refuses it. LONGEST is the number just under it.
UNCOUNTED = 2**64 / 1e9
LONGEST = math.nextafter(UNCOUNTED, 0)
TOO_LONG_TO_COUNT = (
    UNCOUNTED,
    math.nextafter(UNCOUNTED, math.inf),
    1.85e10,
    1e11,
    1e19,
    math.nextafter(2.0**64, 0),
)
# Far more than a statement needs to be stopped, on any machine.
MARGIN = 20.0


def image():
    stock = sqlite3.connect(":memory:")
    stock.executescript(SCHEMA)
    data = stock.serialize()
    stock.close()
    return data


def openings(tmp_path, **options):
    """A database from each of the three ways to open one."""
    path = tmp_path / "users.db"
    path.write_bytes(image())
    empty = forklite.Database(**options)
    with empty.fork() as fork:
        fork.executescript(SCHEMA)
        empty.promote(fork.snapshot())
    return [empty, forklite.load(path, **options), forklite.loads(image(), **options)]


def pool(db):
    return {name: count for name, count in db.stats().items() if name.startswith("pool")}


def stopped(run, deadline):
    """Runs what a deadline must stop, and holds how and when it stopped."""
    start = time.perf_counter()
    with pytest.raises(forklite.SqliteError, match="interrupted") as error:
        run()
    took = time.perf_counter() - start
    assert error.value.code == error.value.extended_code == sqlite3.SQLITE_INTERRUPT
    # Not before its time, and not long after it.
    assert deadline * 0.9 <= took < deadline + MARGIN, took


@pytest.mark.parametrize("policy", ["dml_ddl", "trusted"])
def test_a_statement_that_runs_long_is_stopped_when_the_time_is_up(tmp_path, policy):
    deadline = 0.1
    for db in openings(tmp_path, deadline=deadline, policy=policy):
        base = db.head
        before = base.to_bytes()
        on_the_snapshot = [
            lambda: base.query(TOO_LONG),
            lambda: base.query_dicts(TOO_LONG),
            lambda: base.execute(TOO_LONG),
            lambda: base.executemany(TOO_LONG, [()]),
            lambda: base.executescript(TOO_LONG),
        ]
        for run in on_the_snapshot:
            stopped(run, deadline)
        in_a_transaction = [
            lambda tx: tx.query(TOO_LONG),
            lambda tx: tx.query_dicts(TOO_LONG),
            lambda tx: tx.execute(TOO_LONG),
            lambda tx: tx.executemany(TOO_LONG, [()]),
            lambda tx: tx.executescript(TOO_LONG),
        ]
        for run in in_a_transaction:
            # The time of a transaction starts when it begins.
            def from_its_begin(run=run):
                with base.begin() as tx:
                    tx.execute("DELETE FROM users WHERE id = 3")
                    try:
                        run(tx)
                    finally:
                        tx.rollback()

            stopped(from_its_begin, deadline)
        # The snapshot is what it was, to the byte.
        assert base.query(NAMES) == BASE
        assert base.to_bytes() == before
        # One connection served all of it: a statement that was stopped
        # leaves its connection fit for the next call.
        counts = pool(db)
        assert counts["pool_discarded"] == 0, counts
        assert counts["pooled_connections"] == 1, counts
        assert counts["pool_reused"] >= len(on_the_snapshot) + len(in_a_transaction), counts


def test_the_time_of_a_transaction_goes_on_while_python_runs(tmp_path):
    deadline = 0.1
    for db in openings(tmp_path, deadline=deadline):
        base = db.head
        with base.begin() as tx:
            tx.execute("DELETE FROM users WHERE id = 3")
            # The program takes its time, and the transaction has no more.
            time.sleep(deadline * 2)
            start = time.perf_counter()
            with pytest.raises(forklite.SqliteError) as error:
                tx.query(LONG)
            assert error.value.code == sqlite3.SQLITE_INTERRUPT
            # It was stopped at once, not after another tenth of a second.
            assert time.perf_counter() - start < deadline
            # A deadline stops a statement that runs long. A short one is
            # over before it is asked the time, and still runs; and the
            # commit is never what is stopped.
            assert tx.execute("DELETE FROM users WHERE id = 2") == 1
            assert tx.query(NAMES) == BASE[:1]
        assert tx.snapshot.query(NAMES) == BASE[:1]
        assert base.query(NAMES) == BASE


def test_a_transaction_of_short_statements_is_not_stopped():
    # What a deadline is not: a bound on the call. Statements that are each
    # over before SQLite asks the time take as long as they take together.
    deadline = 0.05
    db = forklite.loads(image(), deadline=deadline)
    start = time.perf_counter()
    with db.head.begin() as tx:
        ran = 0
        while time.perf_counter() - start < deadline * 4:
            # A text of its own each time: a statement of its own.
            assert tx.query(f"SELECT count(*) + {ran} FROM users") == [(3 + ran,)]
            ran += 1
        tx.execute("DELETE FROM users WHERE id = 3")
    assert ran > 10
    assert tx.snapshot.query(NAMES) == BASE[:2]


def test_one_short_statement_run_again_and_again_is_stopped_once_the_time_is_up():
    # The package keeps a statement prepared and runs it again when the same
    # text comes again. SQLite counts the work of a prepared statement over
    # all of its runs, so the same text is asked the time sooner or later.
    deadline = 0.05
    db = forklite.loads(image(), deadline=deadline)
    start = time.perf_counter()
    with db.head.begin() as tx:
        with pytest.raises(forklite.SqliteError) as error:
            while time.perf_counter() - start < MARGIN:
                assert tx.query("SELECT count(*) FROM users") == [(3,)]
        assert error.value.code == sqlite3.SQLITE_INTERRUPT
        assert deadline * 0.9 <= time.perf_counter() - start < MARGIN
        tx.rollback()


def test_a_fork_has_no_deadline(tmp_path):
    deadline = 0.02
    for db in openings(tmp_path, deadline=deadline):
        base = db.head
        with pytest.raises(forklite.SqliteError) as error:
            base.query(LONG)
        assert error.value.code == sqlite3.SQLITE_INTERRUPT
        for open_fork in (base.fork, db.fork):
            with open_fork() as fork:
                start = time.perf_counter()
                assert fork.query(LONG) == [(3_000_000,)]
                # The statement did run for longer than the deadline.
                assert time.perf_counter() - start > deadline
                kept = fork.snapshot()
            # A snapshot of the fork is a snapshot of the database again.
            with pytest.raises(forklite.SqliteError) as error:
                kept.query(LONG)
            assert error.value.code == sqlite3.SQLITE_INTERRUPT


def test_a_database_has_no_deadline_unless_it_is_opened_with_one(tmp_path):
    for db in [*openings(tmp_path), forklite.loads(image(), deadline=None)]:
        start = time.perf_counter()
        with db.head.begin() as tx:
            assert tx.query(LONG) == [(3_000_000,)]
        # Longer than the deadlines of the tests above, so that they are
        # what stopped the statement there.
        assert time.perf_counter() - start > 0.1


def test_a_deadline_is_a_number_of_seconds(tmp_path):
    path = tmp_path / "users.db"
    path.write_bytes(image())
    open_ways = (
        lambda **options: forklite.Database(**options),
        lambda **options: forklite.load(path, **options),
        lambda **options: forklite.loads(image(), **options),
    )
    for open_one in open_ways:
        for wrong in (-1, -0.001, float("nan"), float("inf"), 1e300, *TOO_LONG_TO_COUNT):
            with pytest.raises(ValueError, match="deadline is a number of seconds, zero or more"):
                open_one(deadline=wrong)
        for wrong in ("1", b"1", [1]):
            with pytest.raises(TypeError):
                open_one(deadline=wrong)
        # A whole number is a number, and a long time is a time, up to the
        # last number of seconds the library counts.
        for fine in (1, 30, 30.0, 1e9, 1.8e10, LONGEST):
            db = open_one(deadline=fine)
            assert db.deadline == fine
            assert db.head.query("SELECT 1") == [(1,)]
        # Under the longest of them a statement that takes its time runs to
        # its end, on a connection that is new and on one that is used again.
        longest = open_one(deadline=LONGEST).head
        assert longest.query(LONG) == longest.query(LONG) == [(3_000_000,)]
    # No time at all: a statement that is asked the time is stopped, and one
    # short enough not to be asked runs.
    none = forklite.loads(image(), deadline=0)
    assert none.head.query(NAMES) == BASE
    with pytest.raises(forklite.SqliteError) as error:
        none.head.query(TOO_LONG)
    assert error.value.code == sqlite3.SQLITE_INTERRUPT
