"""What each object does, and what it refuses once it has ended."""

import sqlite3

import pytest

import forklite


@pytest.fixture
def db():
    db = forklite.Database(pool_size=4)
    base = db.head.executescript(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);"
        "INSERT INTO t VALUES (1, 10), (2, 20), (3, 30);"
    )
    db.promote(base)
    return db


def total(source):
    return source.query("SELECT sum(v) FROM t")[0][0]


def test_a_statement_returns_a_new_snapshot_and_leaves_its_parent(db):
    base = db.head
    child = base.execute("UPDATE t SET v = v + ? WHERE id = ?", (5, 1))
    assert (total(base), total(child)) == (60, 65)
    assert not child.same_as(base)
    assert db.head.same_as(base)
    assert base.query_dicts("SELECT id, v FROM t WHERE id = :id", {"id": 2}) == [{"id": 2, "v": 20}]


def test_a_query_discards_what_it_writes(db):
    base = db.head
    assert base.query("DELETE FROM t RETURNING id") == [(1,), (2,), (3,)]
    assert total(base) == 60


def test_a_transaction_commits_at_the_end_of_its_block(db):
    base = db.head
    with base.begin() as tx:
        assert tx.is_open
        assert tx.execute("UPDATE t SET v = 0 WHERE id > ?", (1,)) == 2
        assert tx.execute("CREATE TABLE u(x)") == 0
        assert tx.executemany("INSERT INTO u VALUES (?)", [(n,) for n in range(5)]) == 5
        assert tx.query("SELECT count(*) FROM u") == [(5,)]
        with pytest.raises(forklite.Error, match="not been committed"):
            tx.snapshot
    assert not tx.is_open
    assert total(tx.snapshot) == 10
    assert total(base) == 60
    assert base.query("SELECT count(*) FROM sqlite_schema") == [(1,)]


def test_an_exception_in_the_block_rolls_back(db):
    base = db.head
    with pytest.raises(KeyError):
        with base.begin() as tx:
            tx.execute("DELETE FROM t")
            raise KeyError("stop")
    with pytest.raises(forklite.Error, match="rolled back"):
        tx.snapshot
    assert total(base) == 60


def test_a_transaction_refuses_everything_once_it_has_ended(db):
    for end in ("commit", "rollback"):
        tx = db.head.begin()
        getattr(tx, end)()
        for call in (
            lambda: tx.query("SELECT 1"),
            lambda: tx.query_dicts("SELECT 1"),
            lambda: tx.execute("DELETE FROM t"),
            lambda: tx.executemany("DELETE FROM t WHERE id = ?", [(1,)]),
            lambda: tx.executescript("DELETE FROM t"),
            tx.commit,
            tx.rollback,
        ):
            with pytest.raises(forklite.ClosedError):
                call()
    # Ending it inside the block is allowed; the block's end then does nothing.
    with db.head.begin() as tx:
        tx.execute("DELETE FROM t WHERE id = 1")
        child = tx.commit()
    assert total(child) == 50 and tx.snapshot.same_as(child)


def test_a_failed_statement_leaves_the_transaction_usable(db):
    with db.head.begin() as tx:
        with pytest.raises(forklite.SqliteError):
            tx.execute("INSERT INTO t VALUES (1, 0)")
        tx.execute("INSERT INTO t VALUES (4, 40)")
    assert total(tx.snapshot) == 100


def test_an_open_transaction_keeps_a_connection_and_returns_it(db):
    assert db.stats()["pooled_connections"] == 1
    tx = db.head.begin()
    assert db.stats()["pooled_connections"] == 0
    tx.rollback()
    assert db.stats()["pooled_connections"] == 1
    tx = db.head.begin()
    del tx
    assert db.stats()["pooled_connections"] == 1


def test_pooled_calls_reuse_one_connection(db):
    before = db.stats()
    for n in range(50):
        child = db.head.execute("UPDATE t SET v = ? WHERE id = 1", (n,))
        assert child.query("SELECT v FROM t WHERE id = 1") == [(n,)]
    after = db.stats()
    assert after["pool_opened"] == before["pool_opened"]
    assert after["pool_reused"] == before["pool_reused"] + 100
    assert after["pool_discarded"] == 0


def test_a_fork_has_its_own_connection_and_settings(db):
    base = db.head
    with base.fork() as fork:
        # The bundled SQLite is built with foreign keys on.
        assert fork.query("PRAGMA foreign_keys") == [(1,)]
        fork.execute("PRAGMA foreign_keys = OFF")
        assert fork.query("PRAGMA foreign_keys") == [(0,)]
        assert fork.execute("UPDATE t SET v = v + 1") == 3
        first = fork.snapshot()
        fork.execute("DELETE FROM t")
        assert (total(first), total(fork.snapshot())) == (63, None)
        fork.execute("BEGIN")
        fork.execute("INSERT INTO t VALUES (9, 9)")
        with pytest.raises(forklite.TransactionOpenError):
            fork.snapshot()
        fork.execute("ROLLBACK")
    assert fork.closed
    fork.close()
    for call in (lambda: fork.query("SELECT 1"), lambda: fork.execute("SELECT 1"), fork.snapshot):
        with pytest.raises(forklite.ClosedError):
            call()
    # The setting stayed on the fork's connection.
    assert base.query("PRAGMA foreign_keys") == [(1,)]
    assert total(base) == 60


def test_promote_and_compare_and_promote(db):
    base = db.head
    a = base.execute("UPDATE t SET v = 1")
    b = base.execute("UPDATE t SET v = 2")
    assert db.compare_and_promote(base, a)
    assert not db.compare_and_promote(base, b)
    assert db.head.same_as(a)
    assert db.promote(b).same_as(a)
    assert total(db.head) == 6 and db.stats()["promotions"] == 3


def test_parameters_must_fit_the_statement(db):
    base = db.head
    with pytest.raises(ValueError, match="takes 2 parameters and 1 were given"):
        base.query("SELECT ?, ?", (1,))
    with pytest.raises(ValueError, match="no value was given for parameter :b"):
        base.query("SELECT :a, :b", {"a": 1})
    with pytest.raises(ValueError, match="has no name"):
        base.query("SELECT ?", {"a": 1})
    with pytest.raises(TypeError, match="not a string"):
        base.query("SELECT ?", "x")
    with pytest.raises(forklite.SqliteError):
        base.query("SELECT 1; SELECT 2")
    assert base.query("SELECT ?, ?", [1, "a"]) == [(1, "a")]
    assert base.query("SELECT ?", (n for n in [7])) == [(7,)]


def test_a_database_round_trips_through_files_and_bytes(db, tmp_path):
    path = tmp_path / "out.db"
    db.head.save(path)
    stock = sqlite3.connect(path)
    assert stock.execute("SELECT id, v FROM t ORDER BY id").fetchall() == [(1, 10), (2, 20), (3, 30)]
    assert stock.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
    stock.execute("INSERT INTO t VALUES (4, 40)")
    stock.commit()
    stock.close()

    loaded = forklite.load(path, pool_size=2)
    assert total(loaded.head) == 100
    again = forklite.loads(loaded.head.to_bytes())
    assert total(again.head) == 100
    assert path.read_bytes() == loaded.head.to_bytes()
    assert loaded.head.page_count >= 1


def test_what_cannot_be_loaded_says_why(tmp_path):
    with pytest.raises(forklite.InvalidImageError, match="not a SQLite database"):
        forklite.loads(b"x" * 200)
    with pytest.raises(FileNotFoundError):
        forklite.load(tmp_path / "missing.db")
    wal = tmp_path / "wal.db"
    stock = sqlite3.connect(wal)
    stock.execute("PRAGMA journal_mode = WAL")
    stock.execute("CREATE TABLE t(x)")
    stock.commit()
    stock.close()
    with pytest.raises(forklite.InvalidImageError, match="WAL"):
        forklite.load(wal)
    assert forklite.loads(b"").head.query("SELECT count(*) FROM sqlite_schema") == [(0,)]


def test_errors_share_a_base_class():
    for error in (
        forklite.SqliteError,
        forklite.ClosedError,
        forklite.TransactionOpenError,
        forklite.InvalidImageError,
    ):
        assert issubclass(error, forklite.Error)
    assert forklite.sqlite_version().startswith("3.")
    assert forklite.__version__


def test_a_cached_statement_sees_columns_added_since_it_was_compiled():
    # One connection serves every call, and it keeps compiled statements.
    # SQLite compiles `SELECT *` again on its first step after the schema
    # changed, so the columns have to be read after that step, not before.
    db = forklite.Database(pool_size=1)
    base = db.head.executescript("CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, 2)")
    read = "SELECT * FROM t"
    assert base.query(read) == [(1, 2)]
    with base.begin() as tx:
        assert tx.query(read) == [(1, 2)]
        tx.execute("ALTER TABLE t ADD COLUMN extra INTEGER DEFAULT 7")
        assert tx.query(read) == [(1, 2, 7)]
        assert tx.query_dicts(read) == [{"id": 1, "v": 2, "extra": 7}]
    assert tx.snapshot.query(read) == [(1, 2, 7)]
    assert tx.snapshot.query_dicts(read + " WHERE id = 0") == []
    assert base.query(read) == [(1, 2)]
    with base.fork() as fork:
        assert fork.query(read) == [(1, 2)]
        fork.execute("ALTER TABLE t ADD COLUMN other TEXT DEFAULT 'x'")
        assert fork.query_dicts(read) == [{"id": 1, "v": 2, "other": "x"}]
