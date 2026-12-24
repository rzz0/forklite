"""What a database says of itself, and which database a snapshot is of.

A layer over this package that takes a database from its caller has to know
what the caller opened: under which policy its SQL runs, with what deadline
and quota, and how many connections it keeps. And it has to tell a snapshot
of that database from one of another, because a snapshot runs its SQL under
what its own database was opened with, whoever holds it.
"""

import sqlite3

import pytest

import forklite

SCHEMA = """
CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
INSERT INTO users VALUES (1, 'Ada'), (2, 'Grace'), (3, 'Edsger');
"""
ROWS = "SELECT id FROM users ORDER BY id LIMIT ?"


def image():
    stock = sqlite3.connect(":memory:")
    stock.executescript(SCHEMA)
    data = stock.serialize()
    stock.close()
    return data


def ways_to_open(tmp_path):
    path = tmp_path / "users.db"
    path.write_bytes(image())
    return (
        lambda **options: forklite.Database(**options),
        lambda **options: forklite.load(path, **options),
        lambda **options: forklite.loads(image(), **options),
    )


def said(db):
    return (db.pool_size, db.policy, db.deadline, db.quota_pages)


def test_a_database_says_what_it_was_opened_with(tmp_path):
    for open_one in ways_to_open(tmp_path):
        # What it has unless it is told.
        assert said(open_one()) == (16, "dml_ddl", None, None)
        assert said(open_one(deadline=None, quota_pages=None)) == (16, "dml_ddl", None, None)
        for pool_size in (0, 1, 3, 64):
            assert open_one(pool_size=pool_size).pool_size == pool_size
        for policy in ("trusted", "read_only", "dml", "dml_ddl"):
            assert open_one(policy=policy).policy == policy
        for quota_pages in (0, 1, 16_384, 2**40):
            assert open_one(quota_pages=quota_pages).quota_pages == quota_pages
        for deadline in (0, 0.001, 0.1, 0.25, 2.5, 30, 3600.0, 1e9):
            given = open_one(deadline=deadline).deadline
            # In seconds, a float whatever it was given as.
            assert type(given) is float and given == deadline
        # Time is kept to the nanosecond.
        assert abs(open_one(deadline=1 / 3).deadline - 1 / 3) < 1e-9
        # Each is its own, and all of them at once.
        db = open_one(pool_size=2, policy="dml", deadline=30.0, quota_pages=16_384)
        assert said(db) == (2, "dml", 30.0, 16_384)
        assert type(db.pool_size) is int and type(db.quota_pages) is int


def test_what_a_database_says_is_what_holds_its_sql():
    # The four are not a note beside the database: each is the option its
    # calls run with.
    db = forklite.loads(image(), pool_size=0, policy="read_only", deadline=0.05, quota_pages=0)
    assert said(db) == (0, "read_only", 0.05, 0)
    base = db.head
    base.query(ROWS, (3,))
    base.query(ROWS, (3,))
    assert db.stats()["pool_opened"] == 2 and db.stats()["pooled_connections"] == 0
    with pytest.raises(forklite.SqliteError) as refused:
        base.execute("DELETE FROM users")
    assert refused.value.code == sqlite3.SQLITE_AUTH
    # Seconds of work, and an end: with no deadline it fails the test, where
    # a statement with no end would hang it.
    too_long = (
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 60000000) "
        "SELECT count(*) FROM c"
    )
    with pytest.raises(forklite.SqliteError) as stopped:
        base.query(too_long)
    assert stopped.value.code == sqlite3.SQLITE_INTERRUPT
    writes = forklite.loads(image(), quota_pages=0)
    with pytest.raises(forklite.SqliteError) as full:
        writes.head.execute("DELETE FROM users")
    assert full.value.code == sqlite3.SQLITE_FULL


def test_what_a_database_says_cannot_be_set():
    db = forklite.Database()
    for name, value in (
        ("pool_size", 1),
        ("policy", "trusted"),
        ("deadline", None),
        ("quota_pages", None),
    ):
        with pytest.raises(AttributeError):
            setattr(db, name, value)
    assert said(db) == (16, "dml_ddl", None, None)


def derived(db):
    """A snapshot of the database from every way to come by one, by name."""
    base = db.head
    with base.begin() as in_a_block:
        in_a_block.execute("DELETE FROM users WHERE id = 3")
    by_hand = base.begin()
    by_hand.execute("DELETE FROM users WHERE id = 2")
    committed = by_hand.commit()
    with base.fork() as fork, fork.fork() as inner, db.fork() as from_db:
        fork.execute("DELETE FROM users WHERE id = 1")
        from_forks = {
            "Fork.snapshot": fork.snapshot(),
            "a fork of a fork": inner.snapshot(),
            "Database.fork": from_db.snapshot(),
        }
    child = base.execute("DELETE FROM users WHERE id = 2")
    replaced = db.promote(child)
    out = {
        "Database.head": base,
        "Snapshot.execute": child,
        "Snapshot.executemany": base.executemany("DELETE FROM users WHERE id = ?", [(1,)]),
        "Snapshot.executescript": base.executescript("DELETE FROM users"),
        "a snapshot of a snapshot": child.execute("DELETE FROM users WHERE id = 1"),
        "Transaction.snapshot": in_a_block.snapshot,
        "Transaction.commit": committed,
        "Transaction.snapshot, after commit": by_hand.snapshot,
        **from_forks,
        "what promote returned": replaced,
        "the head after a promote": db.head,
    }
    db.promote(base)
    return out


def test_every_snapshot_is_of_the_database_it_came_from_and_of_no_other(tmp_path):
    # Three databases with the same contents, told apart by how many rows
    # they hand over: what a snapshot is said to be of is what holds it.
    dbs = [open_one(max_rows=most) for most, open_one in enumerate(ways_to_open(tmp_path), 1)]
    # The first was opened empty.
    with dbs[0].fork() as fork:
        fork.executescript(SCHEMA)
        dbs[0].promote(fork.snapshot())
    paths = None
    for db in dbs:
        snapshots = derived(db)
        paths = paths or set(snapshots)
        assert set(snapshots) == paths and len(paths) == 13
        for path, snapshot in snapshots.items():
            for other in dbs:
                assert snapshot.is_of(other) == (other is db), path
            # And it runs under that database: its limit, and no other's.
            most = dbs.index(db) + 1
            fill = snapshot.fork()
            fill.executescript(
                "DELETE FROM users; INSERT INTO users VALUES (1, 'a'), (2, 'b'), (3, 'c')"
            )
            full = fill.snapshot()
            fill.close()
            assert full.is_of(db), path
            assert len(full.query(ROWS, (most,))) == most, path
            if most < 3:
                with pytest.raises(forklite.LimitError):
                    full.query(ROWS, (most + 1,))


def test_a_snapshot_another_database_promoted_is_of_that_database():
    # `promote` takes a snapshot of any database, and gives its contents the
    # options of the database that promoted it. The mark says the same: what
    # comes out is of the database that promoted.
    one = forklite.loads(image(), max_rows=1)
    two = forklite.Database(max_rows=2)
    foreign = one.head
    replaced = two.promote(foreign)
    head = two.head
    assert head.same_as(foreign)
    for snapshot in (replaced, head, head.execute("DELETE FROM users WHERE id = 3")):
        assert snapshot.is_of(two) and not snapshot.is_of(one)
    assert foreign.is_of(one) and not foreign.is_of(two)
    # Two rows from the head of `two`, and one from the same version held
    # as a snapshot of `one`.
    assert len(head.query(ROWS, (2,))) == 2
    with pytest.raises(forklite.LimitError):
        foreign.query(ROWS, (2,))
    assert not two.compare_and_promote(replaced, foreign)
    assert two.compare_and_promote(head, one.head.execute("DELETE FROM users"))
    assert two.head.is_of(two) and not two.head.is_of(one)


def test_a_promoted_snapshot_is_held_to_what_its_new_database_was_opened_with():
    # In both directions: the snapshot the caller has stays with the
    # database it was of, and what `promote` makes of it does not.
    too_long = (
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 100000) "
        "SELECT count(*) FROM c"
    )
    for option, call, code in (
        ({"policy": "read_only"}, lambda s: s.execute("DELETE FROM users"), sqlite3.SQLITE_AUTH),
        ({"deadline": 0}, lambda s: s.query(too_long), sqlite3.SQLITE_INTERRUPT),
        ({"quota_pages": 0}, lambda s: s.execute("DELETE FROM users"), sqlite3.SQLITE_FULL),
    ):
        free = forklite.loads(image(), policy="trusted")
        bound = forklite.loads(image(), **option)
        from_free, from_bound = free.head, bound.head
        assert bound.compare_and_promote(from_bound, from_free)
        free.promote(from_bound)
        for snapshot in (bound.head, from_bound):
            with pytest.raises(forklite.SqliteError) as refused:
                call(snapshot)
            assert refused.value.code == code, option
        for snapshot in (free.head, from_free):
            call(snapshot)


def test_a_comparison_is_of_versions_and_not_of_databases():
    one, two = forklite.loads(image()), forklite.loads(image())
    foreign, own = one.head, two.head
    # The contents are equal, and the versions are two.
    assert not two.compare_and_promote(foreign, foreign) and two.head.same_as(own)
    assert two.compare_and_promote(own, foreign)
    # The head is that version now, also as a snapshot of the other database.
    assert not foreign.is_of(two) and two.compare_and_promote(foreign, own)
    assert two.head.same_as(own) and one.head.same_as(foreign)


def test_the_same_contents_are_not_the_same_database():
    one = forklite.loads(image())
    base = one.head
    again = forklite.loads(base.to_bytes())
    assert again.head.to_bytes() == base.to_bytes()
    assert not again.head.is_of(one) and not base.is_of(again)
    # Nor do two snapshots of one database have to share a version.
    with one.fork() as fork:
        fork.executescript("DROP TABLE users; CREATE TABLE other(a)")
        apart = fork.snapshot()
    assert apart.is_of(one) and not apart.same_as(base)


def test_every_database_has_a_mark_of_its_own():
    dbs = [forklite.Database() for _ in range(40)]
    heads = [db.head for db in dbs]
    for at, head in enumerate(heads):
        assert [head.is_of(db) for db in dbs] == [other == at for other in range(len(dbs))]
    # A snapshot keeps the mark when nothing else holds its database.
    kept, db = heads[0], dbs[0]
    assert kept.is_of(db)
    del dbs, heads, db
    assert kept.query("SELECT 1") == [(1,)]


def test_it_is_asked_of_a_database_and_of_nothing_else():
    db = forklite.Database()
    base = db.head
    for wrong in (base, None, "db", forklite.Database):
        with pytest.raises(TypeError):
            base.is_of(wrong)
    with pytest.raises(TypeError):
        base.is_of()
