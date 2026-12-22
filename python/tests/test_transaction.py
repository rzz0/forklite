"""A transaction that stays open between calls."""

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


def test_a_block_commits_when_it_ends(db):
    base = db.head
    with base.begin() as tx:
        assert tx.is_open
        tx.execute("INSERT INTO users VALUES (?, ?, ?)", (4, "Alan", 41))
        # Python runs between the statements, and reads what they wrote.
        (count,) = tx.query("SELECT count(*) FROM users")[0]
        tx.execute("UPDATE users SET age = :n WHERE id = 4", {"n": count})
        assert tx.query_dicts("SELECT name, age FROM users WHERE id = 4") == [
            {"name": "Alan", "age": 4}
        ]
        # Nobody else sees it yet.
        assert base.query(NAMES) == BASE
    assert not tx.is_open
    child = tx.snapshot
    assert child.query("SELECT name, age FROM users WHERE id = 4") == [("Alan", 4)]
    assert tx.snapshot.same_as(child)
    assert base.query(NAMES) == BASE
    assert db.head.same_as(base)


def test_a_block_that_raises_keeps_nothing(db):
    base = db.head
    with pytest.raises(ZeroDivisionError):
        with base.begin() as tx:
            tx.execute("DELETE FROM users")
            assert tx.query("SELECT count(*) FROM users") == [(0,)]
            raise ZeroDivisionError
    assert not tx.is_open
    with pytest.raises(forklite.Error, match="rolled back") as raised:
        tx.snapshot
    assert not isinstance(raised.value, forklite.ClosedError)
    assert base.query(NAMES) == BASE


def test_a_transaction_ends_by_hand(db):
    base = db.head
    tx = base.begin()
    with pytest.raises(forklite.Error, match="not been committed yet"):
        tx.snapshot
    tx.execute("DELETE FROM users WHERE id = 1")
    child = tx.commit()
    assert child.same_as(tx.snapshot)
    assert child.query(NAMES) == BASE[1:]

    tx = base.begin()
    tx.execute("DELETE FROM users")
    assert tx.rollback() is None
    with pytest.raises(forklite.Error, match="rolled back"):
        tx.snapshot
    assert base.query(NAMES) == BASE
    # A block whose transaction was ended inside it leaves it as it ended.
    with base.begin() as tx:
        tx.execute("DELETE FROM users WHERE id = 2")
        first = tx.commit()
    assert tx.snapshot.same_as(first)
    with base.begin() as tx:
        tx.rollback()
    assert not tx.is_open


def test_a_transaction_that_ended_cannot_be_used(db):
    committed = db.head.begin()
    committed.commit()
    rolled_back = db.head.begin()
    rolled_back.rollback()
    for tx in (committed, rolled_back):
        for call in (
            lambda: tx.query("SELECT 1"),
            lambda: tx.query_dicts("SELECT 1"),
            lambda: tx.execute("DELETE FROM users"),
            lambda: tx.executemany("DELETE FROM users WHERE id = ?", [(1,)]),
            lambda: tx.executescript("DELETE FROM users"),
            tx.commit,
            tx.rollback,
        ):
            with pytest.raises(forklite.ClosedError, match="the transaction has ended"):
                call()
        assert not tx.is_open
    assert issubclass(forklite.ClosedError, forklite.Error)
    # What it committed is still there to ask for.
    assert committed.snapshot.query(NAMES) == BASE


def test_execute_says_how_many_rows_changed(db):
    with db.head.begin() as tx:
        assert tx.execute("UPDATE users SET age = 1") == 3
        # SQLite keeps the count of the last statement that changed rows.
        # These change none, and must not report that one's.
        assert tx.execute("CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT)") == 0
        assert tx.execute("SELECT * FROM users") == 0
        assert tx.executemany("SELECT * FROM users WHERE id = ?", [(1,), (2,)]) == 0
        assert tx.execute("UPDATE users SET age = 2 WHERE id > 5") == 0
        assert tx.execute("INSERT INTO notes(body) VALUES ('a') RETURNING id") == 1
        rows = [("b",), ("c",), ("d",)]
        assert tx.executemany("INSERT INTO notes(body) VALUES (?)", rows) == 3
        assert tx.executemany("DELETE FROM notes WHERE body = ?", [("a",), ("zz",), ("b",)]) == 2
        assert tx.executemany("DELETE FROM notes WHERE body = ?", []) == 0
        assert tx.executescript("DELETE FROM notes; DELETE FROM users WHERE id = 3;") is None
        assert tx.execute("DELETE FROM users") == 2


def test_a_statement_that_fails_leaves_the_transaction_open(db):
    with db.head.begin() as tx:
        tx.execute("INSERT INTO users VALUES (4, 'Alan', 41)")
        with pytest.raises(forklite.SqliteError, match="UNIQUE constraint failed"):
            # Changes two rows and then meets the name that is taken.
            tx.execute("UPDATE users SET name = 'Ada' WHERE id >= 2")
        with pytest.raises(forklite.SqliteError, match="no such table"):
            tx.query("SELECT * FROM missing")
        with pytest.raises(ValueError, match="takes 1 parameters and 0 were given"):
            tx.execute("DELETE FROM users WHERE id = ?")
        with pytest.raises(forklite.SqliteError, match="UNIQUE constraint failed"):
            # The first row went in; SQLite keeps it, as in any transaction.
            tx.executemany("INSERT INTO users VALUES (?, ?, 0)", [(5, "Kurt"), (6, "Ada")])
        assert tx.is_open
        assert tx.query(NAMES) == BASE + [("Alan",), ("Kurt",)]
    assert tx.snapshot.query(NAMES) == BASE + [("Alan",), ("Kurt",)]


def test_two_transactions_on_one_snapshot_do_not_see_each_other(db):
    base = db.head
    one, two = base.begin(), base.begin()
    one.execute("DELETE FROM users WHERE id = 1")
    two.execute("DELETE FROM users WHERE id = 2")
    assert one.query(NAMES) == BASE[1:]
    assert two.query(NAMES) == [BASE[0], BASE[2]]
    left, right = one.commit(), two.commit()
    assert left.query(NAMES) == BASE[1:]
    assert right.query(NAMES) == [BASE[0], BASE[2]]
    assert base.query(NAMES) == BASE


def test_an_open_transaction_keeps_a_connection_and_returns_it(db):
    base = db.head
    base.query("SELECT 1")
    assert db.stats()["pooled_connections"] == 1
    tx = base.begin()
    assert db.stats()["pooled_connections"] == 0
    tx.rollback()
    assert db.stats()["pooled_connections"] == 1
    tx = base.begin()
    tx.commit()
    assert db.stats()["pooled_connections"] == 1
    # Dropped without an end: nothing is kept, and the connection goes back.
    tx = base.begin()
    tx.execute("DELETE FROM users")
    del tx
    gc.collect()
    stats = db.stats()
    assert stats["pooled_connections"] == 1 and stats["pool_opened"] == 1
    assert base.query(NAMES) == BASE


def test_sql_that_ends_the_transaction_itself_keeps_nothing(db):
    # Under a policy SQL cannot end the transaction: test_policy.py. This is
    # a database that trusts its SQL.
    base = forklite.loads(db.head.to_bytes(), policy="trusted").head
    # The transaction is the package's to end. SQL that ends it leaves
    # nothing for `commit` to commit, and the call says so.
    tx = base.begin()
    tx.execute("DELETE FROM users")
    tx.execute("COMMIT")
    with pytest.raises(forklite.SqliteError, match="no transaction is active"):
        tx.commit()
    assert not tx.is_open
    with pytest.raises(forklite.Error, match="rolled back"):
        tx.snapshot
    with pytest.raises(forklite.SqliteError, match="no transaction is active"):
        with base.begin() as tx:
            tx.execute("DELETE FROM users")
            tx.executescript("ROLLBACK")
    # And the calls that come next get the snapshot they asked for.
    assert base.query(NAMES) == BASE
    assert base.execute("DELETE FROM users WHERE id = 3").query(NAMES) == BASE[:2]


def test_a_transaction_says_where_it_is(db):
    tx = db.head.begin()
    assert repr(tx) == "<forklite.Transaction, open>"
    tx.commit()
    assert repr(tx) == "<forklite.Transaction, committed>"
    tx = db.head.begin()
    tx.rollback()
    assert repr(tx) == "<forklite.Transaction, rolled back>"
    with pytest.raises(TypeError):
        forklite.Transaction()
