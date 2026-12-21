"""Every snapshot must equal an independent copy made by stock SQLite.

A port of forklite/tests/differential.rs. Each snapshot has a twin: a
`sqlite3` connection of the standard library holding a copy made with the
backup API. Random statements run on a branch and on a copy of its twin, and
the two must agree on which statements failed, on every row of every table
and on the schema.

The twin runs the SQLite that Python ships, which is not the version this
package bundles. So outcomes and contents are compared, never error text.
"""

import os
import random
import sqlite3

import pytest

import forklite

TABLE_SLOTS = 5


def create_table(t):
    return (
        f"CREATE TABLE IF NOT EXISTS t{t}("
        f"id INTEGER PRIMARY KEY, k INTEGER, u INTEGER UNIQUE, v INTEGER, pad TEXT)"
    )


def pad_len(rng):
    # Mostly small, sometimes long enough for overflow pages.
    return 1_500 + rng.randrange(3_000) if rng.randrange(100) < 8 else rng.randrange(200)


def statement(rng):
    """One random statement. It may fail; the twin must fail too."""
    t = rng.randrange(TABLE_SLOTS)
    m, r = 2 + rng.randrange(40), rng.randrange(4)
    pick = rng.randrange(100)
    if pick < 30:
        return (
            f"INSERT INTO t{t}(k, u, v, pad) VALUES ({rng.randrange(50)}, "
            f"{rng.randrange(1_000_000_000)}, {rng.randrange(1_000)}, hex(zeroblob({pad_len(rng)})))"
        )
    if pick < 50:
        return f"UPDATE t{t} SET v = v + {1 + rng.randrange(9)} WHERE id % {m} = {r}"
    if pick < 62:
        return f"UPDATE t{t} SET pad = hex(zeroblob({pad_len(rng)})) WHERE id % {m} = {r}"
    if pick < 74:
        return f"DELETE FROM t{t} WHERE id % {m} = {r}"
    if pick < 79:
        # Changes some rows and then hits the UNIQUE index.
        return f"UPDATE t{t} SET u = {rng.randrange(1_000_000)} WHERE id % {m} = {r}"
    if pick < 84:
        return (
            f"INSERT INTO t{t}(k, u, v, pad) SELECT k, u + {rng.randrange(3) * 500_000_000}, v, pad "
            f"FROM t{rng.randrange(TABLE_SLOTS)} WHERE id % {m} = {r}"
        )
    if pick < 88:
        return create_table(t)
    if pick < 90:
        return f"DROP TABLE IF EXISTS t{t}"
    if pick < 94:
        return f"CREATE INDEX IF NOT EXISTS i{t}_v ON t{t}(v, k)"
    if pick < 96:
        return f"DROP INDEX IF EXISTS i{t}_v"
    if pick < 98:
        return f"ALTER TABLE t{t} ADD COLUMN extra{rng.randrange(3)} INTEGER DEFAULT 7"
    return f"CREATE INDEX IF NOT EXISTS i{t}_k ON t{t}(k)"


def script(rng):
    out = []
    for _ in range(1 + rng.randrange(6)):
        if rng.randrange(100) < 15:
            out.append("SAVEPOINT sp")
            out.extend(statement(rng) for _ in range(1 + rng.randrange(3)))
            out.append("ROLLBACK TO sp")
            out.append("RELEASE sp")
        else:
            out.append(statement(rng))
    return out


def run(target, work, errors):
    """Runs each statement and records which ones failed."""
    outcome = []
    for sql in work:
        try:
            target.execute(sql)
            outcome.append(True)
        except errors:
            outcome.append(False)
    return outcome


SCHEMA = "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name"


def dump(query):
    """Schema plus the ordered contents of every table. `query` returns rows."""
    schema = [tuple(row) for row in query(SCHEMA)]
    out = [
        (name, [tuple(row) for row in query(f'SELECT * FROM "{name}" ORDER BY id')])
        for kind, name, _, _ in schema
        if kind == "table"
    ]
    out.append(("sqlite_schema", schema))
    return out


def twin_dump(twin):
    return dump(lambda sql: twin.execute(sql).fetchall())


def deep_copy(twin):
    copy = sqlite3.connect(":memory:", isolation_level=None)
    twin.backup(copy)
    return copy


class Harness:
    def __init__(self, seed, db, root, twin):
        self.seed, self.step = seed, 0
        self.db = db
        self.nodes = [(root, twin)]

    def fail(self, what):
        pytest.fail(f"seed {self.seed} step {self.step}: {what}")

    def compare(self, what, actual, expected):
        if actual != expected:
            for (name, ours), (_, theirs) in zip(actual, expected):
                if ours != theirs:
                    self.fail(f"{what}: {name} differs from its twin ({len(ours)} rows against {len(theirs)})")
            self.fail(f"{what}: different set of tables")

    def verify(self, at):
        snapshot, twin = self.nodes[at]
        expected = twin_dump(twin)
        self.compare(f"node {at}, pooled read", dump(snapshot.query), expected)
        check = snapshot.query("PRAGMA integrity_check")
        if check != [("ok",)]:
            self.fail(f"node {at}: integrity_check says {check}")
        with snapshot.fork() as fork:
            self.compare(f"node {at}, new connection", dump(fork.query), expected)

    def verify_all(self):
        for at in range(len(self.nodes)):
            self.verify(at)

    def same_outcome(self, what, ours, theirs, work):
        for sql, a, b in zip(work, ours, theirs):
            if a != b:
                self.fail(f"{what}: `{sql}` {'succeeded' if a else 'failed'} here but not on the twin")

    def apply(self, parent, rng):
        """One transaction on a pooled connection, in each of its three forms."""
        work = script(rng)
        snapshot, parent_twin = self.nodes[parent]
        twin = deep_copy(parent_twin)
        twin.execute("BEGIN")
        expected = run(twin, work, sqlite3.Error)
        twin.execute("COMMIT")
        form = self.step % 3
        if form == 0:
            with snapshot.begin() as tx:
                outcome = run(tx, work, forklite.SqliteError)
            child = tx.snapshot
        elif form == 1:
            tx = snapshot.begin()
            outcome = run(tx, work, forklite.SqliteError)
            child = tx.commit()
        else:
            # The whole script in one call. SQLite stops a script at its
            # first error and the call then keeps nothing, so it must fail
            # exactly when some statement failed on the twin, and only a
            # script that ran to its end has a child to compare.
            try:
                child = snapshot.executescript(";".join(work))
            except forklite.SqliteError:
                child = None
            if (child is not None) != all(expected):
                self.fail(f"executescript {'succeeded' if child else 'failed'}, the twin did not: {work}")
            if child is None:
                self.verify(parent)
                return
            outcome = expected
        self.same_outcome("apply", outcome, expected, work)
        self.nodes.append((child, twin))
        self.verify(len(self.nodes) - 1)

    def discarded_work(self, parent, rng):
        """Work that is thrown away must leave the parent as it was."""
        work = script(rng)
        snapshot, _ = self.nodes[parent]
        form = self.step % 4
        if form == 0:
            tx = snapshot.begin()
            run(tx, work, forklite.SqliteError)
            tx.rollback()
        elif form == 1:
            with pytest.raises(ZeroDivisionError):
                with snapshot.begin() as tx:
                    run(tx, work, forklite.SqliteError)
                    raise ZeroDivisionError
        elif form == 2:
            tx = snapshot.begin()
            run(tx, work, forklite.SqliteError)
            del tx  # dropped without commit or rollback
        else:
            for sql in work:
                try:
                    snapshot.query(sql)  # a read discards what it writes
                except forklite.SqliteError:
                    pass
        self.verify(parent)

    def fork(self, parent, rng):
        """A dedicated connection with explicit transactions and snapshots."""
        snapshot, parent_twin = self.nodes[parent]
        fork = snapshot.fork()
        twin = deep_copy(parent_twin)
        taken = []
        for _ in range(1 + rng.randrange(3)):
            work = script(rng)
            wrap = [None, None, None, None, "COMMIT", "COMMIT", "COMMIT", "ROLLBACK", "ROLLBACK", "ROLLBACK"][
                rng.randrange(10)
            ]
            if wrap:
                fork.execute("BEGIN")
                twin.execute("BEGIN")
            ours = run(fork, work, forklite.SqliteError)
            theirs = run(twin, work, sqlite3.Error)
            self.same_outcome("fork", ours, theirs, work)
            if wrap:
                fork.execute(wrap)
                twin.execute(wrap)
            if rng.randrange(100) < 10:
                fork.execute("VACUUM")
                twin.execute("VACUUM")
            # Freeze here and keep writing: the snapshot must not move.
            self.nodes.append((fork.snapshot(), deep_copy(twin)))
            taken.append(len(self.nodes) - 1)
        if rng.randrange(100) < 40:
            fork.execute("BEGIN")
            # Left open: closing the fork has to discard it.
            run(fork, script(rng), forklite.SqliteError)
        fork.close()
        for at in taken:
            self.verify(at)
        self.verify(parent)

    def discard(self, rng):
        if len(self.nodes) > 1:
            at = 1 + rng.randrange(len(self.nodes) - 1)
            self.nodes[at] = self.nodes[-1]
            self.nodes.pop()


def explore(seed, rows, steps, max_nodes, **options):
    rng = random.Random(seed)
    db = forklite.Database(**options)
    twin = sqlite3.connect(":memory:", isolation_level=None)
    setup = []
    for t in range(3):
        setup.append(create_table(t))
        setup.append(f"CREATE INDEX i{t}_k ON t{t}(k)")
        for row in range(1, rows + 1):
            setup.append(
                f"INSERT INTO t{t} VALUES ({row}, {row % 50}, {row * 7 + t}, "
                f"{rng.randrange(1_000)}, hex(zeroblob({rng.randrange(160)})))"
            )
    twin.execute("BEGIN")
    assert all(run(twin, setup, sqlite3.Error))
    twin.execute("COMMIT")
    with db.head.begin() as tx:
        assert all(run(tx, setup, forklite.SqliteError))
    db.promote(tx.snapshot)

    h = Harness(seed, db, db.head, twin)
    h.verify(0)
    for step in range(1, steps + 1):
        h.step = step
        parent = rng.randrange(len(h.nodes))
        pick = rng.randrange(100)
        if pick < 50:
            h.apply(parent, rng)
        elif pick < 60:
            h.discarded_work(parent, rng)
        elif pick < 85:
            h.fork(parent, rng)
        else:
            h.discard(rng)
        while len(h.nodes) > max_nodes:
            h.discard(rng)
        if step % 20 == 0:
            h.verify_all()
    h.verify_all()
    return db


# FORKLITE_FIRST_SEED moves every seed, so a scheduled run covers new ground.
FIRST = int(os.environ.get("FORKLITE_FIRST_SEED", "0"))


@pytest.mark.parametrize("seed", [FIRST + n for n in (1, 2, 3)])
def test_snapshots_match_twins_with_a_connection_pool(seed):
    db = explore(seed, rows=120, steps=120, max_nodes=20, pool_size=4)
    stats = db.stats()
    assert stats["pool_reused"] > stats["pool_opened"], stats


@pytest.mark.parametrize("seed", [FIRST + n for n in (11, 12)])
def test_snapshots_match_twins_with_a_pool_of_one(seed):
    # Every pooled call reuses the same connection, so each has to drop the
    # pages cached by the one before.
    explore(seed, rows=120, steps=120, max_nodes=20, pool_size=1)


@pytest.mark.parametrize("seed", [FIRST + 21])
def test_snapshots_match_twins_without_a_pool(seed):
    db = explore(seed, rows=120, steps=100, max_nodes=20, pool_size=0, lookaside=False)
    assert db.stats()["pool_reused"] == 0


@pytest.mark.parametrize("seed", [FIRST + 31])
def test_snapshots_match_twins_when_the_cache_spills(seed):
    # Eight pages of cache: dirty pages reach the page table in the middle of
    # a transaction, so rollbacks have to restore them from the journal.
    explore(seed, rows=120, steps=100, max_nodes=20, pool_size=2, cache_pages=8)
