"""What `Snapshot.diff` costs, and beside it what could take its place.

From Python a diff is one call, so the whole call is what is timed. Its
parts are told by sweeps, each of which moves one thing from one middle
pair: 10 MB, ten tables, short rows, three rows changed in one table.
"""

import sqlite3
from dataclasses import dataclass, replace
from functools import cache
from time import perf_counter_ns as now

import forklite
from forklite.env import Environment

from bases import Shape
from rounds import Cell

COUNTS = ((1000, 10), (100, 10), (10, 60))
A_FEW = ((5, 5),)
SECOND_FILE = "after"


@dataclass(frozen=True)
class Pair:
    """A base and what is written to it to make the second snapshot."""

    shape: Shape
    tables: int = 1  # that change
    rows: int = 3  # that change in each of them
    how: str = "changed"

    def __str__(self):
        if self.how != "changed":
            return f"{self.shape}; {self.how}"
        tables = "one table" if self.tables == 1 else f"each of {self.tables} tables"
        return f"{self.shape}; {self.rows} rows changed in {tables}"


NOTHING_WRITTEN = "nothing written, every page shared"
WRITTEN_BACK = "one page written, and written back"
MIDDLE = Pair(Shape(10, tables=10))


@cache
def ends(pair, base):
    """The two snapshots of a pair."""
    before = forklite.load(base.path).head
    if pair.how == NOTHING_WRITTEN:
        with before.fork() as fork:
            return before, fork.snapshot()
    if pair.how == WRITTEN_BACK:
        # SQLite writes no page for `SET body = body`. The texts are in lower case.
        row = (base.rows // 2,)
        there = before.execute("UPDATE t0 SET body = upper(body) WHERE id = ?", row)
        return before, there.execute("UPDATE t0 SET body = lower(body) WHERE id = ?", row)
    with before.begin() as tx:
        for table in range(pair.tables):
            ids = [(1 + i * base.rows // pair.rows,) for i in range(pair.rows)]
            tx.executemany(f"UPDATE t{table} SET n = n + 1 WHERE id = ?", ids)
    return before, tx.snapshot


def pages_written(before, after):
    """Pages of 4 KiB of `after` that `before` does not share."""
    database = forklite.Database()
    database.promote(before)
    episode = Environment(database).episode()  # its base is the head
    database.promote(after)
    episode.rewind(database.head)
    return episode.stats()["pages_changed"]


def check(pair, base, diff):
    """The diff has the rows that were changed, and no other."""
    expected = {}
    if pair.how == "changed":
        ids = sorted({1 + i * base.rows // pair.rows for i in range(pair.rows)})
        assert len(ids) == pair.rows, f"{pair}: a table has {base.rows} rows"
        expected = {f"t{table}": ids for table in range(pair.tables)}
    found = {table.name: [row.key[0] for row in table.updated] for table in diff.tables}
    others = [t.name for t in diff.tables if t.inserted or t.deleted]
    if found != expected or others or diff.schema_added or diff.schema_removed:
        raise SystemExit(f"{pair}: the diff is not what was changed")


def diff_cell(pair, base, counts):
    def open_():
        before, after = ends(pair, base)
        check(pair, base, before.diff(after))

        def sample(i):
            start = now()
            before.diff(after)
            return (now() - start,)

        return sample, lambda: None

    return Cell("Snapshot.diff", str(pair), open_, counts)


def dbstat_cell(shape, base, counts):
    """The owner of every page, asked of SQLite on a fork just opened. The
    opening is not in the time; it is the cell of `fork_cell`."""

    def open_():
        before = forklite.load(base.path).head

        def sample(i):
            with before.fork() as fork:
                start = now()
                fork.query("SELECT name, pageno FROM dbstat")
                return (now() - start,)

        return sample, lambda: None

    has = forklite.Database().fork().query("SELECT sqlite_compileoption_used('ENABLE_DBSTAT_VTAB')")
    why = "" if has == [(1,)] else "not run: this build has no dbstat"
    group = "SELECT name, pageno FROM dbstat, on a Fork"
    return Cell(group, str(shape), open_, counts, not_run=why)


def fork_cell(shape, base, counts):
    """A connection opened and the schema read, which a diff does as well."""

    def open_():
        before = forklite.load(base.path).head

        def sample(i):
            start = now()
            before.fork().close()
            return (now() - start,)

        return sample, lambda: None

    return Cell("a Fork opened and closed", str(shape), open_, counts)


COLUMNS = ["parent", "n", "body"]
DIFFERS = " OR ".join(
    f"typeof(a.{c}) IS NOT typeof(b.{c}) OR a.{c} IS NOT b.{c} COLLATE BINARY" for c in COLUMNS
)


def three_queries(table):
    """What `Snapshot.diff` asks of a table: deleted, inserted, updated."""
    a, b = f"main.t{table} AS a", f"{SECOND_FILE}.t{table} AS b"
    row = "b.id, b.id, b.parent, b.n, b.body"
    return [
        f"SELECT a.id FROM {a} NOT INDEXED "
        f"WHERE NOT EXISTS (SELECT 1 FROM {b} WHERE a.id = b.id) ORDER BY a.id",
        f"SELECT {row} FROM {b} NOT INDEXED "
        f"WHERE NOT EXISTS (SELECT 1 FROM {a} WHERE a.id = b.id) ORDER BY b.id",
        f"SELECT {row} FROM {a} JOIN {b} ON a.id = b.id WHERE {DIFFERS} ORDER BY b.id",
    ]


def stock_cell(pair, base, counts):
    """The same comparison in Python's sqlite3, on one connection that has
    both images and stays open. It compiles each statement anew, as a diff
    does, and has a clock around each table."""

    def open_():
        before, after = ends(pair, base)
        conn = sqlite3.connect(":memory:", isolation_level=None, cached_statements=0)
        conn.deserialize(before.to_bytes())
        conn.execute(f"ATTACH ':memory:' AS {SECOND_FILE}")
        conn.deserialize(after.to_bytes(), name=SECOND_FILE)
        asked = [three_queries(table) for table in range(pair.shape.tables)]
        found = [[conn.execute(sql).fetchall() for sql in queries] for queries in asked]
        tables = before.diff(after).tables
        diff = {t.name: [row.key + row.values for row in t.updated] for t in tables}
        stock = {f"t{t}": updated for t, (_, _, updated) in enumerate(found) if updated}
        if diff != stock or any(deleted or inserted for deleted, inserted, _ in found):
            raise SystemExit(f"{pair}: stock SQLite finds another difference")

        def sample(i):
            changed = others = 0
            for table, queries in enumerate(asked):
                start = now()
                for sql in queries:
                    conn.execute(sql).fetchall()
                took = now() - start
                if table < pair.tables:
                    changed += took
                else:
                    others += took
            return (changed + others, changed, others)[: len(figures)]

        return sample, conn.close

    figures = ("all tables", "tables that changed", "tables that did not")
    if pair.tables in (0, pair.shape.tables):
        figures = figures[:1]
    return Cell("stock SQLite, table by table", str(pair), open_, counts, figures)


def pairs(small, rows_in_a_table):
    """The middle pair, then each sweep."""
    shape, a_hundredth = MIDDLE.shape, rows_in_a_table // 100
    sizes, tables, bodies = [1, 100], [1, 100, 1000], [20, 1000, 3000, 10_000]
    if small:
        sizes, tables, bodies = [1], [1, 100], [10_000]
    return [
        MIDDLE,
        *(Pair(replace(shape, mb=mb)) for mb in sizes),
        *(Pair(replace(shape, tables=count)) for count in tables),
        *(Pair(shape, tables=count) for count in [3, shape.tables]),
        # One row in a hundred of the table, and as many as that is of the base.
        *(Pair(shape, rows=rows) for rows in [a_hundredth, a_hundredth * shape.tables]),
        *(Pair(replace(shape, body=body)) for body in bodies),
        Pair(shape, tables=0, how=NOTHING_WRITTEN),
        Pair(shape, tables=0, how=WRITTEN_BACK),
    ]


def cells(bases, directory, small):
    counts = A_FEW if small else COUNTS
    every = pairs(small, bases(MIDDLE.shape).rows)
    shapes = list(dict.fromkeys(pair.shape for pair in every))
    made = [diff_cell(pair, bases(pair.shape), counts) for pair in every]
    made += [dbstat_cell(shape, bases(shape), counts) for shape in shapes]
    made += [fork_cell(shape, bases(shape), counts) for shape in shapes]
    made += [stock_cell(pair, bases(pair.shape), counts) for pair in every]
    return made


def notes(bases, small):
    """What each pair is, for the head of the record."""
    for pair in pairs(small, bases(MIDDLE.shape).rows):
        base = bases(pair.shape)
        written = pages_written(*ends(pair, base))
        yield f"pair: {pair}: {written} pages of {base.bytes // 4096} not shared"
