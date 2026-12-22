"""Every snapshot must equal an independent copy made by stock SQLite.

A port of forklite/tests/differential.rs. Each snapshot has a twin: a
`sqlite3` connection of the standard library holding a copy made with the
backup API. Random statements run on the snapshot and on a copy of its
twin, and the two must agree on which statements failed, on every row of
every table and on the schema.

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
            f"{rng.randrange(1_000_000_000)}, {rng.randrange(1_000)}, "
            f"hex(zeroblob({pad_len(rng)})))"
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
            f"INSERT INTO t{t}(k, u, v, pad) "
            f"SELECT k, u + {rng.randrange(3) * 500_000_000}, v, pad "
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
    """Statements for one transaction, some of them inside a savepoint that
    is rolled back."""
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


def rows_to_insert(rng):
    """A statement with placeholders and the rows to run it with. A row may
    repeat a key of the table or of the rows before it."""
    t = rng.randrange(TABLE_SLOTS)
    sql = f"INSERT INTO t{t}(k, u, v, pad) VALUES (?, ?, :v, ?)"
    rows = [
        (rng.randrange(50), rng.randrange(2_000), rng.randrange(1_000), "p" * pad_len(rng))
        for _ in range(rng.randrange(6))
    ]
    return sql, rows


SCHEMA = "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name"


def dump(query):
    """The schema and the ordered contents of every table. `query` returns
    the rows of a statement."""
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


def ran(target, sql, errors):
    """Whether the statement ran on `target`, which is a callable."""
    try:
        target(sql)
        return True
    except errors:
        return False


class Harness:
    def __init__(self, seed, options, root, twin):
        self.seed, self.step = seed, 0
        self.options = options
        self.nodes = [(root, twin)]

    def fail(self, what):
        pytest.fail(f"seed {self.seed} step {self.step}: {what}")

    def compare(self, what, actual, expected):
        if actual != expected:
            for (name, ours), (_, theirs) in zip(actual, expected):
                if ours != theirs:
                    self.fail(
                        f"{what}: {name} differs from its twin "
                        f"({len(ours)} rows against {len(theirs)})"
                    )
            self.fail(f"{what}: different set of tables")

    def verify(self, at):
        snapshot, twin = self.nodes[at]
        expected = twin_dump(twin)
        self.compare(f"node {at}, pooled read", dump(snapshot.query), expected)
        # A policy refuses the check to the SQL of a pooled call. Under one
        # the new connection of the fork makes it, which is under none.
        trusted = self.options["policy"] == "trusted"
        check = snapshot.query("PRAGMA integrity_check") if trusted else None
        with snapshot.fork() as fork:
            self.compare(f"node {at}, new connection", dump(fork.query), expected)
            if not trusted:
                check = fork.query("PRAGMA integrity_check")
        if check != [("ok",)]:
            self.fail(f"node {at}: integrity_check says {check}")
        # The image, read by a SQLite that is not this package's.
        stock = sqlite3.connect(":memory:")
        stock.deserialize(snapshot.to_bytes())
        self.compare(f"node {at}, the image read by sqlite3", twin_dump(stock), expected)
        stock.close()

    def verify_all(self):
        for at in range(len(self.nodes)):
            self.verify(at)

    def add(self, snapshot, twin):
        self.nodes.append((snapshot, twin))
        self.verify(len(self.nodes) - 1)

    def one_transaction(self, parent, rng):
        """A script in one transaction on a pooled connection, in each of
        its three forms."""
        work = script(rng)
        snapshot, parent_twin = self.nodes[parent]
        twin = deep_copy(parent_twin)
        twin.execute("BEGIN")
        expected = [ran(twin.execute, sql, sqlite3.Error) for sql in work]
        twin.execute("COMMIT")
        form = self.step % 3
        if form == 0:
            with snapshot.begin() as tx:
                outcome = [ran(tx.execute, sql, forklite.SqliteError) for sql in work]
            child = tx.snapshot
        elif form == 1:
            tx = snapshot.begin()
            outcome = [ran(tx.execute, sql, forklite.SqliteError) for sql in work]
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
                said = "succeeded" if child else "failed"
                self.fail(f"executescript {said}, the twin did not: {work}")
            if child is None:
                self.verify(parent)
                return
            outcome = expected
        for sql, ours, theirs in zip(work, outcome, expected):
            if ours != theirs:
                said = "succeeded" if ours else "failed"
                self.fail(f"`{sql}` {said} here but not on the twin")
        self.add(child, twin)

    def one_by_one(self, parent, rng):
        """Each statement in a call and a transaction of its own. One that
        fails leaves the snapshot it ran on."""
        snapshot, parent_twin = self.nodes[parent]
        twin = deep_copy(parent_twin)
        for _ in range(1 + rng.randrange(5)):
            sql = statement(rng)
            expected = ran(twin.execute, sql, sqlite3.Error)
            try:
                snapshot = snapshot.execute(sql)
                ours = True
            except forklite.SqliteError:
                ours = False
            if ours != expected:
                said = "succeeded" if ours else "failed"
                self.fail(f"`{sql}` {said} here but not on the twin")
        self.add(snapshot, twin)

    def many_rows(self, parent, rng):
        """One statement run once per row, all in one transaction. A row
        that fails takes the rows before it with it."""
        sql, rows = rows_to_insert(rng)
        snapshot, parent_twin = self.nodes[parent]
        twin = deep_copy(parent_twin)
        twin.execute("BEGIN")
        try:
            # The standard module takes a sequence for named placeholders
            # only with a warning, so the twin gets the same statement with
            # the name taken away.
            twin.executemany(sql.replace(":v", "?"), rows)
            twin.execute("COMMIT")
            expected = True
        except sqlite3.Error:
            twin.execute("ROLLBACK")
            expected = False
        try:
            child = snapshot.executemany(sql, rows)
        except forklite.SqliteError:
            child = None
        if (child is not None) != expected:
            said = "succeeded" if child else "failed"
            self.fail(f"executemany {said}, the twin did not: {sql} {rows}")
        if child is None:
            self.verify(parent)
        else:
            self.add(child, twin)

    def discarded_work(self, parent, rng):
        """Work that is thrown away leaves its snapshot as it was."""
        work = script(rng)
        snapshot, _ = self.nodes[parent]
        form = self.step % 4
        if form == 0:
            tx = snapshot.begin()
            for sql in work:
                ran(tx.execute, sql, forklite.SqliteError)
            tx.rollback()
        elif form == 1:
            with pytest.raises(ZeroDivisionError):
                with snapshot.begin() as tx:
                    for sql in work:
                        ran(tx.execute, sql, forklite.SqliteError)
                    raise ZeroDivisionError
        elif form == 2:
            tx = snapshot.begin()
            for sql in work:
                ran(tx.execute, sql, forklite.SqliteError)
            del tx  # dropped with neither a commit nor a rollback
        else:
            for sql in work:
                ran(snapshot.query, sql, forklite.SqliteError)  # a read discards what it writes
        self.verify(parent)

    def fork(self, parent, rng):
        """A connection of its own, with the transactions of the SQL and a
        snapshot after each script."""
        snapshot, parent_twin = self.nodes[parent]
        fork = snapshot.fork()
        twin = deep_copy(parent_twin)
        taken = []
        for _ in range(1 + rng.randrange(3)):
            work = script(rng)
            wrap = (None, "COMMIT", "ROLLBACK")[rng.randrange(3)]
            if wrap:
                fork.execute("BEGIN")
                twin.execute("BEGIN")
            for sql in work:
                ours = ran(fork.execute, sql, forklite.SqliteError)
                theirs = ran(twin.execute, sql, sqlite3.Error)
                if ours != theirs:
                    said = "succeeded" if ours else "failed"
                    self.fail(f"fork: `{sql}` {said} here but not on the twin")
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
            # Left open: closing the fork has to discard it.
            fork.execute("BEGIN")
            for sql in script(rng):
                ran(fork.execute, sql, forklite.SqliteError)
        fork.close()
        for at in taken:
            self.verify(at)
        self.verify(parent)

    def reload(self, parent):
        """The image of a snapshot is a database of its own."""
        snapshot, twin = self.nodes[parent]
        db = forklite.loads(snapshot.to_bytes(), **self.options)
        self.add(db.head, deep_copy(twin))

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
    assert all(ran(twin.execute, sql, sqlite3.Error) for sql in setup)
    twin.execute("COMMIT")
    with db.head.begin() as tx:
        assert all(ran(tx.execute, sql, forklite.SqliteError) for sql in setup)
    old = db.promote(tx.snapshot)
    assert old.query("SELECT count(*) FROM sqlite_schema") == [(0,)]

    h = Harness(seed, options, db.head, twin)
    h.verify(0)
    for step in range(1, steps + 1):
        h.step = step
        parent = rng.randrange(len(h.nodes))
        pick = rng.randrange(100)
        if pick < 28:
            h.one_transaction(parent, rng)
        elif pick < 42:
            h.one_by_one(parent, rng)
        elif pick < 50:
            h.many_rows(parent, rng)
        elif pick < 60:
            h.discarded_work(parent, rng)
        elif pick < 80:
            h.fork(parent, rng)
        elif pick < 85:
            h.reload(parent)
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


# Every run is made twice: with no policy, where the integrity check is on
# the pooled connection, and under the policy a database has unless it is
# opened with another. Every statement of a run is one that policy allows,
# so it has to succeed or fail as it does on the twin, which has none.
POLICIES = pytest.mark.parametrize("policy", ["trusted", "dml_ddl"])


@POLICIES
@pytest.mark.parametrize("seed", [FIRST + n for n in (1, 2, 3)])
def test_snapshots_match_twins_with_a_connection_pool(seed, policy):
    db = explore(seed, rows=120, steps=120, max_nodes=20, pool_size=4, policy=policy)
    stats = db.stats()
    assert stats["pool_reused"] > stats["pool_opened"], stats


@POLICIES
@pytest.mark.parametrize("seed", [FIRST + n for n in (11, 12)])
def test_snapshots_match_twins_with_a_pool_of_one(seed, policy):
    # Every pooled call reuses the same connection, so each has to drop the
    # pages cached by the one before, and a statement the connection kept
    # compiled meets a schema it was not compiled for.
    explore(seed, rows=120, steps=120, max_nodes=20, pool_size=1, policy=policy)


@POLICIES
@pytest.mark.parametrize("seed", [FIRST + 21])
def test_snapshots_match_twins_without_a_pool(seed, policy):
    db = explore(
        seed, rows=120, steps=100, max_nodes=20, pool_size=0, lookaside=False, policy=policy
    )
    assert db.stats()["pool_reused"] == 0


@POLICIES
@pytest.mark.parametrize("seed", [FIRST + 31])
def test_snapshots_match_twins_when_the_cache_spills(seed, policy):
    # Eight pages of cache: dirty pages reach the page table in the middle of
    # a transaction, so rollbacks have to restore them from the journal.
    explore(seed, rows=120, steps=100, max_nodes=20, pool_size=2, cache_pages=8, policy=policy)


def test_a_cached_statement_sees_columns_added_since_it_was_compiled():
    # One connection serves every call, and it keeps compiled statements.
    # SQLite compiles `SELECT *` again on its first step after the schema
    # changed, so the columns have to be read after that step, not before.
    # The oracle above found this on an earlier version of the bindings.
    db = forklite.Database(pool_size=1)
    base = db.head.executescript(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, 2)"
    )
    read = "SELECT * FROM t"
    assert base.query(read) == [(1, 2)]
    child = base.execute("ALTER TABLE t ADD COLUMN extra INTEGER DEFAULT 7")
    assert child.query(read) == [(1, 2, 7)]
    assert child.query_dicts(read) == [{"id": 1, "v": 2, "extra": 7}]
    assert child.query_dicts(read + " WHERE id = 0") == []
    # And inside one transaction, where the statement is compiled before
    # the schema changes and stepped after.
    with base.begin() as tx:
        assert tx.query(read) == [(1, 2)]
        tx.execute("ALTER TABLE t ADD COLUMN other TEXT DEFAULT 'x'")
        assert tx.query(read) == [(1, 2, "x")]
        assert tx.query_dicts(read) == [{"id": 1, "v": 2, "other": "x"}]
    assert tx.snapshot.query(read) == [(1, 2, "x")]
    with base.fork() as fork:
        assert fork.query(read) == [(1, 2)]
        fork.execute("ALTER TABLE t ADD COLUMN third TEXT DEFAULT 'y'")
        assert fork.query_dicts(read) == [{"id": 1, "v": 2, "third": "y"}]
    # And back, on the same connection.
    assert base.query(read) == [(1, 2)]
    assert base.query_dicts(read) == [{"id": 1, "v": 2}]
