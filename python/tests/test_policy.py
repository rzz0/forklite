"""What the SQL of a pooled call may do, and how much it may return.

The library holds each policy to a table of its own (`forklite/tests/
sandbox.rs`). What is held here is what this package adds: which policy a
database has unless it is opened with another, that each name is the preset
it says, that every snapshot made from a database keeps its limits, and that
a fork is the way out of both.
"""

import sqlite3

import pytest

import forklite

SCHEMA = """
CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER);
INSERT INTO users VALUES (1, 'Ada', 36), (2, 'Grace', 45), (3, 'Edsger', NULL);
"""
NAMES = "SELECT name FROM users ORDER BY id"
BASE = [("Ada",), ("Grace",), ("Edsger",)]
# Each preset allows what the one before it allows.
PRESETS = ["read_only", "dml", "dml_ddl", "trusted"]


def image():
    stock = sqlite3.connect(":memory:")
    stock.executescript(SCHEMA)
    data = stock.serialize()
    stock.close()
    return data


def opened(**options):
    return forklite.loads(image(), **options)


# A statement, and the first preset that allows it. None of them changes a
# setting of its connection, so each may also run with no policy.
STATEMENTS = [
    ("SELECT count(*) FROM users", "read_only"),
    ("SELECT upper(name) FROM users WHERE id = 1", "read_only"),
    ("INSERT INTO users VALUES (9, 'Alan', 41)", "dml"),
    ("UPDATE users SET age = 1", "dml"),
    ("DELETE FROM users WHERE id = 1", "dml"),
    ("CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT)", "dml_ddl"),
    ("CREATE INDEX users_name ON users(name)", "dml_ddl"),
    ("ALTER TABLE users ADD COLUMN email TEXT", "dml_ddl"),
    ("DROP TABLE users", "dml_ddl"),
    ("PRAGMA cache_size", "trusted"),
    ("PRAGMA integrity_check", "trusted"),
]


@pytest.mark.parametrize("policy", PRESETS)
def test_each_name_is_the_preset_it_says(policy):
    base = opened(policy=policy).head
    for sql, first in STATEMENTS:
        allowed = PRESETS.index(policy) >= PRESETS.index(first)
        # A read discards what the statement wrote, so every statement can
        # be asked there.
        runs = [
            lambda: base.query(sql),
            lambda: base.query_dicts(sql),
            lambda: base.execute(sql),
            lambda: base.executemany(sql, [()]),
            lambda: base.executescript(sql),
        ]
        for run in runs:
            if allowed:
                run()
            else:
                with pytest.raises(forklite.SqliteError, match="not authorized"):
                    run()
        for run in (
            lambda tx: tx.query(sql),
            lambda tx: tx.query_dicts(sql),
            lambda tx: tx.execute(sql),
            lambda tx: tx.executemany(sql, [()]),
            lambda tx: tx.executescript(sql),
        ):
            with base.begin() as tx:
                if allowed:
                    run(tx)
                else:
                    with pytest.raises(forklite.SqliteError, match="not authorized"):
                        run(tx)
                tx.rollback()
        # Refused or not, the snapshot is what it was.
        assert base.query(NAMES) == BASE


def openings(tmp_path, **options):
    """A database from each of the three ways to open one."""
    path = tmp_path / "users.db"
    path.write_bytes(image())
    empty = forklite.Database(**options)
    empty.promote(made(empty))
    return [empty, forklite.load(path, **options), forklite.loads(image(), **options)]


def made(db):
    """The tables of the image, in an empty database, by its fork."""
    with db.fork() as fork:
        fork.executescript(SCHEMA)
        return fork.snapshot()


def test_a_database_is_under_dml_ddl_unless_it_is_opened_with_another(tmp_path):
    for db in openings(tmp_path):
        base = db.head
        # What `dml_ddl` allows and `dml` does not.
        child = base.executescript("CREATE TABLE notes(body TEXT); INSERT INTO notes VALUES ('a')")
        assert child.query("SELECT body FROM notes") == [("a",)]
        # What `trusted` allows and `dml_ddl` does not.
        for sql in ("PRAGMA cache_size", "PRAGMA integrity_check"):
            with pytest.raises(forklite.SqliteError, match="not authorized"):
                base.query(sql)
    for policy, refused in (("read_only", "DELETE FROM users"), ("dml", "DROP TABLE users")):
        for db in openings(tmp_path, policy=policy):
            with pytest.raises(forklite.SqliteError, match="not authorized"):
                db.head.execute(refused)
    for db in openings(tmp_path, policy="trusted"):
        assert db.head.query("PRAGMA integrity_check") == [("ok",)]


def test_a_policy_has_one_of_four_names():
    for wrong in ("DML_DDL", "dml-ddl", "none", "", "readonly"):
        for open_one in (
            lambda: forklite.Database(policy=wrong),
            lambda: forklite.loads(image(), policy=wrong),
            lambda: forklite.load("missing.db", policy=wrong),
        ):
            with pytest.raises(ValueError, match="policy is 'trusted', 'read_only', 'dml' or"):
                open_one()
    with pytest.raises(TypeError):
        forklite.Database(policy=None)


def test_sql_reaches_nothing_but_the_database(tmp_path):
    base = opened().head
    out = tmp_path / "out.db"
    there = str(out).replace("'", "''")
    for sql in (
        f"ATTACH '{there}' AS other",
        f"VACUUM INTO '{there}'",
        "SELECT load_extension('nothing')",
        "PRAGMA journal_mode = WAL",
        "PRAGMA writable_schema = ON",
        "CREATE TEMP TABLE scratch(a)",
        "CREATE VIRTUAL TABLE v USING fts5(body)",
    ):
        for run in (
            lambda: base.query(sql),
            lambda: base.execute(sql),
            lambda: base.executescript(sql),
        ):
            with pytest.raises(forklite.SqliteError):
                run()
        with base.begin() as tx:
            with pytest.raises(forklite.SqliteError):
                tx.execute(sql)
            # The transaction goes on, and keeps what it is allowed to do.
            tx.execute("DELETE FROM users WHERE id = 3")
        assert tx.snapshot.query(NAMES) == BASE[:2]
        assert base.query(NAMES) == BASE
    assert not out.exists()


def test_sql_cannot_end_the_transaction_it_runs_in():
    base = opened().head
    with base.begin() as tx:
        tx.execute("DELETE FROM users WHERE id = 3")
        for sql in ("COMMIT", "ROLLBACK", "END", "BEGIN"):
            with pytest.raises(forklite.SqliteError, match="not authorized"):
                tx.execute(sql)
            with pytest.raises(forklite.SqliteError, match="not authorized"):
                tx.executescript(sql)
        assert tx.is_open
    # The transaction ended when the package ended it, with what it did.
    assert tx.snapshot.query(NAMES) == BASE[:2]


def test_a_fork_is_under_no_policy(tmp_path):
    for policy in ("read_only", "dml", "dml_ddl"):
        db = opened(policy=policy)
        base = db.head
        for open_fork in (base.fork, db.fork):
            with open_fork() as fork:
                assert fork.query("PRAGMA integrity_check") == [("ok",)]
                fork.execute("PRAGMA foreign_keys = OFF")
                fork.executescript("CREATE TEMP TABLE scratch(a); DROP TABLE users")
                # A fork of a fork is a fork.
                with fork.fork() as inner:
                    inner.execute("VACUUM")
                # What the fork made is a snapshot of the database, and the
                # SQL of a pooled call on it is held as before.
                kept = fork.snapshot()
                assert kept.query("SELECT count(*) FROM sqlite_schema") == [(0,)]
                with pytest.raises(forklite.SqliteError, match="not authorized"):
                    kept.query("PRAGMA integrity_check")
        assert base.query(NAMES) == BASE


def refused(run, words):
    """Runs a statement a policy refuses, and holds the error to its code."""
    with pytest.raises(forklite.SqliteError, match=words) as error:
        run()
    assert error.value.code == sqlite3.SQLITE_AUTH


@pytest.mark.parametrize("pool_size", [0, 16])
def test_a_table_that_reads_pages_is_refused_whatever_its_name(pool_size):
    # The standard module may be built without `dbstat`, so the file is made
    # on a fork, which is under no policy.
    with forklite.Database().fork() as fork:
        fork.executescript(SCHEMA + "CREATE VIRTUAL TABLE pages USING dbstat;")
        data = fork.snapshot().to_bytes()
    pages = "SELECT name FROM pages"
    for policy in PRESETS[:-1]:
        base = forklite.loads(data, policy=policy, pool_size=pool_size).head
        for _ in range(2):
            for run in (base.query, base.query_dicts, base.execute, base.executescript):
                refused(lambda: run(pages), "dbstat")
            with base.begin() as tx:
                refused(lambda: tx.query(pages), "dbstat")
            assert base.query(NAMES) == BASE
        with base.fork() as fork:
            assert ("users",) in fork.query(pages)
    trusted = forklite.loads(data, policy="trusted", pool_size=pool_size).head
    assert ("users",) in trusted.query(pages)


@pytest.mark.parametrize("pool_size", [0, 16])
def test_a_check_calls_no_function_the_policy_refuses(pool_size):
    # How many rows a connection has changed is a number that a reused one
    # carries over, so what this constraint says goes by the calls before.
    stock = sqlite3.connect(":memory:")
    stock.executescript(SCHEMA + "CREATE TABLE log(line TEXT CHECK (total_changes() < 3));")
    data = stock.serialize()
    stock.close()
    insert, lines = "INSERT INTO log VALUES ('a')", "SELECT count(*) FROM log"
    words = "not authorized to use function: total_changes: a CHECK.*a fork has no policy"
    for policy in PRESETS[:-1]:
        base = forklite.loads(data, policy=policy, pool_size=pool_size).head
        for _ in range(4):
            if policy == "read_only":
                refused(lambda: base.execute(insert), "not authorized")
            else:
                refused(lambda: base.execute(insert), words)
                with base.begin() as tx:
                    refused(lambda: tx.execute(insert), words)
                # The other tables are written, and that is counted.
                assert base.execute("DELETE FROM users").query(NAMES) == []
            assert base.query(lines) == [(0,)]
        with base.fork() as fork:
            fork.execute(insert)
            assert fork.snapshot().query(lines) == [(1,)]
    trusted = forklite.loads(data, policy="trusted", pool_size=pool_size).head
    assert trusted.execute(insert).query(lines) == [(1,)]


# ---------------------------------------------------------------------------
# How much one statement returns.

COUNT = "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < ?) "
ROWS = COUNT + "SELECT n FROM c"


def derived(db):
    """A snapshot of the database from every way to get one."""
    base = db.head
    with base.begin() as tx:
        tx.execute("DELETE FROM users WHERE id = 3")
    with base.fork() as fork, fork.fork() as inner, db.fork() as from_db:
        from_forks = [fork.snapshot(), inner.snapshot(), from_db.snapshot()]
    child = base.execute("DELETE FROM users WHERE id = 2")
    return [
        base,
        child,
        base.executemany("DELETE FROM users WHERE id = ?", [(1,)]),
        base.executescript("DELETE FROM users"),
        tx.snapshot,
        *from_forks,
        db.promote(child),
        db.head,
    ]


def test_a_statement_returns_no_more_rows_than_the_database_hands_over():
    db = opened(max_rows=3)
    for snapshot in derived(db):
        with snapshot.begin() as tx:
            for query in (snapshot.query, snapshot.query_dicts, tx.query, tx.query_dicts):
                assert len(query(ROWS, (3,))) == 3
                with pytest.raises(forklite.LimitError, match="more than 3 rows.*max_rows"):
                    query(ROWS, (4,))
                # The next statement is served as if nothing had happened.
                assert query("SELECT 1") in ([(1,)], [{"1": 1}])
            assert tx.is_open
    assert db.head.query("SELECT count(*) FROM users") == [(2,)]


def test_a_statement_returns_no_more_bytes_than_the_database_hands_over():
    # Eight bytes for each value, and the bytes of a text or a blob.
    db = opened(max_bytes=1_000)
    cases = [
        ("SELECT zeroblob(?)", 992),
        ("SELECT printf('%.*c', ?, 'x')", 992),
        # Text is counted as it is stored, not by its characters.
        ("SELECT printf('%.*c', ?, 'é')", 496),
        ("SELECT zeroblob(?), NULL, 1, 1.5", 968),
        (COUNT + "SELECT NULL FROM c", 125),
        (COUNT + "SELECT n, 'ab' FROM c", 55),
    ]
    for snapshot in derived(db):
        with snapshot.begin() as tx:
            for query in (snapshot.query, snapshot.query_dicts, tx.query, tx.query_dicts):
                for sql, most in cases:
                    query(sql, (most,))
                    with pytest.raises(forklite.LimitError, match="more than 1000 bytes.*max_b"):
                        query(sql, (most + 1,))
            assert tx.is_open


def test_the_limits_a_database_has_unless_it_is_opened_with_others():
    base = forklite.Database().head
    with pytest.raises(forklite.LimitError, match="more than 1000000 rows"):
        base.query(ROWS, (1_000_001,))
    half = 32 * 1024 * 1024
    # Two values of 32 MiB less their eight bytes each are 64 MiB.
    (row,) = base.query("SELECT zeroblob(?), zeroblob(?)", (half - 8, half - 8))
    assert [len(value) for value in row] == [half - 8, half - 8]
    del row
    with pytest.raises(forklite.LimitError, match="more than 67108864 bytes"):
        base.query("SELECT zeroblob(?), zeroblob(?)", (half - 8, half - 7))


def test_none_is_no_limit_and_each_limit_is_its_own():
    rows_only = opened(max_rows=2, max_bytes=None).head
    assert len(rows_only.query("SELECT zeroblob(100000) FROM users LIMIT 2")) == 2
    with pytest.raises(forklite.LimitError, match="rows"):
        rows_only.query("SELECT 1 FROM users")
    bytes_only = opened(max_rows=None, max_bytes=24).head
    assert len(bytes_only.query("SELECT 1 FROM users")) == 3
    with pytest.raises(forklite.LimitError, match="bytes"):
        bytes_only.query("SELECT name FROM users")
    neither = opened(max_rows=None, max_bytes=None).head
    assert len(neither.query(ROWS, (5_000,))) == 5_000
    # Nothing at all may be returned.
    nothing = opened(max_rows=0).head
    assert nothing.query("SELECT 1 WHERE 0") == []
    with pytest.raises(forklite.LimitError, match="more than 0 rows"):
        nothing.query("SELECT 1")
    for wrong in (-1, 1.5, "3"):
        with pytest.raises((TypeError, OverflowError)):
            forklite.Database(max_rows=wrong)
        with pytest.raises((TypeError, OverflowError)):
            forklite.Database(max_bytes=wrong)


def test_a_fork_has_no_limit_and_its_snapshots_have_the_databases():
    db = opened(max_rows=1, max_bytes=16, policy="read_only")
    for open_fork in (db.head.fork, db.fork):
        with open_fork() as fork:
            assert len(fork.query(ROWS, (50,))) == 50
            assert len(fork.query_dicts("SELECT zeroblob(1000) AS z")) == 1
            with fork.fork() as inner:
                assert len(inner.query(ROWS, (50,))) == 50
            with pytest.raises(forklite.LimitError):
                fork.snapshot().query(ROWS, (2,))


def test_a_statement_that_is_stopped_returns_nothing_and_what_it_wrote_stays_written():
    # SQLite makes every change of a statement before it returns the first
    # row of its RETURNING. A statement stopped for its rows has written.
    base = opened(max_rows=1).head
    with pytest.raises(forklite.LimitError):
        base.query("DELETE FROM users RETURNING id")
    # A read keeps nothing whatever happens.
    assert base.query("SELECT count(*) FROM users") == [(3,)]
    with base.begin() as tx:
        with pytest.raises(forklite.LimitError):
            tx.query("DELETE FROM users RETURNING id")
        assert tx.query("SELECT count(*) FROM users") == [(0,)]
        tx.rollback()
    # `execute` reads and drops the rows a statement returns: no limit.
    assert base.execute("DELETE FROM users RETURNING id").query(
        "SELECT count(*) FROM users"
    ) == [(0,)]
