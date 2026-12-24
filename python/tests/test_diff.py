"""`Snapshot.diff` against the standard `sqlite3`, which shares none of its code.

A port of forklite/tests/diff.rs. Every snapshot of a random history has a
twin: a `sqlite3` connection of the standard library that ran the same SQL.
The diff of two snapshots is applied by `apply`, below, to a copy of the twin
of the first, which must then hold what the twin of the second holds: the
same schema, the same rows under the same rowids, each value of the same
type. And back.

The histories are drawn by hypothesis, on tables of four shapes: with a
rowid that is its key, stored by its key with no rowid, with no key at all,
and with a key of two columns under a name that needs quotes.

The cases written by hand are for what a random history does not write, and
say what is inserted, deleted and updated one row at a time.

The twin runs the SQLite that Python ships, which is not the version this
package bundles. So outcomes and contents are compared, never the text of an
error of the twin.
"""

import ast
import sqlite3
import struct
import subprocess
import sys
import textwrap
from importlib import resources

import pytest
from hypothesis import given, settings
from hypothesis import strategies as st

import forklite
from forklite.env import Environment


def quoted(name):
    return '"' + name.replace('"', '""') + '"'


def exactly(row):
    """A row with the type of each value: 1 is not 1.0, and neither is '1'.

    A float is compared by its value, so 0.0 is -0.0 here. The diff takes the
    two for one value, as SQL does, and this oracle cannot ask for more.
    """
    return tuple((type(value).__name__, value) for value in row)


def to_the_bit(rows):
    """Rows with the type of each value, and with floats as their bits."""
    return [
        tuple(
            (type(value).__name__, struct.pack("<d", value) if isinstance(value, float) else value)
            for value in row
        )
        for row in rows
    ]


def pairs(rows):
    return [(row.key, row.values) for row in rows]


def plain(diff):
    """A diff as tuples and lists, to compare two of them."""

    def schema(rows):
        return [(row.kind, row.name, row.table, row.sql) for row in rows]

    return (
        schema(diff.schema_removed),
        schema(diff.schema_added),
        [
            (t.name, t.key, t.columns, t.deleted, pairs(t.inserted), pairs(t.updated))
            for t in diff.tables
        ],
    )


# ---------------------------------------------------------------------------
# The oracle: a diff applied to a stock database.


def apply(conn, diff):
    """Makes `conn`, a stock database that holds what the first snapshot of
    `diff` held, hold what the second held."""
    gone = {(row.kind, row.name) for row in diff.schema_removed}
    # The indexes and triggers the database has. A trigger would fire on the
    # changes below, and an index goes with its table when the table is made
    # again; both come back at the end unless the diff removes them.
    had = conn.execute(
        "SELECT type, name, sql FROM sqlite_schema "
        "WHERE type IN ('index', 'trigger') AND sql IS NOT NULL"
    ).fetchall()
    for kind, name, _ in had:
        if kind == "trigger":
            conn.execute(f"DROP TRIGGER {quoted(name)}")
    for row in diff.schema_removed:
        if row.kind == "table":
            conn.execute(f"DROP TABLE {quoted(row.name)}")
        elif row.kind == "view":
            conn.execute(f"DROP VIEW {quoted(row.name)}")
        elif row.kind == "index" and row.sql is not None:
            conn.execute(f"DROP INDEX IF EXISTS {quoted(row.name)}")
    for row in diff.schema_added:
        if row.kind == "table":
            conn.execute(row.sql)
    for table in diff.tables:
        name = quoted(table.name)
        found = " AND ".join(f"{quoted(k)} = ?" for k in table.key)
        # A row that changed is taken out and put back as it now is. What is
        # left in between is rows the second snapshot has too, so no unique
        # index is in the way of a row that goes in.
        for key in [*table.deleted, *(row.key for row in table.updated)]:
            taken = conn.execute(f"DELETE FROM {name} WHERE {found}", key).rowcount
            assert taken == 1, f"{table.name}: {taken} rows have the key {key}"
        # The key is named too when it is not one of the columns: a rowid.
        own = [k for k in table.key if k not in table.columns]
        into = ", ".join(quoted(column) for column in [*own, *table.columns])
        marks = ", ".join("?" * (len(own) + len(table.columns)))
        for row in [*table.inserted, *table.updated]:
            key = row.key if own else ()
            conn.execute(f"INSERT INTO {name}({into}) VALUES ({marks})", key + row.values)
    wanted = [sql for kind, name, sql in had if (kind, name) not in gone]
    wanted += [
        row.sql for row in diff.schema_added if row.kind != "table" and row.sql is not None
    ]
    later = []
    for sql in wanted:
        # What is there already, an index of a table that was not made
        # again, is refused by name.
        try:
            conn.execute(sql)
        except sqlite3.Error:
            later.append(sql)
    there = {sql for (sql,) in conn.execute("SELECT sql FROM sqlite_schema")}
    for sql in later:
        assert sql in there, f"could not make `{sql}`"


SCHEMA = "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name"


def dump(query):
    """The schema, and every row of every table with its rowid if it has
    one. `query` returns the rows of a statement."""
    schema = [tuple(row) for row in query(SCHEMA)]
    out = {"sqlite_schema": schema}
    for kind, name, _, sql in schema:
        if kind == "table":
            # The tables here end with the clause when they have it.
            what = "*" if sql.endswith("WITHOUT ROWID") else "rowid, *"
            rows = query(f"SELECT {what} FROM {quoted(name)} ORDER BY 1, 2")
            out[name] = [exactly(row) for row in rows]
    return out


def twin_dump(twin):
    return dump(lambda sql: twin.execute(sql).fetchall())


def deep_copy(twin):
    copy = sqlite3.connect(":memory:", isolation_level=None)
    twin.backup(copy)
    return copy


def stock(snapshot):
    """The image of a snapshot, read by the standard module."""
    conn = sqlite3.connect(":memory:", isolation_level=None)
    conn.deserialize(snapshot.to_bytes())
    return conn


def check(first, first_twin, second, second_twin):
    """The diff from `first` to `second` turns the twin of one into the twin
    of the other."""
    diff = first.diff(second)
    copy = deep_copy(first_twin)
    apply(copy, diff)
    made, wanted = twin_dump(copy), twin_dump(second_twin)
    for name in wanted:
        assert made.get(name) == wanted[name], f"{name} is not what the second snapshot has"
    assert made.keys() == wanted.keys()
    assert copy.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
    assert diff.is_empty == (wanted == twin_dump(first_twin))
    assert diff.is_empty == (plain(diff) == ([], [], []))
    for table in diff.tables:
        # No row twice, none both inserted and updated, and no table with
        # nothing to say.
        rows = [*table.inserted, *table.updated]
        keys = [exactly(key) for key in [*table.deleted, *(row.key for row in rows)]]
        assert keys and len(keys) == len(set(keys)), table
        assert all(len(key) == len(table.key) for key in table.deleted), table
        for row in rows:
            assert (len(row.key), len(row.values)) == (len(table.key), len(table.columns))
    counted(first, first_twin, second, second_twin, diff)
    copy.close()


def counted(first, first_twin, second, second_twin, diff):
    """The summary has the lengths of the lists of `diff`, and the coverage
    says which tables it compared, as the statements on the twins have it."""
    summary, coverage = first.diff_summary(second), first.diff_coverage(second)
    schema = (len(diff.schema_removed), len(diff.schema_added))
    assert (summary.schema_removed, summary.schema_added) == schema
    assert summary.same_image == coverage.same_image
    if summary.same_image:
        assert first.to_bytes() == second.to_bytes() and summary.is_empty and diff.is_empty
        assert (summary.tables, coverage.tables, coverage.outside) == ((), (), ())
        return
    tables = "SELECT name, sql FROM sqlite_schema WHERE type = 'table'"
    was, now = dict(first_twin.execute(tables)), dict(second_twin.execute(tables))
    lengths = {t.name: (len(t.deleted), len(t.inserted), len(t.updated)) for t in diff.tables}
    expected = []
    for name in sorted(was.keys() | now.keys(), key=str.encode):
        why = "removed" if name not in now else None
        if name in was and name in now and was[name] != now[name]:
            why = "replaced"
        counts = (None, None, None) if why else lengths.get(name, (0, 0, 0))
        expected.append((name, why, counts))
    told = [(t.name, t.not_compared, (t.deleted, t.inserted, t.updated)) for t in summary.tables]
    assert told == expected
    assert [(t.name, t.not_compared) for t in coverage.tables] == [each[:2] for each in expected]
    assert summary.is_empty == (diff.is_empty and all(why is None for _, why, _ in expected))
    for limits in ({}, {"max_rows": 5, "max_rows_per_table": 2, "max_bytes": 120}):
        previewed(first.diff_preview(second, **limits), diff, summary, bool(limits))


def begins(rows, whole):
    """Whether `rows` are the first of `whole`, but for values that were cut."""
    return len(rows) <= len(whole) and all(
        len(row) == len(of)
        and all(
            type(of[at]) in (str, bytes) if value is ... else exactly((value,)) == exactly((of[at],))
            for at, value in enumerate(row)
        )
        for row, of in zip(rows, whole)
    )


def previewed(preview, diff, summary, is_short):
    """A preview has the first rows of `diff`, all of them where it says it is
    finished, and the reasons of the summary."""
    _, _, tables = plain(diff)
    lists = {name: (gone, new, now) for name, _, _, gone, new, now in tables}
    schema = [
        [(row.kind, row.name, row.table, row.sql) for row in rows]
        for rows in (diff.schema_removed, diff.schema_added)
    ]
    assert begins(preview.schema_removed, schema[0]) and begins(preview.schema_added, schema[1])
    if preview.finished:
        assert (list(preview.schema_removed), list(preview.schema_added)) == tuple(schema)
    assert told(preview) == told(summary)
    given = len(preview.schema_removed) + len(preview.schema_added)
    for table in preview.tables:
        assert table.finished <= (table.not_compared is None)
        whole = lists.get(table.name, ((), (), ())) if table.not_compared is None else ((), (), ())
        ours = (table.deleted, table.inserted, table.updated)
        flat = [[(*key, *values) for key, values in rows] for rows in ours[1:]]
        flat_whole = [[(*key, *values) for key, values in rows] for rows in whole[1:]]
        assert begins(ours[0], whole[0]), table
        assert all(begins(rows, of) for rows, of in zip(flat, flat_whole)), table
        lengths = [len(rows) for rows in ours]
        given += sum(lengths)
        assert sum(lengths) <= (2 if is_short else 20)
        if table.finished:
            assert lengths == [len(rows) for rows in whole]
            assert not any(value is ... for rows in (ours[0], *flat) for row in rows for value in row)
    assert given <= (5 if is_short else 100)
    assert preview.is_empty == (preview.finished and summary.is_empty)


# ---------------------------------------------------------------------------
# Random histories.

SHAPES = {
    "t0": "CREATE TABLE IF NOT EXISTS t0(id INTEGER PRIMARY KEY, k TEXT, v)",
    "t1": "CREATE TABLE IF NOT EXISTS t1(id INTEGER PRIMARY KEY, k TEXT, v) WITHOUT ROWID",
    "t2": "CREATE TABLE IF NOT EXISTS t2(id INTEGER, k TEXT, v)",
    "t 3": 'CREATE TABLE IF NOT EXISTS "t 3"(id INTEGER, k TEXT, v, PRIMARY KEY (k, id)) '
    "WITHOUT ROWID",
}

OTHER_SCHEMA = [
    'CREATE INDEX IF NOT EXISTS "i 0" ON t0(v)',
    'DROP INDEX IF EXISTS "i 0"',
    # Fails when two rows have one id, and then stands in the way of a third.
    "CREATE UNIQUE INDEX IF NOT EXISTS u2 ON t2(id)",
    "DROP INDEX IF EXISTS u2",
    'CREATE INDEX IF NOT EXISTS i3 ON "t 3"(v, id)',
    "ALTER TABLE t0 ADD COLUMN extra DEFAULT 7",
    "ALTER TABLE t2 ADD COLUMN more TEXT DEFAULT 'd'",
    "CREATE VIEW IF NOT EXISTS seen AS SELECT id, v FROM t0",
    "DROP VIEW IF EXISTS seen",
    # Writes to a table that may be missing by the time it fires.
    "CREATE TRIGGER IF NOT EXISTS fires AFTER DELETE ON t0 "
    "BEGIN INSERT INTO t2(id, k, v) VALUES (old.id, 'gone', old.v); END",
    "DROP TRIGGER IF EXISTS fires",
]

INT64 = st.integers(min_value=-(2**63), max_value=2**63 - 1)
IDS = st.integers(min_value=1, max_value=24)
KEYS = st.sampled_from(["a", "A", "b", "", "a b", "\u00e9"])
VALUES = st.one_of(
    st.none(),
    st.integers(min_value=-2, max_value=2),
    INT64,
    st.sampled_from([0.0, 1.0, 1.5, -2.0, 1e300, float("inf")]),
    st.floats(allow_nan=False),
    st.text(max_size=6),
    st.binary(max_size=6),
    # Long enough for overflow pages.
    st.sampled_from(["x" * 5_000, b"\x00" * 5_000]),
)
TABLES = st.sampled_from(sorted(SHAPES)).map(quoted)
# The rows a statement touches: those whose id leaves this rest.
SOME = st.tuples(st.integers(min_value=2, max_value=5), st.integers(min_value=0, max_value=4))

# One statement with its parameters. It may fail; the twin must fail too.
STATEMENTS = st.one_of(
    st.builds(
        lambda verb, t, row: (f"{verb} INTO {t}(id, k, v) VALUES (?, ?, ?)", row),
        st.sampled_from(["INSERT", "INSERT OR IGNORE", "REPLACE"]),
        TABLES,
        st.tuples(IDS, KEYS, VALUES),
    ),
    st.builds(
        lambda t, v, some: (f"UPDATE {t} SET v = ? WHERE id % ? = ?", (v, *some)),
        TABLES,
        VALUES,
        SOME,
    ),
    # Written, and as it was.
    st.builds(lambda t, some: (f"UPDATE {t} SET v = v WHERE id % ? = ?", some), TABLES, SOME),
    # A change of key: the row is another row.
    st.builds(
        lambda t, k, some: (f"UPDATE OR IGNORE {t} SET k = ? WHERE id % ? = ?", (k, *some)),
        TABLES,
        KEYS,
        SOME,
    ),
    st.builds(
        lambda t, by, some: (f"UPDATE OR IGNORE {t} SET id = id + ? WHERE id % ? = ?", (by, *some)),
        TABLES,
        st.integers(min_value=1, max_value=3),
        SOME,
    ),
    st.builds(lambda t, some: (f"DELETE FROM {t} WHERE id % ? = ?", some), TABLES, SOME),
    st.sampled_from(
        [*SHAPES.values(), *(f"DROP TABLE IF EXISTS {quoted(t)}" for t in SHAPES), *OTHER_SCHEMA]
    ).map(lambda sql: (sql, ())),
)

# A step: the node it starts from, how its statements run, the statements,
# and two more nodes to compare. A node is named by a number that is reduced
# to the nodes there are.
NODES = st.integers(min_value=0, max_value=2**16)
STEPS = st.tuples(
    NODES,
    st.sampled_from(["one transaction", "one by one", "a fork"]),
    st.lists(STATEMENTS, min_size=1, max_size=6),
    NODES,
    NODES,
)


def ran(execute, sql, params, errors):
    try:
        execute(sql, params)
        return True
    except errors:
        return False


def root():
    """A snapshot with a few rows in each of the four tables, and its twin."""
    setup = [(sql, ()) for sql in SHAPES.values()]
    setup.append(('CREATE INDEX "i 0" ON t0(v)', ()))
    values = [None, 1, 1.5, "one", b"\x01", "x" * 5_000]
    for table in SHAPES:
        for row in range(1, 13):
            insert = f"INSERT INTO {quoted(table)}(id, k, v) VALUES (?, ?, ?)"
            setup.append((insert, (row, "aAb"[row % 3], values[row % len(values)])))
    twin = sqlite3.connect(":memory:", isolation_level=None)
    for sql, params in setup:
        twin.execute(sql, params)
    with forklite.Database().head.begin() as tx:
        for sql, params in setup:
            tx.execute(sql, params)
    assert dump(tx.snapshot.query) == twin_dump(twin)
    return tx.snapshot, twin


# Neither changes: a step works on a branch of one and a copy of the other.
ROOT = root()


def grow(snapshot, twin, how, work):
    """Runs `work` on a branch of `snapshot` and on `twin`, and returns the
    branch as a snapshot."""
    ours, theirs = forklite.SqliteError, sqlite3.Error
    if how == "one transaction":
        twin.execute("BEGIN")
        expected = [ran(twin.execute, sql, params, theirs) for sql, params in work]
        twin.execute("COMMIT")
        with snapshot.begin() as tx:
            outcome = [ran(tx.execute, sql, params, ours) for sql, params in work]
        child = tx.snapshot
    elif how == "one by one":
        expected = [ran(twin.execute, sql, params, theirs) for sql, params in work]
        outcome, child = [], snapshot
        for sql, params in work:
            try:
                child = child.execute(sql, params)
                outcome.append(True)
            except ours:
                outcome.append(False)
    else:
        expected = [ran(twin.execute, sql, params, theirs) for sql, params in work]
        with snapshot.fork() as fork:
            outcome = [ran(fork.execute, sql, params, ours) for sql, params in work]
            child = fork.snapshot()
    for (sql, params), here, there in zip(work, outcome, expected):
        said = "succeeded" if here else "failed"
        assert here == there, f"`{sql}` with {params} {said} here but not on the twin"
    return child


@settings(max_examples=150, deadline=None)
@given(st.lists(STEPS, min_size=1, max_size=8))
def test_a_diff_applied_to_the_twin_of_the_first_gives_the_twin_of_the_second(history):
    nodes = [ROOT]
    for parent, how, work, one, other in history:
        parent %= len(nodes)
        snapshot, parent_twin = nodes[parent]
        twin = deep_copy(parent_twin)
        child = grow(snapshot, twin, how, work)
        # The twin is one: what follows is about the diff alone.
        assert dump(child.query) == twin_dump(twin)
        nodes.append((child, twin))
        check(*nodes[parent], *nodes[-1])
        check(*nodes[-1], *nodes[parent])
        check(*nodes[one % len(nodes)], *nodes[other % len(nodes)])
    for snapshot, twin in nodes[1:]:
        assert snapshot.diff(snapshot).is_empty
        # The same rows in pages that are not shared.
        copy = forklite.loads(snapshot.to_bytes()).head
        assert not copy.same_as(snapshot)
        assert plain(snapshot.diff(copy)) == plain(copy.diff(snapshot)) == ([], [], [])
        twin.close()


BOUND = st.one_of(
    st.none(),
    st.booleans(),
    INT64,
    st.floats(allow_nan=True, allow_infinity=True),
    st.text(),
    st.binary(),
)
NO_ROWS = forklite.Database().head.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, v)")


@settings(max_examples=200, deadline=None)
@given(st.lists(BOUND, min_size=1, max_size=8), BOUND)
def test_values_cross_as_the_standard_module_reads_them(values, other):
    full = NO_ROWS.executemany("INSERT INTO t VALUES (?, ?)", list(enumerate(values)))
    conn = stock(full)
    theirs = conn.execute("SELECT id, v FROM t ORDER BY id").fetchall()
    conn.close()
    keys = [(row,) for row, _ in theirs]

    (table,) = NO_ROWS.diff(full).tables
    assert to_the_bit(row.values for row in table.inserted) == to_the_bit(theirs)
    assert to_the_bit(row.key for row in table.inserted) == to_the_bit(keys)
    assert (table.deleted, table.updated) == ((), ())
    (back,) = full.diff(NO_ROWS).tables
    assert to_the_bit(back.deleted) == to_the_bit(keys)
    assert (back.inserted, back.updated) == ((), ())

    changed = full.execute("UPDATE t SET v = ? WHERE id = 0", (other,))
    conn = stock(changed)
    now, kind_now = conn.execute("SELECT v, typeof(v) FROM t WHERE id = 0").fetchone()
    was, kind_was = conn.execute("SELECT ?, typeof(?)", (theirs[0][1],) * 2).fetchone()
    conn.close()
    diff = full.diff(changed)
    # Two values are one when they have one type and one content.
    if kind_now == kind_was and (now is None or now == was):
        assert diff.is_empty
    else:
        (table,) = diff.tables
        assert to_the_bit(pairs(table.updated)[0]) == to_the_bit([(0,), (0, now)])
        assert (len(table.updated), table.deleted, table.inserted) == (1, (), ())


# ---------------------------------------------------------------------------
# By hand.


def two(setup, change):
    """A database made by `setup`, and what `change` makes of it."""
    first = forklite.Database().head.executescript(setup)
    return first, first.executescript(change)


def only_table(diff):
    assert (diff.schema_removed, diff.schema_added) == ((), ()), diff
    (table,) = diff.tables
    assert not diff.is_empty
    return table


def turns_one_into_the_other(first, second):
    """Both ways, on the images of the two as the standard module reads
    them."""
    for a, b in ((first, second), (second, first)):
        copy, wanted = stock(a), stock(b)
        apply(copy, a.diff(b))
        assert twin_dump(copy) == twin_dump(wanted)
        copy.close()
        wanted.close()


def test_rows_of_a_table_with_a_rowid_are_told_apart_by_it():
    first, second = two(
        """CREATE TABLE t(id INTEGER PRIMARY KEY, v);
           INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd');""",
        """DELETE FROM t WHERE id = 2;
           UPDATE t SET v = 'C' WHERE id = 3;
           INSERT INTO t VALUES (9, 'new');""",
    )
    table = only_table(first.diff(second))
    assert (table.name, table.key, table.columns) == ("t", ("rowid",), ("id", "v"))
    assert table.deleted == ((2,),)
    assert pairs(table.inserted) == [((9,), (9, "new"))]
    assert pairs(table.updated) == [((3,), (3, "C"))]

    # The other way round, what was inserted is deleted and the old value is
    # the new one.
    table = only_table(second.diff(first))
    assert table.deleted == ((9,),)
    assert pairs(table.inserted) == [((2,), (2, "b"))]
    assert pairs(table.updated) == [((3,), (3, "c"))]
    turns_one_into_the_other(first, second)


def test_rows_of_a_table_without_a_rowid_are_told_apart_by_its_key_in_its_order():
    first, second = two(
        """CREATE TABLE w(a, b, c, PRIMARY KEY (c, a)) WITHOUT ROWID;
           INSERT INTO w VALUES (1, 'x', 'k'), (2, 'y', 'k'), (1, 'z', 'j');""",
        """UPDATE w SET b = 'Y' WHERE a = 2;
           DELETE FROM w WHERE c = 'j';
           INSERT INTO w VALUES (0, 'n', 'k');""",
    )
    table = only_table(first.diff(second))
    assert (table.key, table.columns) == (("c", "a"), ("a", "b", "c"))
    assert table.deleted == (("j", 1),)
    assert pairs(table.inserted) == [(("k", 0), (0, "n", "k"))]
    assert pairs(table.updated) == [(("k", 2), (2, "Y", "k"))]
    turns_one_into_the_other(first, second)


def test_two_equal_rows_of_a_table_without_a_key_are_two_rows():
    first, second = two(
        "CREATE TABLE n(v); INSERT INTO n VALUES ('same'), ('same'), ('same');",
        "DELETE FROM n WHERE rowid = 2;",
    )
    table = only_table(first.diff(second))
    assert (table.key, table.columns) == (("rowid",), ("v",))
    assert (table.deleted, table.inserted, table.updated) == (((2,),), (), ())
    table = only_table(second.diff(first))
    assert table.deleted == ()
    assert pairs(table.inserted) == [((2,), ("same",))]
    turns_one_into_the_other(first, second)


def test_a_vacuum_gives_rows_without_a_key_new_rowids_and_they_then_differ():
    first = forklite.Database().head.executescript(
        "CREATE TABLE n(v); INSERT INTO n VALUES ('a'), ('b'), ('c'), ('d');"
    )
    with first.fork() as fork:
        fork.execute("DELETE FROM n WHERE v IN ('a', 'c')")
        deleted = fork.snapshot()
        fork.execute("VACUUM")
        vacuumed = fork.snapshot()
    table = only_table(first.diff(deleted))
    assert (table.deleted, table.inserted, table.updated) == (((1,), (3,)), (), ())
    # 'b' and 'd' are now rows 1 and 2.
    table = only_table(first.diff(vacuumed))
    assert table.deleted == ((3,), (4,))
    assert pairs(table.updated) == [((1,), ("b",)), ((2,), ("d",))]
    turns_one_into_the_other(first, vacuumed)
    turns_one_into_the_other(deleted, vacuumed)


def test_a_value_that_changed_type_or_case_or_to_null_has_changed():
    first, second = two(
        """CREATE TABLE t(id INTEGER PRIMARY KEY, v, name TEXT COLLATE NOCASE);
           INSERT INTO t VALUES (1, 1, 'a'), (2, 1, 'a'), (3, 'x', 'a'), (4, NULL, 'a'),
                                (5, 0, 'a'), (6, 1, 'same'), (7, NULL, NULL), (8, 2, 'a');""",
        """UPDATE t SET v = 1.0 WHERE id = 1;
           UPDATE t SET v = '1' WHERE id = 2;
           UPDATE t SET v = x'78' WHERE id = 3;
           UPDATE t SET v = 0 WHERE id = 4;
           UPDATE t SET v = NULL WHERE id = 5;
           UPDATE t SET v = 1, name = 'same' WHERE id = 6;
           UPDATE t SET name = NULL WHERE id = 7;
           UPDATE t SET name = 'A' WHERE id = 8;""",
    )
    table = only_table(first.diff(second))
    assert [exactly(row.key + row.values[1:]) for row in table.updated] == [
        exactly(row)
        for row in [
            (1, 1.0, "a"),
            (2, "1", "a"),
            (3, b"x", "a"),
            (4, 0, "a"),
            (5, None, "a"),
            # Rows 6 and 7 were written and did not change.
            (8, 2, "A"),
        ]
    ]
    assert (table.deleted, table.inserted) == ((), ())
    # And back: 1.0 was 1, and NULL was 0.
    table = only_table(second.diff(first))
    assert [exactly(row.values[1:]) for row in table.updated] == [
        exactly(row)
        for row in [(1, "a"), (1, "a"), ("x", "a"), (None, "a"), (0, "a"), (2, "a")]
    ]
    turns_one_into_the_other(first, second)


def test_what_was_written_back_as_it_was_is_no_difference():
    first, second = two(
        """CREATE TABLE t(id INTEGER PRIMARY KEY, v);
           INSERT INTO t VALUES (1, 'a'), (2, 'b');
           CREATE TABLE gone(x); INSERT INTO gone VALUES (1);""",
        """DELETE FROM t; INSERT INTO t VALUES (2, 'b'), (1, 'a');
           DROP TABLE gone; CREATE TABLE gone(x); INSERT INTO gone VALUES (1);""",
    )
    assert not first.same_as(second)
    diff = first.diff(second)
    assert diff.is_empty
    assert (diff.schema_removed, diff.schema_added, diff.tables) == ((), (), ())


def test_a_change_of_schema_alone_is_a_difference():
    first, second = two(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, 'a');",
        "CREATE INDEX i ON t(v);",
    )
    made, dropped = first.diff(second), second.diff(first)
    assert (made.tables, dropped.tables) == ((), ())
    assert not made.is_empty and not dropped.is_empty
    assert (made.schema_removed, dropped.schema_added) == ((), ())
    for (row,) in (made.schema_added, dropped.schema_removed):
        assert (row.kind, row.name, row.table) == ("index", "i", "t")
        assert row.sql == "CREATE INDEX i ON t(v)"
    turns_one_into_the_other(first, second)


def test_a_change_of_schema_is_the_rows_of_the_schema_that_differ():
    first, second = two(
        """CREATE TABLE kept(id INTEGER PRIMARY KEY, v); INSERT INTO kept VALUES (1, 'a');
           CREATE TABLE wider(id INTEGER PRIMARY KEY, v);
           INSERT INTO wider VALUES (1, 'a'), (2, 'b');
           CREATE TABLE dropped(id INTEGER PRIMARY KEY, u UNIQUE);
           INSERT INTO dropped VALUES (1, 1);
           CREATE INDEX old_index ON kept(v);""",
        """ALTER TABLE wider ADD COLUMN extra DEFAULT 'd';
           DROP TABLE dropped;
           DROP INDEX old_index;
           CREATE TABLE made(k TEXT PRIMARY KEY, v) WITHOUT ROWID;
           INSERT INTO made VALUES ('p', 1);
           CREATE INDEX new_index ON kept(v, id);
           CREATE VIEW seen AS SELECT v FROM kept;
           CREATE TRIGGER fires AFTER INSERT ON kept BEGIN DELETE FROM made; END;""",
    )
    diff = first.diff(second)

    def names(rows):
        return [f"{row.kind} {row.name} on {row.table}" for row in rows]

    assert names(diff.schema_removed) == [
        "index old_index on kept",
        "index sqlite_autoindex_dropped_1 on dropped",
        "table dropped on dropped",
        "table wider on wider",
    ]
    assert names(diff.schema_added) == [
        "index new_index on kept",
        "table made on made",
        "table wider on wider",
        "trigger fires on kept",
        "view seen on seen",
    ]
    # An index SQLite made on its own has no statement.
    assert diff.schema_removed[1].sql is None
    assert diff.schema_removed[0].sql == "CREATE INDEX old_index ON kept(v)"
    assert diff.schema_removed[3].sql == "CREATE TABLE wider(id INTEGER PRIMARY KEY, v)"
    assert (
        diff.schema_added[2].sql
        == "CREATE TABLE wider(id INTEGER PRIMARY KEY, v, extra DEFAULT 'd')"
    )

    # A table that is new and one whose statement changed are given whole;
    # one that is gone has no rows to give, and `kept` has none that differ.
    made, wider = diff.tables
    assert (made.name, made.key, made.columns) == ("made", ("k",), ("k", "v"))
    assert pairs(made.inserted) == [(("p",), ("p", 1))]
    assert (wider.name, wider.columns) == ("wider", ("id", "v", "extra"))
    assert pairs(wider.inserted) == [((1,), (1, "a", "d")), ((2,), (2, "b", "d"))]
    assert (wider.deleted, wider.updated) == ((), ())
    turns_one_into_the_other(first, second)


def test_a_column_called_rowid_does_not_hide_the_rowid():
    first, second = two(
        "CREATE TABLE t(rowid TEXT, v); INSERT INTO t VALUES ('one', 1), ('two', 2);",
        "UPDATE t SET v = 20 WHERE rowid = 'two';",
    )
    table = only_table(first.diff(second))
    assert table.key == ("_rowid_",)
    assert pairs(table.updated) == [((2,), ("two", 20))]
    turns_one_into_the_other(first, second)


def test_a_table_that_hides_its_rowid_is_refused_with_the_reason():
    # With the three names taken there is nothing to tell the rows by.
    first, second = two(
        "CREATE TABLE hidden(rowid, _rowid_, OID); INSERT INTO hidden VALUES (1, 2, 3);",
        "UPDATE hidden SET oid = 4;",
    )
    for a, b in ((first, second), (second, first)):
        with pytest.raises(forklite.SqliteError) as refused:
            a.diff(b)
        assert str(refused.value) == (
            "table hidden has a column for every name of its rowid, "
            "so its rows cannot be told apart"
        )
    # The two are as they were, and still answer.
    assert first.query("SELECT * FROM hidden") == [(1, 2, 3)]
    assert second.query("SELECT * FROM hidden") == [(1, 2, 4)]
    assert first.diff(first).is_empty


def test_a_generated_column_takes_a_name_of_the_rowid_like_any_other():
    # Read as the rowid, this one would give every row the key 7.
    for stored in ("VIRTUAL", "STORED"):
        first, second = two(
            f"""CREATE TABLE t(v TEXT, rowid INT GENERATED ALWAYS AS (7) {stored});
                INSERT INTO t(v) VALUES ('a'), ('b'), ('c');""",
            "DELETE FROM t WHERE _rowid_ = 1; UPDATE t SET v = 'B' WHERE _rowid_ = 2;",
        )
        table = only_table(first.diff(second))
        assert (table.key, table.columns) == (("_rowid_",), ("v",)), stored
        assert (table.deleted, table.inserted) == (((1,),), ()), stored
        assert pairs(table.updated) == [((2,), ("B",))], stored


def test_keys_are_in_the_order_of_the_key_and_not_of_their_bytes():
    # The key takes 'a' and 'A' for one, so a key that changed its case is
    # the row it was, with another value in the column. 'ab' is before 'E',
    # and 'b' before 'C'.
    first, second = two(
        """CREATE TABLE r(k TEXT, v INTEGER, PRIMARY KEY (k COLLATE NOCASE)) WITHOUT ROWID;
           INSERT INTO r VALUES ('a', 10), ('b', 20), ('C', 30), ('d', 40);""",
        """UPDATE r SET k = 'A' WHERE k = 'a';
           UPDATE r SET v = v + 1 WHERE k IN ('b', 'C');
           DELETE FROM r WHERE k = 'd';
           INSERT INTO r VALUES ('E', 50), ('ab', 60);""",
    )
    table = only_table(first.diff(second))
    assert table.key == ("k",)
    assert table.deleted == (("d",),)
    assert pairs(table.inserted) == [(("ab",), ("ab", 60)), (("E",), ("E", 50))]
    assert pairs(table.updated) == [
        (("A",), ("A", 10)),
        (("b",), ("b", 21)),
        (("C",), ("C", 31)),
    ]


def test_names_that_need_quotes_are_quoted():
    first, second = two(
        """CREATE TABLE "a ""b"" c"("select" INTEGER PRIMARY KEY, "two words", "x""y");
           INSERT INTO "a ""b"" c" VALUES (1, 'a', 'b');
           CREATE TABLE "order"("group" TEXT, "from" TEXT, PRIMARY KEY ("from", "group"))
               WITHOUT ROWID;
           INSERT INTO "order" VALUES ('g', 'f');""",
        """UPDATE "a ""b"" c" SET "two words" = 'A', "x""y" = 'B';
           INSERT INTO "order" VALUES ('g2', 'f');""",
    )
    diff = first.diff(second)
    quoted_name, order = diff.tables
    assert quoted_name.name == 'a "b" c'
    assert quoted_name.columns == ("select", "two words", 'x"y')
    assert pairs(quoted_name.updated) == [((1,), (1, "A", "B"))]
    assert (order.name, order.key) == ("order", ("from", "group"))
    assert pairs(order.inserted) == [(("f", "g2"), ("g2", "f"))]
    turns_one_into_the_other(first, second)


def test_a_value_on_overflow_pages_that_kept_its_length_has_changed():
    first, second = two(
        """CREATE TABLE t(id INTEGER PRIMARY KEY, pad TEXT);
           INSERT INTO t VALUES (1, hex(zeroblob(20000))), (2, hex(zeroblob(20000)));""",
        "UPDATE t SET pad = replace(pad, '0', '7') WHERE id = 2;",
    )
    table = only_table(first.diff(second))
    assert pairs(table.updated) == [((2,), (2, "7" * 40_000))]


def test_snapshots_of_two_databases_are_compared_like_any_two():
    def make(v):
        return forklite.Database().head.executescript(
            f"CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, '{v}')"
        )

    first, second, third = make("a"), make("b"), make("a")
    assert pairs(only_table(first.diff(second)).updated) == [((1,), (1, "b"))]
    # The same rows in pages that are not shared.
    assert not first.same_as(third)
    assert first.diff(third).is_empty
    # And of a database with other options.
    unpooled = forklite.loads(second.to_bytes(), pool_size=0, cache_pages=8).head
    assert pairs(only_table(first.diff(unpooled)).updated) == [((1,), (1, "b"))]
    assert pairs(only_table(unpooled.diff(first)).updated) == [((1,), (1, "a"))]


def test_snapshots_of_two_text_encodings_are_not_compared():
    def load(encoding):
        conn = sqlite3.connect(":memory:")
        conn.executescript(
            f"""PRAGMA encoding = '{encoding}';
                CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
                INSERT INTO t VALUES (1, 'same');"""
        )
        assert conn.execute("PRAGMA encoding").fetchall() == [(encoding,)]
        image = conn.serialize()
        conn.close()
        return forklite.loads(image).head

    utf8, utf16, utf16_too = load("UTF-8"), load("UTF-16le"), load("UTF-16le")
    # SQLite attaches no database of another encoding, and says so.
    for first, second in ((utf8, utf16), (utf16, utf8)):
        with pytest.raises(forklite.SqliteError, match="same text encoding"):
            first.diff(second)
    # Where nothing was ever made in the schema there is no encoding yet, and
    # SQLite takes the first of the two for UTF-8. A view is something.
    empty = forklite.Database().head
    with pytest.raises(forklite.SqliteError, match="same text encoding"):
        empty.diff(utf16)
    assert [row.name for row in utf16.diff(empty).schema_removed] == ["t"]
    assert [row.name for row in empty.diff(utf8).schema_added] == ["t"]
    with empty.fork() as fork:
        fork.executescript("PRAGMA encoding = 'UTF-16le'; CREATE VIEW w AS SELECT 1")
        view = fork.snapshot()
    with pytest.raises(forklite.SqliteError, match="same text encoding"):
        utf8.diff(view)
    assert [row.name for row in utf16.diff(view).schema_added] == ["w"]
    # Two of one encoding, whichever it is, are compared.
    assert utf16.diff(utf16_too).is_empty
    changed = utf16_too.execute("UPDATE t SET v = '\u00e9t\u00e9'")
    assert pairs(only_table(utf16.diff(changed)).updated) == [((1,), (1, "\u00e9t\u00e9"))]


def test_text_that_is_not_utf8_is_an_error_and_not_a_guess():
    first, second = two(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'fine');",
        "INSERT INTO t VALUES (2, CAST(x'ff' AS TEXT));",
    )
    with pytest.raises(forklite.Error):
        first.diff(second)
    # The key of a row that is gone is all the other way gives.
    assert only_table(second.diff(first)).deleted == ((2,),)
    # A query that asks for the text as bytes is given them.
    assert second.query("SELECT CAST(v AS BLOB) FROM t WHERE id = 2") == [(b"\xff",)]


def test_a_table_with_more_values_to_a_row_than_sqlite_gives_is_an_error():
    # A row is given as its key and then its columns, and SQLite gives a row
    # 2000 values at most: a rowid and 2000 columns are one too many.
    columns = ", ".join(f"c{i}" for i in range(2000))
    first, second = two(
        f"CREATE TABLE w({columns}); CREATE TABLE o(x);",
        "INSERT INTO o VALUES (1);",
    )
    # The table did not change. Every table the second has is compared.
    for a, b in ((first, second), (second, first)):
        with pytest.raises(forklite.SqliteError, match="too many columns in result set"):
            a.diff(b)
    assert second.query("SELECT x FROM o") == [(1,)]
    assert first.query("SELECT count(*) FROM w") == [(0,)]
    # With one column fewer it is compared.
    columns = ", ".join(f"c{i}" for i in range(1999))
    first, second = two(
        f"CREATE TABLE w({columns}); CREATE TABLE o(x);",
        "INSERT INTO o VALUES (1);",
    )
    assert only_table(first.diff(second)).name == "o"


def test_a_snapshot_does_not_differ_from_itself_and_a_diff_changes_nothing():
    db = forklite.Database()
    first = db.head.executescript(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, 'a');"
    )
    second = first.execute("INSERT INTO t VALUES (2, 'b')")
    db.promote(first)
    assert first.diff(first).is_empty
    # Two objects for one version.
    assert db.head is not db.head and db.head.diff(db.head).is_empty
    assert first.diff(db.head).is_empty and db.head.diff(first).is_empty
    # A transaction that wrote nothing gives the pages it was given.
    with second.begin() as tx:
        assert tx.query("SELECT count(*) FROM t") == [(2,)]
    assert second.diff(tx.snapshot).is_empty

    before = (first.to_bytes(), second.to_bytes())
    stats = db.stats()
    once = first.diff(second)
    assert plain(first.diff(second)) == plain(once)
    # No pooled connection served the two, and they left none in the pool.
    after = db.stats()
    for counter in ("pooled_connections", "pool_opened", "pool_reused", "pool_discarded"):
        assert after[counter] == stats[counter], counter
    assert after["live_forks"] == 0
    assert plain(once) == ([], [], [("t", ("rowid",), ("id", "v"), (), [((2,), (2, "b"))], [])])
    assert (first.to_bytes(), second.to_bytes()) == before
    assert second.query("SELECT count(*) FROM t") == [(2,)]


def test_only_a_snapshot_is_compared():
    db = forklite.Database()
    for other in (None, db, db.head.to_bytes(), "main"):
        with pytest.raises(TypeError):
            db.head.diff(other)
    with pytest.raises(TypeError):
        db.head.diff()


def test_the_answer_does_not_change_and_says_what_it_holds():
    first, second = two(
        """CREATE TABLE "we ird"(id INTEGER PRIMARY KEY, v);
           INSERT INTO "we ird" VALUES (1, 'a'), (2, 'b');
           CREATE INDEX i ON "we ird"(v);""",
        """DELETE FROM "we ird" WHERE id = 1;
           UPDATE "we ird" SET v = NULL WHERE id = 2;
           INSERT INTO "we ird" VALUES (3, x'00ff'), (4, 1.5);
           DROP INDEX i;
           CREATE TABLE more(k PRIMARY KEY) WITHOUT ROWID;""",
    )
    diff = first.diff(second)
    (table,) = diff.tables
    assert repr(diff) == (
        "<forklite.Diff, schema rows removed: 1, added: 1, tables with rows that differ: 1>"
    )
    assert repr(first.diff(first)) == "<forklite.Diff, empty>"
    assert repr(table) == '<forklite.TableDiff, table "we ird": 1 deleted, 2 inserted, 1 updated>'
    assert repr(table.updated[0]) == "<forklite.DiffRow, key (2,), values (2, None)>"
    assert repr(table.inserted[0]) == "<forklite.DiffRow, key (3,), values (3, b'\\x00\\xff')>"
    assert repr(diff.schema_removed[0]) == '<forklite.SchemaRow, index "i" on "we ird">'
    assert repr(diff.schema_added[0]) == '<forklite.SchemaRow, table "more">'

    # Every list is a tuple, and no field takes another value.
    lists = [diff.schema_removed, diff.schema_added, diff.tables, table.key, table.columns]
    lists += [table.deleted, table.inserted, table.updated, table.deleted[0]]
    lists += [table.inserted[0].key, table.inserted[0].values]
    assert all(type(each) is tuple for each in lists)
    assert diff.tables is diff.tables and table.inserted is table.inserted
    objects = {
        diff: ("schema_removed", "schema_added", "tables", "is_empty"),
        table: ("name", "key", "columns", "deleted", "inserted", "updated"),
        table.inserted[0]: ("key", "values"),
        diff.schema_added[0]: ("kind", "name", "table", "sql"),
    }
    for thing, fields in objects.items():
        for field in fields:
            with pytest.raises(AttributeError):
                setattr(thing, field, ())
        with pytest.raises(AttributeError):
            thing.other = 1
        # Only a diff makes one.
        with pytest.raises(TypeError):
            type(thing)()
    assert type(diff.is_empty) is bool and type(first.diff(first).is_empty) is bool


# ---------------------------------------------------------------------------
# How much differs, and what a diff looks at.


def two_on_a_fork(setup, change):
    """As `two`, for SQL a policy refuses: it makes virtual tables."""
    with forklite.Database().fork() as fork:
        fork.executescript(setup)
        first = fork.snapshot()
        fork.executescript(change)
        return first, fork.snapshot()


def told(answer):
    return {table.name: table.not_compared for table in answer.tables}


def test_a_table_that_was_not_compared_is_told_with_the_reason():
    wide = ", ".join(f"c{i}" for i in range(2000))
    first, second = two_on_a_fork(
        f"""CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, v ANY) STRICT;
            INSERT INTO t(v) VALUES (1), (2);
            CREATE TABLE wider(v); INSERT INTO wider VALUES (1);
            CREATE TABLE gone(v); INSERT INTO gone VALUES (1);
            CREATE TABLE hidden(rowid, _rowid_, oid);
            CREATE TABLE wide({wide});
            CREATE VIRTUAL TABLE docs USING fts5(body);
            CREATE TABLE lost_data(v);""",
        """UPDATE t SET v = 1.0 WHERE id = 1;
           DELETE FROM t WHERE id = 2;
           ALTER TABLE wider ADD COLUMN w;
           DROP TABLE gone;
           INSERT INTO docs VALUES ('one');""",
    )
    # A virtual table whose module nobody has: its shadow tables cannot be
    # told from others.
    with sqlite3.connect(":memory:", isolation_level=None) as conn:
        conn.deserialize(second.to_bytes())
        conn.execute("PRAGMA writable_schema=ON")
        sql = "CREATE VIRTUAL TABLE lost USING no_such(x)"
        conn.execute("INSERT INTO sqlite_schema VALUES ('table', 'lost', 'lost', 0, ?)", (sql,))
        second = forklite.loads(conn.serialize()).head
    conn.close()

    shadows = [f"docs_{word}" for word in ("config", "content", "data", "docsize", "idx")]
    by_diff = {
        "docs": "virtual",
        **dict.fromkeys(shadows),
        "gone": "removed",
        "hidden": "no_key",
        "lost": "virtual",
        "lost_data": "unknown",
        "sqlite_sequence": None,
        "t": None,
        "wide": "refused",
        "wider": "replaced",
    }
    coverage = first.diff_coverage(second)
    assert told(coverage) == by_diff
    classes = {table.name: (table.table_class, table.virtual_table) for table in coverage.tables}
    application = dict.fromkeys(("gone", "hidden", "t", "wide", "wider"), ("application", None))
    assert classes == {
        **application,
        "docs": ("virtual", None),
        **dict.fromkeys(shadows, ("shadow", "docs")),
        "lost": ("virtual", None),
        "lost_data": ("unknown", None),
        "sqlite_sequence": ("sqlite", None),
    }
    assert [table.name for table in coverage.tables if table.statement_changed] == ["wider"]
    assert coverage.outside and all(type(said) is str for said in coverage.outside)

    summary = first.diff_summary(second)
    reasons = {**by_diff, **dict.fromkeys(shadows, "shadow")}
    assert told(summary) == reasons
    counts = {t.name: (t.deleted, t.inserted, t.updated) for t in summary.tables}
    assert counts == {
        **dict.fromkeys(reasons, (None, None, None)),
        "t": (1, 0, 1),
        "sqlite_sequence": (0, 0, 0),
    }
    assert (summary.schema_removed, summary.schema_added, summary.is_empty) == (2, 2, False)
    # The words are those of the stub.
    text = (resources.files("forklite") / "__init__.pyi").read_text(encoding="utf-8")
    words = {
        node.targets[0].id: set(ast.literal_eval(node.value.slice))
        for node in ast.parse(text).body
        if isinstance(node, ast.Assign) and node.targets[0].id in ("TableClass", "NotCompared")
    }
    assert words["TableClass"] == {word for word, _ in classes.values()}
    assert words["NotCompared"] == set(reasons.values()) - {None}


def written_by_hand(setup, edit):
    """A snapshot of an image whose schema was written to by hand."""
    with sqlite3.connect(":memory:", isolation_level=None) as conn:
        conn.executescript(f"{setup}; PRAGMA writable_schema=ON; {edit}")
        image = conn.serialize()
    conn.close()
    return forklite.loads(image).head


def test_a_table_the_schema_names_in_another_way_is_compared_or_refused():
    # SQLite takes the type of a table in any case.
    capitals = "UPDATE sqlite_schema SET type = 'TABLE';"
    first = written_by_hand("CREATE TABLE t(v); INSERT INTO t VALUES (1), (2);", capitals)
    second = written_by_hand("CREATE TABLE t(v); INSERT INTO t VALUES (1), (3);", capitals)
    (table,) = first.diff(second).tables
    assert (table.name, [row.values for row in table.updated]) == ("t", [(3,)])
    assert told(first.diff_coverage(second)) == {"t": None}
    assert not first.diff_summary(second).is_empty

    # Of two rows for one table SQLite reads it by the one that comes first.
    two_rows = """UPDATE sqlite_schema SET name = 't', tbl_name = 't',
                  sql = 'CREATE TABLE IF NOT EXISTS t' || substr(sql, 15);"""
    first = written_by_hand(
        "CREATE TABLE a(v, w); CREATE TABLE b(v); INSERT INTO a VALUES (1, 2);", two_rows
    )
    second = written_by_hand(
        "CREATE TABLE a(v); CREATE TABLE b(v, w); INSERT INTO a VALUES (1);", two_rows
    )
    with pytest.raises(forklite.SqliteError, match="table t cannot be compared") as failed:
        first.diff(second)
    assert failed.value.code == failed.value.extended_code == sqlite3.SQLITE_ERROR
    assert told(first.diff_coverage(second)) == {"t": "unknown"}
    assert told(first.diff_summary(second)) == {"t": "unknown"}
    assert not first.diff_preview(second).finished


def test_a_summary_and_a_coverage_do_not_change_and_say_what_they_hold():
    first, second = two_on_a_fork(
        "CREATE TABLE t(v); CREATE TABLE u(v); CREATE VIRTUAL TABLE r USING rtree(id, a, b);",
        "INSERT INTO t VALUES (1), (2); ALTER TABLE u ADD COLUMN w;",
    )
    summary, coverage = first.diff_summary(second), first.diff_coverage(second)
    assert repr(summary) == (
        "<forklite.DiffSummary, schema rows removed: 1, added: 1, tables: 6, not compared: 5>"
    )
    assert [repr(table) for table in summary.tables[-2:]] == [
        '<forklite.TableSummary, table "t": 0 deleted, 2 inserted, 0 updated>',
        '<forklite.TableSummary, table "u": not compared, replaced>',
    ]
    assert repr(coverage) == "<forklite.DiffCoverage, tables: 6>"
    assert [repr(table) for table in coverage.tables[-2:]] == [
        '<forklite.TableCoverage, application table "t": compared>',
        '<forklite.TableCoverage, application table "u": not compared, replaced>',
    ]
    # Only a virtual table is in the way, and nothing says that all is equal.
    renumbered = first.fork()
    renumbered.execute("PRAGMA user_version = 1")
    unsure = first.diff_summary(renumbered.snapshot())
    assert not unsure.is_empty and "empty" not in repr(unsure)
    assert repr(first.diff_summary(first)) == "<forklite.DiffSummary, empty>"
    assert repr(first.diff_coverage(first)) == "<forklite.DiffCoverage, one image>"

    objects = {
        summary: ("same_image", "schema_removed", "schema_added", "tables", "is_empty"),
        summary.tables[0]: ("name", "deleted", "inserted", "updated", "not_compared"),
        coverage: ("same_image", "tables", "outside"),
        coverage.tables[0]: (
            "name",
            "table_class",
            "virtual_table",
            "statement_changed",
            "not_compared",
        ),
    }
    for thing, fields in objects.items():
        for field in fields:
            with pytest.raises(AttributeError):
                setattr(thing, field, ())
        with pytest.raises(TypeError):
            type(thing)()
    assert all(type(each) is tuple for each in (summary.tables, coverage.tables, coverage.outside))
    for ask in (first.diff_summary, first.diff_coverage):
        with pytest.raises(TypeError):
            ask(None)


def test_a_comparison_that_is_out_of_time_says_so_wherever_it_was():
    """To attach the second snapshot SQLite reads all of its schema, and says
    of an attach that was stopped that it could not open a database."""
    first, second = two(
        "".join(f"CREATE TABLE t{i}(a, b);" for i in range(400)), "INSERT INTO t1 VALUES (1, 2)"
    )
    image, said = first.to_bytes(), []
    for microseconds in (1, *range(200, 6000, 200)):
        late = forklite.loads(image, deadline=microseconds / 1e6).head
        for ask in (late.diff, late.diff_coverage):
            try:
                ask(second)
            except forklite.SqliteError as stopped:
                said.append((stopped.code, str(stopped)))
    assert set(said) == {(sqlite3.SQLITE_INTERRUPT, "interrupted")}


def test_a_summary_has_the_deadline_of_a_diff_and_no_limit_of_rows():
    first, second = two(
        "CREATE TABLE t(v)",
        "WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 1000)"
        "INSERT INTO t SELECT x FROM c",
    )
    limits = {"max_rows": 1, "max_bytes": 1}
    few = forklite.loads(first.to_bytes(), **limits).head
    with pytest.raises(forklite.LimitError):
        few.diff(second)
    assert few.diff_summary(second).tables[0].inserted == 1000
    assert told(few.diff_coverage(second)) == {"t": None}
    late = forklite.loads(first.to_bytes(), deadline=1e-9).head
    for ask in (late.diff_summary, late.diff_coverage):
        with pytest.raises(forklite.SqliteError) as stopped:
            ask(second)
        assert stopped.value.code == sqlite3.SQLITE_INTERRUPT
    assert late.diff_summary(late).is_empty and late.diff_coverage(late).same_image


def test_a_preview_shows_the_first_rows_and_does_not_change():
    first, second = two(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v); CREATE TABLE u(v); CREATE TABLE w(v);"
        "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd')",
        "DELETE FROM t WHERE id = 1; UPDATE t SET v = NULL WHERE id > 1;"
        "INSERT INTO t VALUES (9, zeroblob(3000)); ALTER TABLE u ADD COLUMN x",
    )
    preview = first.diff_preview(second)
    t, u, w = preview.tables
    assert (t.name, t.key, t.columns) == ("t", ("rowid",), ("id", "v"))
    assert (t.deleted, t.inserted) == (((1,),), (((9,), (9, bytes(3000))),))
    assert t.updated == tuple(((n,), (n, None)) for n in (2, 3, 4))
    assert (t.finished, t.not_compared) == (True, None)
    # Its statement changed, so nobody compared it and nothing is finished.
    assert (u.finished, u.not_compared, u.key, u.inserted) == (False, "replaced", (), ())
    assert (w.finished, w.key, w.columns) == (True, (), ())
    assert (preview.finished, preview.is_empty, preview.same_image) == (False, False, False)
    assert preview.schema_removed == (("table", "u", "u", "CREATE TABLE u(v)"),)

    # What was cut is the one value of Python SQLite has none for.
    cut = first.diff_preview(second, max_bytes=2000).tables[0]
    assert (cut.inserted, cut.finished) == ((((9,), (9, ...)),), False)
    with pytest.raises(TypeError):
        second.query("SELECT ?", cut.inserted[0][1][1:])
    few = first.diff_preview(second, max_rows=4, max_rows_per_table=2)
    assert (len(few.schema_added), few.tables[0].finished, few.tables[2].finished) == (1, False, False)

    assert repr(preview) == (
        "<forklite.DiffPreview, schema rows removed: 1, added: 1, tables: 3, not finished>"
    )
    assert [repr(table) for table in (t, cut, u)] == [
        '<forklite.TablePreview, table "t": 1 deleted, 1 inserted, 3 updated, finished>',
        '<forklite.TablePreview, table "t": 1 deleted, 1 inserted, 3 updated, not finished>',
        '<forklite.TablePreview, table "u": not compared, replaced>',
    ]
    same = first.diff_preview(first, max_rows=0, max_rows_per_table=0, max_bytes=0)
    assert same.same_image and same.finished and same.is_empty
    assert repr(same) == "<forklite.DiffPreview, empty>"
    for thing in (preview, t):
        for field in [name for name in dir(thing) if not name.startswith("_")]:
            with pytest.raises(AttributeError):
                setattr(thing, field, ())
        with pytest.raises(TypeError):
            type(thing)()
    with pytest.raises(TypeError):
        first.diff_preview(None)


def test_the_limits_of_a_preview_are_within_those_of_its_databases():
    first, second = two(
        "CREATE TABLE t(v)",
        "WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 200)"
        "INSERT INTO t SELECT x FROM c",
    )

    def rows(first, **limits):
        (table,) = first.diff_preview(second, **limits).tables
        assert table.finished == (len(table.inserted) == 200)
        return len(table.inserted)

    assert rows(first) == 20
    assert rows(first, max_rows=300, max_rows_per_table=100) == 100
    assert rows(first, max_rows=300, max_rows_per_table=300) == 200
    # A row is two values.
    assert rows(first, max_bytes=100) == 6
    # The defaults work in a database that hands over less than they are.
    assert rows(under(first, max_rows=7)) == 7
    assert rows(under(first, max_bytes=48), max_bytes=100) == 3
    # Nor is the limit of a table above that of the whole refused.
    assert rows(first, max_rows=10) == 10
    assert rows(first, max_rows=30, max_rows_per_table=31) == 30
    late = forklite.loads(first.to_bytes(), deadline=1e-9).head
    with pytest.raises(forklite.SqliteError) as stopped:
        late.diff_preview(second)
    assert stopped.value.code == sqlite3.SQLITE_INTERRUPT


# ---------------------------------------------------------------------------
# What a diff may take: the `max_rows`, `max_bytes` and `deadline` of the
# databases of its snapshots.


UNLIMITED = {"max_rows": None, "max_bytes": None}


def under(snapshot, **limits):
    """The same content in a database of its own, with `limits` and no
    other."""
    return forklite.loads(snapshot.to_bytes(), **{**UNLIMITED, **limits}).head


# Each with the rows of its answer and the bytes in them, counted by hand:
# eight for a value, and the length of a text or a blob.
COUNTED = [
    # A deleted row is its key.
    (
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v);"
        "INSERT INTO t VALUES (1, 'x'), (2, 'y'), (3, 'z')",
        "DELETE FROM t WHERE id > 1",
        2,
        2 * 8,
    ),
    (
        "CREATE TABLE t(a TEXT, b BLOB, v, PRIMARY KEY (a, b)) WITHOUT ROWID;"
        "INSERT INTO t VALUES ('é', x'0001', 'not of the key'), ('b', x'', 0)",
        "DELETE FROM t",
        2,
        (8 + 2 + 8 + 2) + (8 + 1 + 8),
    ),
    # A row that was inserted or updated is its key and all its values, the
    # columns of the key again among them, and NULL is a value.
    (
        "CREATE TABLE t(v, w)",
        "INSERT INTO t VALUES (NULL, 1.5), (x'00ff00', 'déjà')",
        2,
        3 * 8 + (3 * 8 + 3 + 6),
    ),
    (
        "CREATE TABLE t(k TEXT PRIMARY KEY, v, w) WITHOUT ROWID;"
        "INSERT INTO t VALUES ('key', 1, 'same')",
        "UPDATE t SET v = 'new'",
        1,
        4 * 8 + 3 + 3 + 3 + 4,
    ),
    # A key SQLite has to sort is not counted twice.
    (
        "CREATE TABLE t(a, b, PRIMARY KEY (a, b DESC)) WITHOUT ROWID; INSERT INTO t VALUES (1, 1)",
        "DELETE FROM t; INSERT INTO t VALUES (2, 1), (2, 2)",
        3,
        2 * 8 + 2 * 4 * 8,
    ),
    # A row of the schema is its type, name, table and statement.
    (
        "CREATE TABLE t(v)",
        "CREATE VIEW seen AS SELECT v FROM t",
        1,
        4 * 8 + len("view" "seen" "seen" "CREATE VIEW seen AS SELECT v FROM t"),
    ),
    # The index of a UNIQUE has none.
    (
        "CREATE TABLE t(v UNIQUE)",
        "DROP TABLE t",
        2,
        4 * 8 + len("table" "t" "t" "CREATE TABLE t(v UNIQUE)")
        + 4 * 8 + len("index" "sqlite_autoindex_t_1" "t"),
    ),
    # One of each at once.
    (
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, 'a'), (2, 'b')",
        "DELETE FROM t WHERE id = 1; UPDATE t SET v = 'bb'; INSERT INTO t VALUES (3, 'ccc');"
        "CREATE TABLE u(x); INSERT INTO u VALUES (7)",
        5,
        8 + (3 * 8 + 2) + (3 * 8 + 3) + (4 * 8 + len("table" "u" "u" "CREATE TABLE u(x)")) + 2 * 8,
    ),
]


@pytest.mark.parametrize("setup, change, rows, size", COUNTED)
def test_a_diff_has_no_more_rows_and_bytes_than_its_database_hands_over(setup, change, rows, size):
    first, second = two(setup, change)
    whole = plain(first.diff(second))
    for limits in ({"max_rows": rows}, {"max_bytes": size}, {"max_rows": rows, "max_bytes": size}):
        assert plain(under(first, **limits).diff(under(second, **limits))) == whole, limits
    few = {"max_rows": rows - 1}
    with pytest.raises(forklite.LimitError, match=f"the diff has more than {rows - 1} rows.*max_r"):
        under(first, **few).diff(under(second, **few))
    small = {"max_bytes": size - 1}
    with pytest.raises(forklite.LimitError, match=f"the diff has more than {size - 1} bytes.*max_b"):
        under(first, **small).diff(under(second, **small))


def test_one_value_over_the_limit_fails_a_diff_and_the_snapshots_go_on():
    db = forklite.Database(max_bytes=1_000)
    first = db.head.executescript("CREATE TABLE t(id INTEGER PRIMARY KEY, v)")
    most = first.execute("INSERT INTO t VALUES (1, zeroblob(?))", (1_000 - 3 * 8,))
    over = first.execute("INSERT INTO t VALUES (1, zeroblob(?))", (1_000 - 3 * 8 + 1,))
    assert pairs(only_table(first.diff(most)).inserted) == [((1,), (1, bytes(976)))]
    for _ in range(3):
        with pytest.raises(forklite.LimitError, match="more than 1000 bytes"):
            first.diff(over)
    # Back again the same row is its key.
    assert only_table(over.diff(first)).deleted == ((1,),)
    # What differs in a value is in the answer, and what is equal is not.
    another = over.execute("INSERT INTO t VALUES (2, NULL)")
    assert pairs(only_table(over.diff(another)).inserted) == [((2,), (2, None))]
    assert over.query("SELECT length(v) FROM t") == [(977,)]


def test_a_diff_of_two_databases_is_held_to_the_smaller_of_their_limits():
    first, second = two("CREATE TABLE t(v)", "INSERT INTO t VALUES (1), (2), (3)")
    # Three rows of a rowid and a value: 48 bytes.
    for limit, enough, least in (("max_rows", 3, 2), ("max_bytes", 48, 47)):
        for a, b, passes in (
            (enough, enough, True),
            (enough, None, True),
            (None, enough, True),
            (enough, least, False),
            (least, enough, False),
            (least, None, False),
            (None, least, False),
        ):
            one, other = under(first, **{limit: a}), under(second, **{limit: b})
            if passes:
                assert len(only_table(one.diff(other)).inserted) == 3
            else:
                with pytest.raises(forklite.LimitError, match=f"more than {least} .*{limit}"):
                    one.diff(other)
    # Each limit from the database that has the smaller one of it.
    one, other = under(first, max_rows=2, max_bytes=48), under(second, max_rows=3, max_bytes=47)
    for a, b in ((one, other), (other, one)):
        with pytest.raises(forklite.LimitError):
            a.diff(b)


def test_the_other_options_of_two_databases_do_not_change_a_diff():
    # The key goes both ways, so SQLite sorts the rows, for which a statement
    # needs more pages than the quota has.
    first, second = two(
        "CREATE TABLE t(a, b, v, PRIMARY KEY (a, b DESC)) WITHOUT ROWID;"
        "INSERT INTO t VALUES (0, 0, 'x')",
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 3000) "
        "INSERT INTO t SELECT 1, n, printf('%.*c', 1000, 'x') FROM c",
    )
    others = {
        "policy": "read_only",
        "quota_pages": 1,
        "cache_pages": 1,
        "lookaside": False,
        "pool_size": 0,
    }
    with pytest.raises(forklite.SqliteError, match="full"):
        under(second, **others).query("SELECT a, b, v FROM t ORDER BY a, b")
    for a, b in ((first, second), (second, first)):
        whole = only_table(under(a).diff(under(b)))
        assert len(whole.deleted) + len(whole.inserted) == 3000
        for one, other in ((others, {}), ({}, others), (others, others)):
            table = only_table(under(a, **one).diff(under(b, **other)))
            assert (table.deleted, pairs(table.inserted)) == (whole.deleted, pairs(whole.inserted))


def test_a_diff_has_the_limits_a_database_has_unless_it_is_opened_with_others():
    first, second = two(
        "CREATE TABLE t(id INTEGER PRIMARY KEY)",
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 1000001) "
        "INSERT INTO t SELECT n FROM c",
    )
    with pytest.raises(forklite.LimitError, match="more than 1000000 rows"):
        second.diff(first)
    fits = second.execute("DELETE FROM t WHERE id = 1")
    assert len(only_table(fits.diff(first)).deleted) == 1_000_000


def test_a_snapshot_is_equal_to_itself_before_any_limit_is_looked_at():
    first, second = two("CREATE TABLE t(v)", "INSERT INTO t VALUES (1)")
    nothing = {"max_rows": 0, "max_bytes": 0, "deadline": 0}
    one, other = under(first, **nothing), under(second, **nothing)
    assert one.diff(one).is_empty and other.diff(other).is_empty
    with pytest.raises(forklite.SqliteError, match="interrupted"):
        one.diff(other)
    # Two that share no page and hold the same are read, and have no row.
    assert under(first, max_rows=0, max_bytes=0).diff(under(first)).is_empty


def test_the_diff_of_an_episode_is_held_to_what_its_environment_was_opened_with():
    first, _ = two("CREATE TABLE t(id INTEGER PRIMARY KEY, v)", "")
    fill = "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')"
    for limits, said in (
        ({"max_rows": 2}, "more than 2 rows.*max_rows"),
        ({"max_bytes": 3 * (3 * 8 + 1) - 1}, "more than 74 bytes.*max_bytes"),
    ):
        episode = Environment.loads(first.to_bytes(), **limits).episode()
        episode.sql(fill)
        with pytest.raises(forklite.LimitError, match=said):
            episode.diff()
        # The episode is where it was, and its next diff is its own.
        episode.sql("DELETE FROM t WHERE id = 3")
        assert len(only_table(episode.diff()).inserted) == 2


def test_a_diff_that_runs_long_is_stopped_when_the_time_is_up():
    deadline = 0.05
    fill = (
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v);"
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 1000000) "
        "INSERT INTO t SELECT n, 'the same' FROM c"
    )
    # The same rows on pages of their own: all of them are read, and no row
    # of an answer is ever found.
    first, _ = two(fill, "")
    one, other = under(first, deadline=deadline), under(first)
    for a, b in ((one, other), (other, one), (one, under(first, deadline=3600))):
        with pytest.raises(forklite.SqliteError, match="interrupted") as error:
            a.diff(b)
        assert error.value.code == error.value.extended_code == sqlite3.SQLITE_INTERRUPT
        assert a.query("SELECT v FROM t WHERE id = 7") == [("the same",)]
    assert other.diff(under(first, deadline=3600)).is_empty


# ---------------------------------------------------------------------------
# Threads. Each test measures what other threads do meanwhile, or reads
# counters of the whole process, so it runs in a process of its own.


def in_a_new_process(body):
    done = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(body)],
        capture_output=True,
        text=True,
        timeout=300,
    )
    assert done.returncode == 0, done.stdout + done.stderr
    return done.stdout


def test_other_threads_run_python_while_two_snapshots_are_compared():
    # The interpreter lock is released around the comparison. If it were
    # held, the main thread could not take a single turn until it ended.
    out = in_a_new_process(
        """
        import threading
        import time

        import forklite

        def turns_taken_during(call):
            started, done = threading.Event(), threading.Event()

            def work():
                started.set()
                call()
                done.set()

            thread = threading.Thread(target=work)
            thread.start()
            started.wait()
            turns = 0
            while not done.is_set():
                time.sleep(0.001)
                turns += 1
            thread.join()
            return turns

        FILL = (
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);"
            "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < {rows}) "
            "INSERT INTO t SELECT n, n FROM c"
        )
        # The cost follows the size of the tables: large enough here that a
        # thread which can run takes many turns. One row differs, so the
        # answer takes no time to copy into Python.
        rows = 200_000
        while True:
            first = forklite.Database().head.executescript(FILL.format(rows=rows))
            second = first.execute("UPDATE t SET v = 0 WHERE id = ?", (rows,))
            began = time.perf_counter()
            (table,) = first.diff(second).tables
            if time.perf_counter() - began > 0.5:
                break
            rows *= 2
        assert [(row.key, row.values) for row in table.updated] == [((rows,), (rows, 0))]

        turns = turns_taken_during(lambda: first.diff(second))
        assert turns >= 5, f"Snapshot.diff held the interpreter: {turns} turns of the main thread"
        print("released")
        """
    )
    assert out.strip() == "released"


def test_threads_compare_the_same_snapshots_at_once_and_nothing_is_left():
    out = in_a_new_process(
        """
        import gc
        from concurrent.futures import ThreadPoolExecutor

        import forklite

        base = forklite.Database().head.executescript(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);"
            "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 2000) "
            "INSERT INTO t SELECT n, 1 FROM c"
        )
        versions = [base]
        for n in range(1, 9):
            versions.append(versions[-1].execute("UPDATE t SET v = v + 1 WHERE id = ?", (n,)))

        def compare(seed):
            for step in range(60):
                a, b = (seed + step) % 9, (seed * 3 + step * 5) % 9
                diff = versions[a].diff(versions[b])
                low, high = min(a, b), max(a, b)
                # Rows low + 1 to high differ, and hold 2 in the later one.
                value = 2 if b > a else 1
                wanted = [((n,), (n, value)) for n in range(low + 1, high + 1)]
                found = [(row.key, row.values) for t in diff.tables for row in t.updated]
                assert found == wanted, (a, b, found)
                assert diff.is_empty == (a == b)
            return True

        with ThreadPoolExecutor(max_workers=8) as pool:
            assert all(pool.map(compare, range(8)))

        # A diff holds neither snapshot, and its connection is closed.
        kept = versions[0].diff(versions[8])
        del versions, base
        gc.collect()
        left = forklite.Database(pool_size=0).stats()
        # The database that reports the counters holds one node of its own.
        assert (left["live_pages"], left["live_nodes"], left["live_forks"]) == (0, 1, 0), left
        assert len(kept.tables[0].updated) == 8
        print("ok")
        """
    )
    assert out.strip() == "ok"


def test_a_diff_that_was_stopped_leaves_nothing_behind():
    out = in_a_new_process(
        """
        import gc

        import forklite

        FILL = (
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v);"
            "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 50000) "
            "INSERT INTO t SELECT n, 'v' || n FROM c"
        )
        whole = forklite.Database().head.executescript(FILL).to_bytes()
        reports = forklite.Database(pool_size=0)

        def live():
            stats = reports.stats()
            return stats["live_pages"], stats["live_nodes"], stats["live_forks"]

        nothing = live()
        for limits, error in (
            ({"max_rows": 3}, forklite.LimitError),
            ({"max_bytes": 100}, forklite.LimitError),
            ({"deadline": 0.0}, forklite.SqliteError),
            ({"deadline": 0.002}, forklite.SqliteError),
        ):
            db = forklite.loads(whole, pool_size=0, **limits)
            first = db.head
            with first.fork() as fork:
                fork.executescript("UPDATE t SET v = -id; CREATE TABLE u(x)")
                second = fork.snapshot()
            before = live()
            for a, b in ((first, second), (second, first)) * 5:
                try:
                    a.diff(b)
                except error:
                    pass
                else:
                    raise AssertionError(f"{limits}: not stopped")
                assert live() == before, (limits, live(), before)
            assert first.query("SELECT v FROM t WHERE id = 7") == [("v7",)]
            del db, first, second, fork, a, b
            gc.collect()
            assert live() == nothing, (limits, live(), nothing)
        print("ok")
        """
    )
    assert out.strip() == "ok"


# 64 MiB in 16,384 rows of table `t`.
ROWS = """
    WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 16384)
    INSERT INTO t(k, l, v) SELECT 0, n, zeroblob(4096) FROM c;
"""


def diff_in_a_new_process(limits, setup, change):
    # The most memory a process ever had only grows, so each diff has a
    # process of its own. Gives by how much it grew during the diff, and the
    # number of rows of `t` in the answer, or None when it was refused.
    out = in_a_new_process(
        f"""
        import sys

        import forklite

        def most():
            if sys.platform == "linux":
                # What this program had. `ru_maxrss` is that of the process,
                # and starts at the most the one that made it ever had.
                with open("/proc/self/status") as status:
                    peak = next(line for line in status if line.startswith("VmHWM:"))
                return int(peak.split()[1]) * 1024
            if sys.platform != "win32":
                import resource
                peak = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
                return peak if sys.platform == "darwin" else peak * 1024
            import ctypes
            from ctypes import wintypes

            class Counters(ctypes.Structure):
                _fields_ = [("cb", wintypes.DWORD), ("faults", wintypes.DWORD)] + [
                    (name, ctypes.c_size_t)
                    for name in ("peak_set", "set", "a", "b", "c", "d", "page", "peak_page")
                ]

            counters = Counters()
            counters.cb = ctypes.sizeof(counters)
            ask = ctypes.WinDLL("psapi").GetProcessMemoryInfo
            ask.argtypes = [wintypes.HANDLE, ctypes.POINTER(Counters), wintypes.DWORD]
            process = ctypes.WinDLL("kernel32").GetCurrentProcess
            process.restype = wintypes.HANDLE
            assert ask(process(), ctypes.byref(counters), counters.cb)
            return counters.peak_page

        first = forklite.Database(**{limits!r}).head.executescript({setup!r})
        second = first.executescript({change!r})
        before = most()
        try:
            table = first.diff(second).tables[-1]
            rows = len(table.deleted) + len(table.inserted) + len(table.updated)
        except forklite.LimitError:
            rows = None
        print((most() - before, rows))
        """
    )
    return ast.literal_eval(out)


@pytest.mark.parametrize(
    ("setup", "change"),
    [
        ("CREATE TABLE t(k INTEGER, l INTEGER, v)", ROWS),
        # SQLite sorts the answers for the tables below, and has read all of
        # one before it gives its first row. Here by the key, which goes both
        # ways: the rows of one `k` at a time, and all have the same.
        (
            "CREATE TABLE t(k INTEGER, l INTEGER, v, PRIMARY KEY (k, l DESC)) WITHOUT ROWID",
            ROWS,
        ),
        # Here a table that is new, by what `ANALYZE` left. The index was
        # analyzed with one row in the table, and is taken for a small one.
        # The key was analyzed again.
        (
            "",
            "CREATE TABLE t(k INTEGER, l INTEGER, v, PRIMARY KEY (k, l)) WITHOUT ROWID;"
            "CREATE INDEX i ON t(v);"
            f"INSERT INTO t VALUES (1, 1, 1); ANALYZE; {ROWS} ANALYZE sqlite_autoindex_t_1",
        ),
        # The same for a table with a rowid, by an index made later.
        (
            "",
            "CREATE TABLE t(k INTEGER, l INTEGER, v); CREATE INDEX i ON t(k);"
            f"INSERT INTO t VALUES (1, 1, 1); ANALYZE; CREATE INDEX j ON t(l); {ROWS}",
        ),
    ],
)
def test_a_diff_over_a_limit_is_refused_before_its_answer_is_in_memory(setup, change):
    # The answer is some 64 MiB, and the limits are passed at once.
    mib = 1024 * 1024
    grew, rows = diff_in_a_new_process(UNLIMITED, setup, change)
    assert rows >= 16384
    assert grew > 40 * mib, "the measure does not see the answer"
    for limits in ({"max_rows": 100}, {"max_bytes": mib}):
        grew, rows = diff_in_a_new_process(limits, setup, change)
        assert rows is None
        assert grew < 20 * mib, limits
