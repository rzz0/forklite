"""What an expectation of `forklite.testing` adds to the diff under it.

The same check, that these rows changed so and no other row did, by the module,
by hand on the diff, and by two comparisons in stock SQL. Beside them is one that
asks less: SQLite counts the rows a connection wrote, and cannot say which other
row was written. The two states are there before the clock starts, on every side.
One thing moves: how many rows changed.
"""

from time import perf_counter_ns as now

from forklite.testing import Changes

import diffs
import ways
from bases import Shape
from rounds import Cell

SHAPE = Shape(10, tables=10)  # the middle one of the sweeps of `diffs.py`
COUNTS = ((1000, 2), (100, 4), (10, 10), (3, 60))
A_FEW = ((3, 30),)
CHANGED = [1, 10, 100, 1000]
LOOKED_AT = 100  # rows at the most in the three cases a check is held to first
THE_CUT = "diff_preview, 100 rows and 20 of a table at the most"


class Wrong(Exception):
    """A check that did not say what is the case."""


class Case:
    """Two states of a base, `count` rows apart, and what a test says of them.

    `unnamed` is how many of the rows it does not say: a check that holds has
    none, and one that fails has one."""

    def __init__(self, base, count, unnamed=0):
        self.base, self.count = base, count
        self.before, self.after = diffs.ends(diffs.Pair(base.shape, rows=count), base)
        table = "SELECT id, parent, n, body FROM t0 WHERE id = ?"
        ids = [1 + i * base.rows // count for i in range(count)]
        rows = [self.before.query(table, (id,))[0] for id in ids]
        self.rows = [(id, parent, n + 1, body) for id, parent, n, body in rows]
        self.said = self.rows[: count - unnamed]
        self.made = None

    def stock(self):
        """The same two states on one stock connection, the one before
        attached; and what its counters were before it wrote."""
        self.made = self.made or self.make()
        return self.made

    def make(self):
        conn = ways.connect(":memory:")
        conn.deserialize(self.before.to_bytes())
        conn.execute("ATTACH ':memory:' AS before")
        conn.deserialize(self.before.to_bytes(), name="before")
        mark = marks(conn)
        conn.executemany("UPDATE t0 SET n = n + 1 WHERE id = ?", [(row[0],) for row in self.rows])
        return conn, mark

    def close(self):
        if self.made:
            self.made[0].close()


# Each check takes a case, and raises `AssertionError` if the rows that changed
# are not those the case says. The text of the error is made, as pytest would.


def only_the_diff(case):
    case.before.diff(case.after)


def only_the_coverage(case):
    case.before.diff_coverage(case.after)


def the_first_rows(case):
    case.before.diff_preview(case.after)


def changes(case):
    """Each row named by its key, with its new value, and no other."""
    found = Changes(case.before, case.after)
    for id, _, n, _ in case.said:
        found.updated("t0", {"id": id}, now={"n": n})
    found.no_other()


def the_diff_by_hand(case):
    found = case.before.diff(case.after)
    assert not found.schema_added and not found.schema_removed
    rows = [
        (table.name, [row.values for row in table.updated], table.inserted, table.deleted)
        for table in found.tables
    ]
    said = [("t0", case.said, (), ())] if case.said else []
    assert rows == said, f"{rows} is not {said}"


COLUMNS = ("id", "parent", "n", "body")
SCHEMA = "SELECT type, name, sql FROM {}.sqlite_schema ORDER BY type, name"


def by_table(conn, sql):
    """The schemas compared, and `sql` asked of each table they have."""
    [ours, theirs] = [conn.execute(SCHEMA.format(name)).fetchall() for name in ("main", "before")]
    assert ours == theirs
    names = [name for kind, name, _ in ours if kind == "table"]
    return {name: rows for name in names if (rows := conn.execute(sql(name)).fetchall())}


def full_join(name):
    """One pass over both: the rows of either that the other has not, or has
    with another value. SQLite has it since 3.39."""
    a, b = ("(" + ", ".join(f"{side}.{c}" for c in COLUMNS) + ")" for side in "ab")
    row = ", ".join(f"a.{c}" for c in COLUMNS)
    return (
        f"SELECT b.id, {row} FROM main.{name} AS a FULL JOIN before.{name} AS b "
        f"ON a.id = b.id WHERE {a} IS NOT {b}"
    )


def by_join(case):
    conn, _ = case.stock()
    found = by_table(conn, full_join)
    said = {"t0": [(row[0], *row) for row in case.said]} if case.said else {}
    assert found == said, f"{found} is not {said}"


def by_except(case):
    """What most would write: the new rows less the old, and the old less the new."""
    conn, _ = case.stock()
    new = by_table(conn, lambda t: f"SELECT * FROM main.{t} EXCEPT SELECT * FROM before.{t}")
    old = by_table(conn, lambda t: f"SELECT * FROM before.{t} EXCEPT SELECT * FROM main.{t}")
    ids = {name: [row[0] for row in rows] for name, rows in old.items()}
    said = {"t0": case.said} if case.said else {}
    assert new == said, f"{new} is not {said}"
    assert ids == {name: [row[0] for row in rows] for name, rows in said.items()}


def marks(conn):
    """How many rows this connection wrote, and a count of the changes of the
    schema."""
    return conn.total_changes, conn.execute("PRAGMA main.schema_version").fetchone()[0]


def by_counters(case):
    """The rows the test names are read, and SQLite's own counter says that no
    other was written."""
    conn, (written, schema) = case.stock()
    for row in case.said:
        found = conn.execute("SELECT * FROM t0 WHERE id = ?", row[:1]).fetchone()
        assert found == row, f"{found} is not {row}"
    assert marks(conn) == (written + len(case.said), schema), "another row was written"


# (name, the check, whether it can fail)
WAYS = [
    ("Snapshot.diff", only_the_diff, False),
    (THE_CUT, the_first_rows, False),
    ("Snapshot.diff_coverage, which Changes asks too", only_the_coverage, False),
    ("Changes, each row named, no_other", changes, True),
    ("the diff, compared by hand", the_diff_by_hand, True),
    ("stock, a FULL JOIN of each table", by_join, True),
    ("stock, EXCEPT both ways", by_except, True),
    ("stock, the rows read, total_changes", by_counters, True),
]


def holds(check, case):
    """Whether the check passed. Any error but that of an expectation is raised."""
    try:
        check(case)
    except AssertionError as error:
        str(error)
        return False
    return True


def look(name, check, base, count):
    """Holds a check to three cases: nothing left out, one row left out, and
    one row said with another value."""
    case, lacks = Case(base, count), Case(base, count, unnamed=1)
    other = Case(base, count)
    other.said = [*other.rows[:-1], (*other.rows[-1][:2], other.rows[-1][2] + 1, "")]
    try:
        for what, each, expected in [
            ("the rows that changed", case, True),
            ("all but one of them", lacks, False),
            ("one with another value", other, False),
        ]:
            if holds(check, each) != expected:
                verdict = "holds" if not expected else "fails"
                raise Wrong(f"{name}: it {verdict} for {what}, {count} rows")
    finally:
        for each in (case, lacks, other):
            each.close()


def check(name, function, base, count=10):
    """What is wrong with a check, as sentences."""
    try:
        look(name, function, base, count)
    except Wrong as error:
        return [str(error)]
    return []


def cell(base, count, name, function, fails, counts):
    def open_():
        if fails is not None:
            look(name, function, base, min(count, LOOKED_AT))
        case = Case(base, count, unnamed=1 if fails else 0)
        if function in (by_join, by_except, by_counters):
            case.stock()

        def sample(i):
            start = now()
            held = holds(function, case)
            took = now() - start
            if held == bool(fails):
                raise SystemExit("a check does not say what is the case")
            return (took,)

        return sample, case.close

    rows = "1 row" if count == 1 else f"{count} rows"
    verdict = {None: "asked alone", False: "the check holds", True: "one row not named, it fails"}
    group = f"{base.shape}, {rows} changed: {verdict[fails]}"
    return Cell(group, name, open_, counts)


def cells(bases, directory, small):
    base, counts = bases(SHAPE), A_FEW if small else COUNTS
    made = []
    for count in [1, 10] if small else CHANGED:
        for fails in (None, False, True):
            for name, function, judges in WAYS:
                if judges == (fails is not None):
                    made.append(cell(base, count, name, function, fails, counts))
    return made


def checks(base):
    for name, function, judges in WAYS:
        if judges:
            yield f"an expectation, {name}", check(name, function, base)


def notes(bases, small):
    return ["the rows are of one table of ten; a check that fails is not told of one of them"]
