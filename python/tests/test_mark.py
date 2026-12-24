"""The mark of a version tells it from every other and does not keep it.

`forklite.env` goes by it to know a snapshot again without holding it. Two
marks are equal exactly where `same_as` is true of the two snapshots, and no
version that comes after one that is gone is taken for it.
"""

import gc
import threading

import pytest
from hypothesis import given, settings
from hypothesis import strategies as st

import forklite

SCHEMA = "CREATE TABLE t(id INTEGER PRIMARY KEY, v, pad)"


def filled(**options):
    db = forklite.Database(**options)
    db.promote(db.head.executescript(f"{SCHEMA}; INSERT INTO t VALUES (1, 0, ''), (2, 0, '');"))
    return db


NUMBERS = st.integers(min_value=0, max_value=2**16)
# What is done to a snapshot that is drawn from those there are.
OPS = st.sampled_from(
    [
        "write",
        "write what is there",
        "write no row",
        "read",
        "grow",
        "shrink",
        "schema",
        "transaction",
        "fork",
        "fork twice",
        "head",
        "promote",
        "promote elsewhere",
        "image",
    ]
)


def made_by(op, snapshot, databases, number):
    """The snapshots `op` gives."""
    ours, theirs = databases
    if op == "write":
        return [snapshot.execute("UPDATE t SET v = v + 1 WHERE id = 1")]
    if op == "write what is there":
        return [snapshot.execute("UPDATE t SET v = v WHERE id = 1")]
    if op == "write no row":
        return [snapshot.execute("DELETE FROM t WHERE id < 0")]
    if op == "read":
        with snapshot.begin() as tx:
            tx.query("SELECT * FROM t")
        return [tx.snapshot, tx.snapshot]
    if op == "grow":
        return [snapshot.execute("INSERT INTO t(v, pad) VALUES (0, zeroblob(300000))")]
    if op == "shrink":
        return [snapshot.execute("DELETE FROM t WHERE id > 2")]
    if op == "schema":
        return [snapshot.execute("CREATE TABLE IF NOT EXISTS other(a)")]
    if op == "transaction":
        tx = snapshot.begin()
        tx.execute("UPDATE t SET v = -v")
        tx.execute("UPDATE t SET v = -v")
        return [tx.commit(), tx.snapshot]
    if op == "fork":
        with snapshot.fork() as fork:
            return [fork.snapshot(), fork.snapshot()]
    if op == "fork twice":
        with snapshot.fork() as fork:
            fork.execute("UPDATE t SET v = v + 1")
            first = fork.snapshot()
            fork.execute("UPDATE t SET v = v + 1")
            return [first, fork.snapshot()]
    if op == "head":
        return [ours.head, theirs.head]
    if op == "image":
        return [forklite.loads(snapshot.to_bytes()).head]
    into = ours if op == "promote" else theirs
    return [into.promote(snapshot), into.head]


@settings(max_examples=100, deadline=None)
@given(steps=st.lists(st.tuples(OPS, NUMBERS, st.booleans()), min_size=1, max_size=20))
def test_two_marks_are_equal_exactly_where_same_as_is_true(steps):
    databases = filled(), filled()
    snapshots = [db.head for db in databases]
    # Marks of versions whose snapshots were let go, and what they held.
    gone = []
    for op, number, keep in steps:
        made = made_by(op, snapshots[number % len(snapshots)], databases, number)
        if keep:
            snapshots += made
        else:
            gone += [(one._mark(), one.to_bytes()) for one in made]
        del made
    marks = [one._mark() for one in snapshots]
    for one, mark in zip(snapshots, marks, strict=True):
        for other, its in zip(snapshots, marks, strict=True):
            assert (mark == its) == one.same_as(other) == (not mark != its)
            assert mark != its or hash(mark) == hash(its)
        # One of these may be of the version of a snapshot that was kept, and
        # then it is that version to the byte.
        image = one.to_bytes()
        assert all(image == had for its, had in gone if its == mark)


def test_a_version_that_a_fork_writes_over_is_not_the_one_that_was_marked():
    # The fork is the only holder of the pages once the snapshot is gone, and
    # writes to them where they are.
    with filled().fork() as fork:
        seen = set()
        for number in range(300):
            fork.execute("UPDATE t SET v = ? WHERE id = 1", (number,))
            mark = fork.snapshot()._mark()
            assert mark not in seen, number
            assert mark == fork.snapshot()._mark()
            seen.add(mark)
        assert len(seen) == 300


def test_no_version_is_taken_for_one_that_is_gone():
    head = filled().head
    marks, addresses, used_again = {head._mark()}, set(), 0
    # From one, as the row has a zero: SQLite writes nothing where it would
    # write what is there, and that is no new version.
    assert head.execute("UPDATE t SET v = 0 WHERE id = 1")._mark() in marks
    for number in range(1, 3_001):
        made = head.execute("UPDATE t SET v = ? WHERE id = 1", (number,))
        assert made._mark() not in marks, number
        marks.add(made._mark())
        used_again += id(made) in addresses
        addresses.add(id(made))
    # What `id` says of the same snapshots.
    assert used_again > 0
    assert head._mark() in marks and len(marks) == 3_001


def test_marks_keep_no_page_and_no_node():
    db = filled()

    def live():
        gc.collect()
        stats = db.stats()
        return stats["live_pages"], stats["live_nodes"]

    before = live()
    here, marks = db.head, set()
    for number in range(50):
        here = here.execute("INSERT INTO t(pad) VALUES (zeroblob(100000))")
        marks.add(here._mark())
    assert live()[0] > before[0] + 1_000
    del here
    assert live() == before and len(marks) == 50
    # And they outlive the database: another one has its own versions.
    del db
    db = filled()
    assert db.head._mark() not in marks and live() == before


def test_a_mark_is_like_nothing_else_and_cannot_be_made():
    mark = forklite.Database().head._mark()
    assert mark != 1 and mark != None and not mark == "mark"  # noqa: E711
    with pytest.raises(TypeError):
        type(mark)()
    with pytest.raises(TypeError):
        mark < mark  # noqa: B015
    assert not hasattr(forklite, "_Mark")


def test_marks_of_many_threads_are_told_apart():
    head = filled().head
    found, errors = [], []

    def work():
        try:
            for number in range(1, 301):
                made = head.execute("UPDATE t SET v = ? WHERE id = 1", (number,))
                assert made._mark() == made._mark() != head._mark()
                found.append(made._mark())
        except BaseException as error:
            errors.append(error)

    threads = [threading.Thread(target=work) for _ in range(6)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert errors == [] and len(set(found)) == len(found) == 1_800
