"""The first rows of a statement: `query_preview`.

Generated statements and limits are held to three oracles: to `query` on the
same snapshot with no limit, cut by a model of the rule; to `diff_preview`,
which has the rule too, in the library, for the rows of one table; and to the
standard `sqlite3` module, for the rows and for what a statement that writes
leaves. The rest is by hand: what a statement that was stopped leaves on its
connection, the statements SQLite calls read-only and that do something all the
same, and what a statement finds after its first row.
"""

import sqlite3
from contextlib import closing

import pytest
from hypothesis import given, settings
from hypothesis import strategies as st

import forklite

SCHEMA = """
CREATE TABLE t(id INTEGER PRIMARY KEY, a, b);
CREATE TABLE child(
    id INTEGER PRIMARY KEY,
    t INTEGER REFERENCES t,
    later INTEGER REFERENCES t DEFERRABLE INITIALLY DEFERRED
);
CREATE TABLE log(line);
CREATE TRIGGER gone AFTER DELETE ON t BEGIN INSERT INTO log VALUES (old.id); END;
"""
MANY = 10**9
# So many rows that no machine reads them within the deadline of a test, and
# still a number, so that a test that fails does so and does not hang.
ENDLESS = (
    f"WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < {MANY}) "
    "SELECT n FROM c"
)
NOT_UTF8 = "CAST(x'ff' AS TEXT)"


def image(*scripts, rows=()):
    with closing(sqlite3.connect(":memory:")) as conn:
        for script in (SCHEMA, *scripts):
            conn.executescript(script)
        with conn:
            conn.executemany("INSERT INTO t VALUES (?, ?, ?)", rows)
        return conn.serialize()


def numbered(count):
    return [(n, n * n, f"row {n}") for n in range(1, count + 1)]


def twin(snapshot):
    """The snapshot as a database of the standard module."""
    conn = sqlite3.connect(":memory:", isolation_level=None)
    conn.deserialize(snapshot.to_bytes())
    conn.execute("PRAGMA foreign_keys = ON")
    return conn


def dump(snapshot):
    with closing(twin(snapshot)) as conn:
        return list(conn.iterdump())


def size(value):
    if isinstance(value, str):
        return len(value.encode())
    return len(value) if isinstance(value, bytes) else 0


def first_of(rows, max_rows, max_bytes):
    """The rule, for rows that are all there: what is given and whether it is
    all of it."""
    given, whole = [], True
    for row in rows:
        if len(given) == max_rows or 8 * len(row) > max_bytes:
            return tuple(given), False
        max_bytes -= 8 * len(row)
        cells = []
        for value in row:
            fits = size(value) <= max_bytes
            max_bytes -= size(value) if fits else 0
            cells.append(value if fits else ...)
            whole = whole and fits
        given.append(tuple(cells))
    return tuple(given), whole


def outcome(call, *args, **options):
    """What a call gave, or what is to be compared of what it raised."""
    try:
        return call(*args, **options)
    except Exception as error:
        return type(error), str(error), getattr(error, "code", None)


def pool(db):
    return {name: count for name, count in db.stats().items() if name.startswith("pool")}


# ---------------------------------------------------------------------------
# Generated statements and limits.

VALUES = st.one_of(
    st.none(),
    st.integers(-5, 5),
    # Which every version of SQLite writes as the same text.
    st.sampled_from([0.5, -2.25, 3.0]),
    # Of one, two and four bytes a character.
    st.text("aé\U0001f600", max_size=12),
    st.binary(max_size=30),
)
READS = [
    "SELECT * FROM t ORDER BY id",
    "SELECT * FROM t ORDER BY a, id DESC",
    "SELECT b FROM t ORDER BY id",
    "SELECT a, a, b AS a FROM t WHERE id > 2 ORDER BY id",
    "SELECT x.a, y.b FROM t AS x, t AS y ORDER BY x.id, y.id",
    "SELECT typeof(a), count(b), max(b) FROM t GROUP BY 1 ORDER BY 1",
    "SELECT 1 WHERE 0",
    "VALUES (1, 'one'), (2, NULL), (3, x'0000')",
]
WRITES = [
    "INSERT INTO t(a, b) SELECT b, a FROM t RETURNING *",
    "UPDATE t SET a = b, b = a WHERE id % 2 RETURNING b, id",
    "DELETE FROM t WHERE id > 1 RETURNING a",
    "INSERT INTO t SELECT id, b, a FROM t WHERE true"
    " ON CONFLICT DO UPDATE SET a = 'again' RETURNING id, a",
    "DELETE FROM t",
    "UPDATE t SET a = 0 WHERE id < 0 RETURNING *",
    "CREATE TABLE more AS SELECT * FROM t",
]


@settings(max_examples=250, deadline=None)
@given(
    content=st.lists(st.tuples(VALUES, VALUES), max_size=8),
    sql=st.sampled_from(READS + WRITES),
    max_rows=st.one_of(st.integers(0, 12), st.just(100)),
    max_bytes=st.one_of(st.integers(0, 600), st.just(1_048_576)),
    held=st.sampled_from([(None, None), (3, None), (None, 90), (100_000, 100_000)]),
)
def test_a_preview_has_the_first_rows_query_gives(content, sql, max_rows, max_bytes, held):
    rows = [(n, *values) for n, values in enumerate(content, 1)]
    data = image(rows=rows)
    unbound = forklite.loads(data, max_rows=None, max_bytes=None)
    wanted = unbound.head.query(sql)
    discarded = pool(unbound)["pool_discarded"]
    db = forklite.loads(data, max_rows=held[0], max_bytes=held[1])
    base = db.head

    # The smaller of each limit, that of the call or that of the database.
    limits = [
        min(one, MANY if most is None else most)
        for one, most in zip((max_rows, max_bytes), held)
    ]
    given, finished = first_of(wanted, *limits)
    with base.begin() as tx:
        of_a_transaction = tx.query_preview(sql, max_rows=max_rows, max_bytes=max_bytes)
    of_a_snapshot = base.query_preview(sql, max_rows=max_rows, max_bytes=max_bytes)
    for preview in (of_a_transaction, of_a_snapshot):
        # By `repr`, which tells 1 from 1.0 and from True.
        assert repr(preview.rows) == repr(given)
        assert preview.finished is finished
        assert finished == (repr(list(preview.rows)) == repr(wanted))

    # What stock SQLite gives, and what it leaves.
    with closing(twin(base)) as conn:
        cursor = conn.execute(sql)
        names = tuple(one[0] for one in cursor.description or ())
        assert of_a_snapshot.columns == of_a_transaction.columns == names
        assert sorted(map(repr, cursor)) == sorted(map(repr, wanted))
        assert dump(tx.snapshot) == list(conn.iterdump())
    assert base.to_bytes() == data
    # A read makes no version. And no connection is lost but the one `query`
    # loses too: that of a `CREATE` whose table is discarded.
    assert tx.snapshot.same_as(base) or sql in WRITES
    assert pool(db)["pool_discarded"] == discarded == sql.startswith("CREATE")


@settings(max_examples=150, deadline=None)
@given(
    content=st.lists(st.tuples(VALUES, VALUES), min_size=1, max_size=8),
    max_rows=st.integers(0, 10),
    max_bytes=st.integers(0, 500),
)
def test_the_rule_is_that_of_the_preview_of_a_diff(content, max_rows, max_bytes):
    db = forklite.loads(image())
    empty = db.head
    full = empty.executemany("INSERT INTO t(a, b) VALUES (?, ?)", content)
    limits = {"max_rows": max_rows, "max_bytes": max_bytes}
    of_a_diff = empty.diff_preview(full, max_rows_per_table=max_rows, **limits)
    (table,) = [one for one in of_a_diff.tables if one.name == "t"]
    # A row there is its key and its values.
    preview = full.query_preview("SELECT id, * FROM t ORDER BY id", **limits)
    assert repr(preview.rows) == repr(tuple(key + values for key, values in table.inserted))
    # A diff does not look past the last row there is room for, and says that
    # it is not finished. Otherwise the two say the same.
    looked = len(table.inserted) < max_rows
    assert preview.finished == table.finished or (not looked and preview.finished)


# ---------------------------------------------------------------------------
# The limits.


def test_a_preview_says_what_it_has_and_does_not_change():
    base = forklite.loads(image(rows=numbered(3))).head
    preview = base.query_preview("SELECT id, b AS name FROM t WHERE id >= ? ORDER BY id", (2,))
    assert type(preview) is forklite.QueryPreview
    assert preview.columns == ("id", "name")
    assert preview.rows == ((2, "row 2"), (3, "row 3")) and preview.finished is True
    assert repr(preview) == "<forklite.QueryPreview, rows: 2, columns: 2, finished>"
    named = base.query_preview("SELECT b FROM t WHERE id < :n", {"n": 9}, max_rows=1)
    assert named.rows == (("row 1",),) and named.finished is False
    assert repr(named) == "<forklite.QueryPreview, rows: 1, columns: 1, not finished>"
    for name in ("columns", "rows", "finished", "other"):
        with pytest.raises(AttributeError):
            setattr(preview, name, ())
    # A fork is under no limit, and runs SQL its author wrote.
    assert not hasattr(forklite.Fork, "query_preview")


def test_without_limits_a_preview_has_those_of_the_preview_of_a_diff():
    base = forklite.loads(image(), deadline=10.0).head
    hundred = base.query_preview(ENDLESS)
    assert hundred.rows == tuple((n,) for n in range(1, 101)) and not hundred.finished
    # 1,048,576 bytes: with the eight of the value one of 1,048,568 fits.
    for length, fits in ((1_048_568, True), (1_048_569, False)):
        preview = base.query_preview("SELECT zeroblob(?)", (length,))
        assert (preview.rows[0][0] is not ..., preview.finished) == (fits, fits)


def test_a_result_of_exactly_the_limit_is_finished():
    base = forklite.loads(image(rows=numbered(3))).head
    ids, texts = "SELECT id FROM t ORDER BY id", "SELECT b FROM t ORDER BY id"
    for most, finished in ((2, False), (3, True), (4, True)):
        preview = base.query_preview(ids, max_rows=most)
        assert (len(preview.rows), preview.finished) == (min(most, 3), finished)
    # Three rows of one value, of eight bytes and of eight and five.
    for sql, exact in ((ids, 24), (texts, 39)):
        assert base.query_preview(sql, max_bytes=exact).finished
        short = base.query_preview(sql, max_bytes=exact - 1)
        assert not short.finished
        # The last value is cut where it has a length, and else the row is.
        assert len(short.rows) == (3 if sql == texts else 2)
    assert short.rows == (("row 1",), ("row 2",), (...,))


def test_a_value_that_is_cut_takes_no_room_from_the_next():
    base = forklite.loads(image()).head
    long = "x" * 80
    sql = f"VALUES ('{long}', 'ab', NULL), (CAST('{long}' AS BLOB), 'c', 1), ('d', '', 2.5)"
    # The eight bytes of each value of a row are taken first.
    preview = base.query_preview(sql, max_bytes=24 + 2 + 24 + 1 + 24)
    assert preview.rows == ((..., "ab", None), (..., "c", 1), (..., "", 2.5))
    assert not preview.finished
    # With a byte less a row ends the result, also if the one after would not.
    preview = base.query_preview(sql, max_bytes=24 + 2 + 23)
    assert preview.rows == ((..., "ab", None),) and not preview.finished


def test_a_limit_of_nothing_runs_the_statement_all_the_same():
    base = forklite.loads(image(rows=numbered(3))).head
    for limits in ({"max_rows": 0}, {"max_bytes": 0}, {"max_rows": 0, "max_bytes": 0}):
        some = base.query_preview("SELECT id, b FROM t", **limits)
        assert (some.columns, some.rows, some.finished) == (("id", "b"), (), False)
        none = base.query_preview("SELECT id, b FROM t WHERE id > 9", **limits)
        assert (none.columns, none.rows, none.finished) == (("id", "b"), (), True)
        with base.begin() as tx:
            gone = tx.query_preview("DELETE FROM t WHERE id > 1 RETURNING id", **limits)
            assert (gone.columns, gone.rows, gone.finished) == (("id",), (), False)
            plain = tx.query_preview("DELETE FROM t", **limits)
            assert (plain.columns, plain.rows, plain.finished) == ((), (), True)
        assert tx.snapshot.query("SELECT line FROM log ORDER BY line") == [(1,), (2,), (3,)]


def test_what_a_limit_may_be_is_what_it_may_be_for_a_diff():
    base = forklite.loads(image(rows=numbered(3))).head
    for name in ("max_rows", "max_bytes"):
        for value in (-1, 2**64, 1.0, "3", None, 2**64 - 1, True):
            of_a_diff = outcome(base.diff_preview, base, **{name: value})
            with base.begin() as tx:
                for where in (base, tx):
                    ours = outcome(where.query_preview, "SELECT 1", **{name: value})
                    assert isinstance(ours, tuple) == isinstance(of_a_diff, tuple), value
                    if isinstance(ours, tuple):
                        assert ours == of_a_diff, value
    with pytest.raises(TypeError):
        base.query_preview("SELECT 1", (), 5)


def test_query_still_raises_over_the_limits_a_preview_stops_at():
    base = forklite.loads(image(rows=numbered(3)), max_rows=2, max_bytes=30).head
    for sql in ("SELECT id FROM t", "SELECT b FROM t WHERE id = 1 UNION ALL SELECT zeroblob(10)"):
        with pytest.raises(forklite.LimitError):
            base.query(sql)
        preview = base.query_preview(sql, max_rows=MANY, max_bytes=MANY)
        assert len(preview.rows) == 2 and not preview.finished


# ---------------------------------------------------------------------------
# What is run, and how far.


def test_a_statement_that_only_reads_is_stopped_at_the_limit():
    # Red after the deadline if the statement is read to its end.
    db = forklite.loads(image(), deadline=10.0)
    ten = tuple((n,) for n in range(1, 11))
    with db.head.begin() as tx:
        for where in (db.head, tx):
            preview = where.query_preview(ENDLESS, max_rows=10)
            assert preview.rows == ten and not preview.finished
            # By the bytes as well.
            preview = where.query_preview(ENDLESS, max_bytes=80)
            assert preview.rows == ten and not preview.finished


@pytest.mark.parametrize("most", range(6))
def test_a_statement_that_writes_makes_every_change(most):
    db = forklite.loads(image(rows=numbered(4)))
    for sql in WRITES:
        with closing(twin(db.head)) as conn:
            count = len(conn.execute(sql).fetchall())
            wanted = list(conn.iterdump())
        with db.head.begin() as tx:
            preview = tx.query_preview(sql, max_rows=most)
            assert (len(preview.rows), preview.finished) == (min(most, count), count <= most)
            # In the transaction too, and not only once it is committed.
            seen = tx.query("SELECT (SELECT count(*) FROM t), (SELECT count(*) FROM log)")
        assert dump(tx.snapshot) == wanted
        assert tx.snapshot.query("SELECT (SELECT count(*) FROM t), count(*) FROM log") == seen


# What SQLite finds before it returns the first row.
FAILS = [
    ("INSERT INTO t(id) SELECT 7 - id FROM t WHERE id < 4 RETURNING id", "UNIQUE"),
    ("DELETE FROM t RETURNING abs(CASE id WHEN 4 THEN -9223372036854775807 - 1 END)", "overflow"),
    ("INSERT INTO child(t) VALUES (1), (2), (99) RETURNING id", "FOREIGN KEY"),
]


@pytest.mark.parametrize("most", range(5))
@pytest.mark.parametrize(("sql", "said"), FAILS)
def test_a_statement_that_writes_and_fails_raises_however_few_rows_are_asked(sql, said, most):
    db = forklite.loads(image(rows=numbered(4)))
    before = dump(db.head)
    with db.head.begin() as tx:
        for where in (db.head, tx):
            with pytest.raises(forklite.SqliteError, match=said) as error:
                where.query_preview(sql, max_rows=most)
            assert outcome(where.query, sql) == (type(error.value), str(error.value), error.value.code)
        # As with any statement that fails, the transaction goes on.
        assert tx.is_open
    assert dump(tx.snapshot) == before
    assert pool(db)["pool_discarded"] == 0


@pytest.mark.parametrize("most", range(5))
def test_a_statement_that_fails_after_its_last_row_raises_too(most):
    # On a snapshot a statement is a transaction of its own, whose commit is
    # its last step. Such a key is looked at there, and pages are written that
    # the quota may refuse.
    small = forklite.loads(image(rows=numbered(4)), quota_pages=8)
    big = "INSERT INTO log VALUES (zeroblob(9000)), (zeroblob(9000)), (zeroblob(30000)) RETURNING 1"
    for db, sql, code in (
        (
            forklite.loads(image(rows=numbered(4))),
            "INSERT INTO child(later) VALUES (1), (2), (99) RETURNING id",
            sqlite3.SQLITE_CONSTRAINT,
        ),
        (small, big, sqlite3.SQLITE_FULL),
    ):
        wanted = outcome(db.head.query, sql)
        assert wanted[0] is forklite.SqliteError and wanted[2] == code
        assert outcome(db.head.query_preview, sql, max_rows=most) == wanted
        assert pool(db)["pool_discarded"] == 0
        # In a transaction it is the commit that finds it.
        with pytest.raises(forklite.SqliteError) as error, db.head.begin() as tx:
            assert len(tx.query_preview(sql, max_rows=most).rows) == min(most, 3)
        assert error.value.code == code


def test_a_statement_that_reads_does_not_come_to_a_failure_past_the_limit():
    base = forklite.loads(image(rows=numbered(5))).head
    sql = "SELECT abs(CASE id WHEN 4 THEN -9223372036854775807 - 1 ELSE id END) FROM t"
    preview = base.query_preview(sql, max_rows=2)
    assert preview.rows == ((1,), (2,)) and not preview.finished
    # The row that is one too many is looked for, and here it is the failure.
    for most in (3, 4, 100):
        with pytest.raises(forklite.SqliteError, match="overflow"):
            base.query_preview(sql, max_rows=most)


@pytest.mark.parametrize("change", ["ADD COLUMN c DEFAULT 5", "RENAME COLUMN a TO c", "DROP COLUMN a"])
@pytest.mark.parametrize("limits", [{}, {"max_rows": 1}, {"max_rows": 0}])
def test_the_columns_are_those_the_table_has_now(change, limits):
    # The statement is in the cache of the connection as it was compiled
    # before, and SQLite compiles it again on its first step.
    db = forklite.loads(image(rows=numbered(2)))
    with db.head.begin() as tx:
        for where in ("true", "false"):
            sql = f"SELECT * FROM t WHERE {where}"
            assert tx.query_preview(sql, **limits).columns == ("id", "a", "b")
        tx.execute(f"ALTER TABLE t {change}")
        for where in ("true", "false"):
            sql = f"SELECT * FROM t WHERE {where}"
            preview = tx.query_preview(sql, **limits)
            assert preview.columns == tuple(row[1] for row in tx.query("PRAGMA table_info(t)"))
            assert list(preview.rows) == tx.query(sql)[: limits.get("max_rows")]


def test_text_that_is_not_utf8_raises_only_where_it_is_handed_back():
    db = forklite.loads(image(rows=numbered(3)))
    base = db.head
    sql = f"SELECT id, CASE WHEN id = 3 THEN {NOT_UTF8} ELSE b END AS said FROM t"
    writes = f"UPDATE t SET a = 0 RETURNING id, CASE WHEN id = 3 THEN {NOT_UTF8} ELSE b END AS said"
    for text in (sql, writes):
        with base.begin() as tx:
            wanted = outcome(tx.query, text)
        assert wanted[0] is ValueError and "column said holds text" in wanted[1]
        for where in (base, base.begin()):
            assert outcome(where.query_preview, text) == wanted
        for where in (base, base.begin()):
            # Past the limit, of rows and of bytes, and in a value that is cut.
            for limits in ({"max_rows": 2}, {"max_bytes": 57}):
                preview = where.query_preview(text, **limits)
                assert preview.rows == ((1, "row 1"), (2, "row 2"))
                assert not preview.finished
            preview = where.query_preview(text, max_bytes=58)
            assert preview.rows == ((1, "row 1"), (2, "row 2"), (3, ...)) and not preview.finished


# ---------------------------------------------------------------------------
# What holds a statement, and what one leaves.


def test_what_holds_query_holds_a_preview():
    writes = "INSERT INTO log WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c "
    refused = {
        "DROP TABLE t": {},
        "ATTACH ':memory:' AS other": {},
        "PRAGMA user_version = 3": {},
        "COMMIT": {},
        "SELECT load_extension('x')": {},
        writes + "WHERE n < 400) SELECT zeroblob(4000) FROM c RETURNING 1": {},
        f"SELECT count(*) FROM ({ENDLESS})": {"deadline": 0.2},
        "SELECT 1; SELECT 2": {},
        "SELEC": {},
        "": {},
        "SELECT 1\0": {},
        "SELECT ?": {},
    }
    for sql, options in refused.items():
        db = forklite.loads(image(), **{"policy": "dml", "quota_pages": 64, **options})
        before = pool(db)["pool_discarded"]
        for begin in (False, True):
            ways = []
            for name in ("query", "query_preview"):
                where = db.head.begin() if begin else db.head
                ways.append(outcome(getattr(where, name), sql))
            assert isinstance(ways[0], tuple) and ways[0] == ways[1], sql
        assert pool(db)["pool_discarded"] == before
    with db.head.begin() as tx:
        pass
    with pytest.raises(forklite.ClosedError):
        tx.query_preview("SELECT 1")


def test_a_statement_that_was_stopped_leaves_nothing_on_its_connection():
    # One connection, which every call has, against a new one for each.
    options = {"max_rows": None, "deadline": 60.0, "quota_pages": 8_192}
    db, fresh = (forklite.loads(image(rows=numbered(300)), pool_size=n, **options) for n in (1, 0))
    pairs = [
        [one.head, one.head.execute("DELETE FROM t WHERE id % 7 = 0")] for one in (db, fresh)
    ]
    cut = [
        ("SELECT * FROM t WHERE id > ?", (3,)),
        ("SELECT x.id, y.id FROM t AS x, t AS y WHERE x.id <> y.id + ?", (1,)),
        # A sort that is in a temporary file when it is stopped.
        ("SELECT id, zeroblob(20000 + ?) AS z FROM t ORDER BY z, id DESC", (1,)),
        ("SELECT id FROM t ORDER BY b, id + ?", (0,)),
        ("DELETE FROM t WHERE id > ? RETURNING *", (4,)),
        ("PRAGMA table_info(t)", ()),
    ]
    begun = pool(db)
    calls = 0
    for sql, params in cut:
        for which in (0, 1, 0):
            snapshot = pairs[0][which]
            assert not snapshot.query_preview(sql, params, max_rows=2).finished
            with snapshot.begin() as tx:
                assert not tx.query_preview(sql, params, max_rows=2).finished
                # The next statement of the transaction, and the same again.
                if sql.startswith("DELETE"):
                    assert tx.query("SELECT count(*) FROM t") == [(4,)]
                else:
                    assert not tx.query_preview(sql, params, max_rows=1).finished
                    assert tx.query(sql, params) == pairs[1][which].query(sql, params)
            assert tx.snapshot.same_as(snapshot) or sql.startswith("DELETE")
            # The next user, on the other snapshot: with the statement that was
            # stopped, with other values for it, and with a write.
            other = 1 - which
            for text, values in (
                (sql, params),
                (sql, tuple(value + 1 for value in params)),
                ("SELECT count(*), sum(id) FROM t", ()),
                ("SELECT id FROM t WHERE last_insert_rowid() = 0 AND id < 9", ()),
            ):
                found, wanted = (pair[other].query(text, values) for pair in pairs)
                assert found == wanted, text
            made = [pair[other].execute("UPDATE t SET a = 1 WHERE id = 5") for pair in pairs]
            assert dump(made[0]) == dump(made[1])
            calls += 7
    ended = pool(db)
    assert ended["pool_discarded"] == begun["pool_discarded"] == 0
    assert ended["pool_opened"] == begun["pool_opened"] and ended["pooled_connections"] == 1
    assert ended["pool_reused"] - begun["pool_reused"] == calls
    # There was such a file, or the case above shows nothing.
    assert db.stats()["quota_peak_pages"] > 500 and db.stats()["quota_refused"] == 0


# Each is read-only to SQLite, or returns rows as it does something, or both.
EFFECTS = [
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT s",
    "ATTACH ':memory:' AS other",
    "PRAGMA incremental_vacuum(5)",
    "PRAGMA incremental_vacuum",
    "PRAGMA user_version = 7",
    "PRAGMA journal_mode = memory",
    "PRAGMA journal_mode",
    "PRAGMA cache_size = 77",
    "PRAGMA foreign_keys = 0",
    "PRAGMA foreign_key_check",
    "PRAGMA integrity_check",
    "PRAGMA optimize(0x10002)",
    "PRAGMA pragma_list",
    "ANALYZE",
    "VACUUM",
    "CREATE TEMP TABLE temporary AS SELECT * FROM t",
    "EXPLAIN DELETE FROM t",
    "EXPLAIN QUERY PLAN DELETE FROM t",
    "SELECT optimize(words) FROM words LIMIT 1",
]


@pytest.mark.parametrize("sql", EFFECTS)
@pytest.mark.parametrize("policy", ["trusted", "dml_ddl"])
def test_a_statement_with_an_effect_leaves_what_it_leaves_after_query(sql, policy):
    script = """
    PRAGMA auto_vacuum = 2; VACUUM;
    CREATE VIRTUAL TABLE words USING fts4(word);
    INSERT INTO words VALUES ('one'), ('two'); INSERT INTO words VALUES ('three');
    """
    rows = [(n, n, "x" * 500) for n in range(400)]
    with closing(sqlite3.connect(":memory:")) as conn:
        conn.deserialize(image(script, rows=rows))
        conn.execute("DELETE FROM t WHERE id > 40")
        conn.commit()
        data = conn.serialize()

    def left(name, **limits):
        """What a call leaves in its transaction and on its connection."""
        db = forklite.loads(data, policy=policy, pool_size=1)
        tx = db.head.begin()
        made = outcome(getattr(tx, name), sql, **limits)
        failed = made if isinstance(made, tuple) else None
        after = outcome(tx.query, "SELECT count(*), total(length(b)) FROM t")
        ended = outcome(tx.commit)
        content = ended.to_bytes() if isinstance(ended, forklite.Snapshot) else ended
        settings = [outcome(db.head.query, f"PRAGMA {one}") for one in ("cache_size", "foreign_keys")]
        read = outcome(getattr(db.head, name), sql, **limits)
        failed_read = read if isinstance(read, tuple) else None
        return failed, after, content, settings, failed_read, pool(db)

    wanted = left("query")
    for limits in ({"max_rows": 0}, {"max_rows": 1}, {"max_bytes": 0}, {}):
        assert left("query_preview", **limits) == wanted, limits


def test_an_index_is_merged_only_if_the_statement_gets_to_the_call():
    # `optimize` of FTS4 merges the index of a table from inside a `SELECT`,
    # which SQLite calls read-only. No policy lets it through but "trusted",
    # and there a call for a row that is not read is not made. What is found by
    # the index is the same.
    script = "CREATE VIRTUAL TABLE words USING fts4(word);"
    sql = "SELECT CASE rowid WHEN 5 THEN optimize(words) END FROM words"
    for policy in ("read_only", "dml", "dml_ddl"):
        head = forklite.loads(image(script), policy=policy).head
        for name in ("query", "query_preview"):
            with pytest.raises(forklite.SqliteError, match="not authorized to use function"):
                getattr(head, name)(sql)
    base = forklite.loads(image(script), policy="trusted").head
    for n in range(1, 6):
        base = base.execute("INSERT INTO words(rowid, word) VALUES (?, ?)", (n, f"word{n}"))
    parts = {}
    for limits in ({}, {"max_rows": 1}):
        with base.begin() as tx:
            assert tx.query_preview(sql, **limits).finished == (not limits)
        parts[bool(limits)] = tx.snapshot.query("SELECT count(*) FROM words_segdir")
        for n in range(1, 6):
            found = tx.snapshot.query("SELECT rowid FROM words WHERE words MATCH ?", (f"word{n}",))
            assert found == [(n,)]
    assert parts == {False: [(1,)], True: [(5,)]}


# `pragma_optimize` runs `ANALYZE` from inside a `SELECT`, which SQLite calls
# read-only, and a policy refuses that as the statement runs. Here both come at
# the second row.
LATE = [
    "SELECT 1 UNION ALL SELECT * FROM pragma_optimize(0x10002)",
    "SELECT CASE b WHEN 2 THEN (SELECT count(*) FROM pragma_optimize(0x10002)) END FROM many",
]


def worth_an_analyze():
    head = forklite.loads(image()).head.executescript(
        "CREATE TABLE many(a, b); CREATE INDEX many_a ON many(a);"
        "WITH RECURSIVE n(n) AS (VALUES (1) UNION ALL SELECT n + 1 FROM n WHERE n < 3000)"
        "INSERT INTO many SELECT n % 7, n FROM n;"
    )
    return head.to_bytes()


@pytest.mark.parametrize("sql", LATE)
def test_what_is_past_the_limit_is_neither_done_nor_refused(sql):
    data = worth_an_analyze()
    tables = "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'sqlite_stat%'"

    head = forklite.loads(data, policy="trusted").head
    for name, limits, reached in (
        ("query", {}, True),
        ("query_preview", {"max_rows": 5000}, True),
        # The row that is one too many is looked for.
        ("query_preview", {"max_rows": 1}, True),
        ("query_preview", {"max_rows": 0}, False),
        ("query_preview", {"max_bytes": 0}, False),
    ):
        with head.begin() as tx:
            getattr(tx, name)(sql, **limits)
            assert (tx.query(tables)[0][0] > 0) is reached, (name, limits)
        assert tx.snapshot.same_as(head) is not reached, (name, limits)

    for policy in ("read_only", "dml", "dml_ddl"):
        db = forklite.loads(data, policy=policy)
        with db.head.begin() as tx:
            for where in (db.head, tx):
                refused = outcome(where.query, sql)
                assert refused[:2] == (forklite.SqliteError, "not authorized")
                for limits in ({}, {"max_rows": 1}):
                    assert outcome(where.query_preview, sql, **limits) == refused
                for limits in ({"max_rows": 0}, {"max_bytes": 0}):
                    preview = where.query_preview(sql, **limits)
                    assert (preview.rows, preview.finished) == ((), False)
                    assert len(preview.columns) == 1
            assert tx.query("SELECT count(*) FROM many") == [(3000,)]
        assert tx.snapshot.same_as(db.head)
        assert db.stats()["pool_discarded"] == 0
