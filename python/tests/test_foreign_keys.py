"""Foreign keys are enforced here, where most builds of SQLite leave them off.

The default comes from how the bundled SQLite is compiled, and nothing in the
package asks for it. What the README says of it is held here, so a build with
another default fails these tests.
"""

import sqlite3
from contextlib import closing

import pytest

import forklite
from forklite.env import Environment

SCHEMA = """
CREATE TABLE parent(id INTEGER PRIMARY KEY);
CREATE TABLE child(parent REFERENCES parent(id) ON DELETE CASCADE);
INSERT INTO parent VALUES (1);
INSERT INTO child VALUES (1);
"""
ORPHAN = "INSERT INTO child VALUES (999)"
KEYS = "PRAGMA foreign_keys"
OFF = "PRAGMA foreign_keys = OFF"
CHECK = "PRAGMA foreign_key_check"
CHILDREN = "SELECT parent FROM child ORDER BY parent"
PRESETS = ["read_only", "dml", "dml_ddl"]


def image(*more):
    """A database made by `sqlite3`, which does not look at the keys."""
    with closing(sqlite3.connect(":memory:", isolation_level=None)) as stock:
        stock.executescript(SCHEMA)
        stock.execute(OFF)
        for sql in more:
            stock.execute(sql)
        return stock.serialize()


def held(run, policy):
    """The orphan is refused: by the policy if it lets nothing be written, and
    by its key if not."""
    words = "not authorized" if policy == "read_only" else "FOREIGN KEY constraint failed"
    with pytest.raises(forklite.SqliteError, match=words):
        run(ORPHAN)


@pytest.mark.parametrize("pool_size", [0, 1])
@pytest.mark.parametrize("policy", [*PRESETS, "trusted"])
def test_a_snapshot_enforces_them(policy, pool_size):
    db = forklite.loads(image(), policy=policy, pool_size=pool_size)
    base = db.head
    for _ in range(3):
        assert base.query(KEYS) == [(1,)]
        held(base.execute, policy)
        with base.begin() as tx:
            assert tx.query(KEYS) == [(1,)]
            held(tx.execute, policy)
    assert (db.stats()["pool_reused"] > 0) == (pool_size > 0)
    if policy != "read_only":
        assert base.execute("DELETE FROM parent").query(CHILDREN) == []


@pytest.mark.parametrize("pool_size", [0, 1])
@pytest.mark.parametrize("policy", [*PRESETS, "trusted"])
def test_a_fork_turns_them_off_for_itself(policy, pool_size):
    base = forklite.loads(image(), policy=policy, pool_size=pool_size).head
    with base.fork() as fork:
        assert fork.query(KEYS) == [(1,)]
        with pytest.raises(forklite.SqliteError, match="FOREIGN KEY constraint failed"):
            fork.execute(ORPHAN)
        # Not while a transaction is open.
        fork.executescript(f"BEGIN; {OFF}; COMMIT")
        assert fork.query(KEYS) == [(1,)]
        fork.execute(OFF)
        assert fork.query(KEYS) == [(0,)]
        assert fork.execute(ORPHAN) == 1
        loose = fork.snapshot()
        with fork.fork() as other:
            assert other.query(KEYS) == [(1,)]
    for snapshot in (loose, base):
        assert snapshot.query(KEYS) == [(1,)]
        held(snapshot.execute, policy)
    assert loose.query(CHILDREN) == [(1,), (999,)]


@pytest.mark.parametrize("pool_size", [0, 1])
@pytest.mark.parametrize("policy", PRESETS)
def test_a_preset_does_not_let_them_be_turned_off(policy, pool_size):
    base = forklite.loads(image(), policy=policy, pool_size=pool_size).head
    for run in (base.query, base.execute, base.executescript):
        with pytest.raises(forklite.SqliteError, match="not authorized"):
            run(OFF)
        assert base.query(KEYS) == [(1,)]


@pytest.mark.parametrize("pool_size", [0, 1])
def test_under_trusted_a_snapshot_is_not_the_place_to_turn_them_off(pool_size):
    base = forklite.loads(image(), policy="trusted", pool_size=pool_size).head
    # SQLite ignores the statement inside a transaction.
    for run in (base.execute, base.executescript):
        assert run(OFF).query(KEYS) == [(1,)]
        held(base.execute, "trusted")
    with base.begin() as tx:
        tx.execute(OFF)
        assert tx.query(KEYS) == [(1,)]
    # A `query` is in none, so the statement holds, and with a pool the next
    # call has the connection it was run on. This is a known gap and no rule:
    # X19 in docs/correctness.md. Closing it changes the last line, to 1.
    base.query(OFF)
    assert base.query(KEYS) == [(0 if pool_size else 1,)]


@pytest.mark.parametrize("policy", PRESETS)
def test_an_episode_enforces_them_always(policy):
    episode = Environment.loads(image(), policy=policy).episode()
    for _ in range(2):
        assert episode.sql(KEYS) == [(1,)]
        held(episode.sql, policy)
        for off in (OFF, "PRAGMA foreign_keys(0)", "PRAGMA main.foreign_keys = 0"):
            with pytest.raises(forklite.SqliteError, match="not authorized"):
                episode.sql(off)
    assert episode.sql(CHILDREN) == [(1,)]


@pytest.mark.parametrize("policy", [*PRESETS, "trusted"])
def test_rows_of_a_file_that_break_a_key_stay_and_are_listed(policy):
    base = forklite.loads(image(ORPHAN), policy=policy).head
    assert base.query(CHILDREN) == [(1,), (999,)]
    assert base.query(CHECK) == [("child", 2, "parent", 0)]
    held(base.execute, policy)
    assert forklite.loads(image(), policy=policy).head.query(CHECK) == []


def test_what_else_the_build_does_in_its_own_way():
    with forklite.Database().fork() as fork:
        with pytest.raises(forklite.SqliteError, match="no such function: sqrt"):
            fork.query("SELECT sqrt(4)")
        for module in ("fts3", "fts4"):
            fork.executescript(
                f"""
                CREATE VIRTUAL TABLE {module}_words USING {module}(body);
                INSERT INTO {module}_words VALUES ('red'), ('red blue'), ('green');
                """
            )

            def found(words):
                sql = f"SELECT body FROM {module}_words WHERE body MATCH ? ORDER BY rowid"
                return [body for (body,) in fork.query(sql, (words,))]

            assert found("red NOT blue") == ["red"]
            assert found("red -blue") == ["red blue"]
            assert found("(red OR green) AND blue") == ["red blue"]
