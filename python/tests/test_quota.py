"""How many pages a pooled call may hold: the `quota_pages` of a database.

The library holds the quota itself (`forklite/tests/quota.rs`). What is held
here is what this package adds: that the argument and the three counters
reach Python from each way to open a database, that a call over its quota
says so with a code and keeps nothing, and where in a transaction the
refusal comes.
"""

import sqlite3

import pytest

import forklite

SCHEMA = """
CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
INSERT INTO users VALUES (1, 'Ada'), (2, 'Grace'), (3, 'Edsger');
CREATE TABLE big(x);
"""
NAMES = "SELECT name FROM users ORDER BY id"
BASE = [("Ada",), ("Grace",), ("Edsger",)]
COUNT = "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < ?) "
# Each row takes a page of 4 KiB, near enough.
FILL = COUNT + "INSERT INTO big SELECT zeroblob(4000) FROM c"
ROWS = "SELECT count(*) FROM big"
QUOTA = 64
# Rows that fit in the quota, and rows that do not.
FEW, MANY = 10, 200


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


def quota(db):
    return {name: count for name, count in db.stats().items() if name.startswith("quota")}


def full(run):
    with pytest.raises(forklite.SqliteError, match="database or disk is full") as error:
        run()
    assert error.value.code == error.value.extended_code == sqlite3.SQLITE_FULL


@pytest.mark.parametrize("policy", ["dml_ddl", "trusted"])
def test_a_call_over_its_quota_fails_and_keeps_nothing(tmp_path, policy):
    for db in openings(tmp_path, quota_pages=QUOTA, policy=policy):
        base = db.head
        before = base.to_bytes()
        assert quota(db)["quota_refused"] == 0
        over = [
            lambda: base.execute(FILL, (MANY,)),
            lambda: base.executemany(FILL, [(FEW,), (MANY,)]),
            lambda: base.executescript(FILL.replace("?", str(MANY))),
            # A read that writes is over its quota too, though it keeps nothing.
            lambda: base.query(FILL + " RETURNING 1", (MANY,)),
            lambda: base.query_dicts(FILL + " RETURNING 1", (MANY,)),
        ]
        for refused, run in enumerate(over, start=1):
            full(run)
            counts = quota(db)
            assert counts["quota_refused"] == refused, counts
            # The most a call held is the quota, and never more.
            assert counts["quota_peak_pages"] == QUOTA, counts
            # The next call on the database answers, and has its own count.
            child = base.execute(FILL, (FEW,))
            assert child.query(ROWS) == [(FEW,)]
            assert quota(db)["quota_refused"] == refused
        # The snapshot is what it was, to the byte.
        assert base.query(NAMES) == BASE and base.query(ROWS) == [(0,)]
        assert base.to_bytes() == before
        assert quota(db)["quota_written_pages"] > QUOTA


def test_a_transaction_has_one_count_from_its_begin_to_its_end(tmp_path):
    for db in openings(tmp_path, quota_pages=QUOTA):
        base = db.head
        # No statement is over the quota, and together they are. SQLite
        # keeps the pages a transaction changes in its cache and writes them
        # when the cache is full or the transaction commits, so the refusal
        # comes from a later statement or from the commit.
        tx = base.begin()

        def all_of_it():
            for _ in range(MANY // FEW):
                tx.execute(FILL, (FEW,))
            tx.commit()

        full(all_of_it)
        if tx.is_open:
            tx.rollback()
        with pytest.raises(forklite.Error):
            tx.snapshot
        assert quota(db)["quota_refused"] == 1
        assert base.query(ROWS) == [(0,)]
        # The count is of one transaction. As many again, one after another
        # and each on what the one before committed, are never refused.
        at = base
        for _ in range(MANY // FEW):
            with at.begin() as tx:
                tx.execute(FILL, (FEW,))
            at = tx.snapshot
        assert at.query(ROWS) == [(MANY,)]
        assert quota(db)["quota_refused"] == 1
        assert quota(db)["quota_peak_pages"] <= QUOTA
        # A `with` block whose commit is refused raises, and keeps nothing.
        with pytest.raises(forklite.SqliteError) as error:
            with base.begin() as tx:
                tx.execute(FILL, (MANY,))
        assert error.value.code == sqlite3.SQLITE_FULL
        assert not tx.is_open
        assert base.query(ROWS) == [(0,)]


def test_what_is_temporary_is_counted_too():
    # Under `"trusted"`, where SQL may make a temporary table. Its pages are
    # in a file of the library, past what SQLite keeps of it in memory.
    db = forklite.loads(image(), quota_pages=QUOTA, policy="trusted")
    full(
        lambda: db.head.execute(
            "CREATE TEMP TABLE scratch AS " + COUNT + "SELECT zeroblob(4000) FROM c", (2_000,)
        )
    )
    assert quota(db)["quota_refused"] == 1
    assert db.head.query(NAMES) == BASE


@pytest.mark.parametrize("policy", ["read_only", "dml", "dml_ddl", "trusted"])
def test_with_a_quota_a_savepoint_is_refused_under_every_policy(policy):
    script = "SAVEPOINT here; RELEASE here"
    with pytest.raises(forklite.SqliteError) as error:
        forklite.loads(image(), quota_pages=QUOTA, policy=policy).head.executescript(script)
    assert error.value.code == sqlite3.SQLITE_AUTH
    if policy in ("dml_ddl", "trusted"):
        # It is the quota that refuses it there.
        forklite.loads(image(), policy=policy).head.executescript(script)


def test_a_fork_has_no_quota(tmp_path):
    for db in openings(tmp_path, quota_pages=QUOTA):
        base = db.head
        for open_fork in (base.fork, db.fork):
            with open_fork() as fork:
                assert fork.execute(FILL, (MANY,)) == MANY
                kept = fork.snapshot()
            assert kept.query(ROWS) == [(MANY,)]
            # A snapshot of the fork is a snapshot of the database again.
            full(lambda: kept.execute(FILL, (MANY,)))
        assert quota(db)["quota_peak_pages"] <= QUOTA


def test_a_database_has_no_quota_unless_it_is_opened_with_one(tmp_path):
    for db in [*openings(tmp_path), forklite.loads(image(), quota_pages=None)]:
        child = db.head.execute(FILL, (MANY,))
        assert child.query(ROWS) == [(MANY,)]
        # Nothing is counted where nothing is bounded.
        assert quota(db) == {
            "quota_peak_pages": 0,
            "quota_written_pages": 0,
            "quota_refused": 0,
        }


def test_a_quota_is_a_number_of_pages(tmp_path):
    path = tmp_path / "users.db"
    path.write_bytes(image())
    open_ways = (
        lambda **options: forklite.Database(**options),
        lambda **options: forklite.load(path, **options),
        lambda **options: forklite.loads(image(), **options),
    )
    for open_one in open_ways:
        for wrong in (-1, 1.5, "3"):
            with pytest.raises((TypeError, OverflowError)):
                open_one(quota_pages=wrong)
    # No page at all: what reads is served, and nothing is written.
    none = forklite.loads(image(), quota_pages=0)
    assert none.head.query(NAMES) == BASE
    full(lambda: none.head.execute("DELETE FROM users"))
    # A page more than a call needs is enough for it.
    counted = forklite.loads(image(), quota_pages=1_000_000)
    counted.head.execute(FILL, (FEW,))
    needed = quota(counted)["quota_peak_pages"]
    assert 0 < needed < QUOTA
    forklite.loads(image(), quota_pages=needed).head.execute(FILL, (FEW,))
    full(lambda: forklite.loads(image(), quota_pages=needed - 1).head.execute(FILL, (FEW,)))
