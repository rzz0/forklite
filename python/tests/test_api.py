"""What the classes and functions of the package do."""

import os
import sqlite3

import pytest

import forklite

SCHEMA = """
CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER);
INSERT INTO users VALUES (1, 'Ada', 36), (2, 'Grace', 45), (3, 'Edsger', NULL);
"""


def image(script=SCHEMA):
    """A database file as bytes, made by the standard module."""
    stock = sqlite3.connect(":memory:")
    stock.executescript(script)
    data = stock.serialize()
    stock.close()
    return data


@pytest.fixture
def db():
    return forklite.loads(image())


def test_an_empty_database_has_no_tables():
    head = forklite.Database().head
    assert head.query("SELECT count(*) FROM sqlite_schema") == [(0,)]
    assert head.query("SELECT 1 WHERE 0") == []


def test_rows_come_as_tuples_or_as_dicts(db):
    sql = "SELECT id, name, age FROM users WHERE id <= ? ORDER BY id"
    assert db.head.query(sql, (2,)) == [(1, "Ada", 36), (2, "Grace", 45)]
    assert db.head.query_dicts(sql, [2]) == [
        {"id": 1, "name": "Ada", "age": 36},
        {"id": 2, "name": "Grace", "age": 45},
    ]
    assert db.head.query_dicts("SELECT 1 AS a, 2 AS a") == [{"a": 2}]


def test_a_query_discards_what_it_writes(db):
    head = db.head
    assert head.query("DELETE FROM users WHERE id = 1 RETURNING name") == [("Ada",)]
    assert head.query("SELECT count(*) FROM users") == [(3,)]
    assert head.query("CREATE TABLE more(a)") == []
    assert head.query("SELECT count(*) FROM sqlite_schema WHERE name = 'more'") == [(0,)]


def test_a_statement_returns_a_new_snapshot_and_leaves_its_parent(db):
    base = db.head
    child = base.execute("UPDATE users SET age = age + 1 WHERE id = ?", (1,))
    other = base.execute("DELETE FROM users WHERE id = :id", {"id": 1})
    assert base.query("SELECT age FROM users WHERE id = 1") == [(36,)]
    assert child.query("SELECT age FROM users WHERE id = 1") == [(37,)]
    assert other.query("SELECT age FROM users WHERE id = 1") == []
    # Rows a statement returns are read and dropped.
    last = child.execute("DELETE FROM users WHERE id > 1 RETURNING name")
    assert last.query("SELECT name FROM users") == [("Ada",)]
    # The head did not move.
    assert db.head.same_as(base)


def test_many_rows_go_in_one_transaction_or_not_at_all(db):
    base = db.head
    insert = "INSERT INTO users VALUES (?, ?, ?)"
    child = base.executemany(insert, [(4, "Alan", 41), (5, "Barbara", None)])
    assert child.query("SELECT count(*) FROM users") == [(5,)]
    assert base.executemany(insert, iter([[6, "Kurt", 71]])).query(
        "SELECT name FROM users WHERE id = 6"
    ) == [("Kurt",)]
    assert base.executemany(insert, []).query("SELECT count(*) FROM users") == [(3,)]
    # The second row repeats a key: the first is not kept either.
    with pytest.raises(forklite.SqliteError, match="UNIQUE constraint failed"):
        base.executemany(insert, [(7, "Emmy", 53), (1, "Ada again", 0)])
    with pytest.raises(ValueError, match="takes 3 parameters and 2 were given"):
        base.executemany(insert, [(7, "Emmy", 53), (8, "John")])
    assert base.query("SELECT count(*) FROM users") == [(3,)]


def test_a_script_runs_in_one_transaction_or_not_at_all(db):
    base = db.head
    child = base.executescript(
        """
        CREATE TABLE notes(id INTEGER PRIMARY KEY, user INTEGER REFERENCES users, body TEXT);
        INSERT INTO notes(user, body) VALUES (1, 'first; with a semicolon');
        UPDATE users SET age = 0;
        """
    )
    assert child.query("SELECT body FROM notes") == [("first; with a semicolon",)]
    assert child.query("SELECT DISTINCT age FROM users") == [(0,)]
    with pytest.raises(forklite.SqliteError, match="no such table: missing"):
        base.executescript("DELETE FROM users; INSERT INTO missing VALUES (1);")
    assert base.query("SELECT count(*) FROM users") == [(3,)]
    # An empty script is a snapshot with the same content.
    assert base.executescript("").query("SELECT count(*) FROM users") == [(3,)]
    # One statement at a time everywhere else.
    with pytest.raises(forklite.SqliteError):
        base.execute("DELETE FROM users; DELETE FROM users")
    # The transaction is the package's: a script cannot open one inside it.
    # The policy refuses the statement, and with no policy SQLite does.
    with pytest.raises(forklite.SqliteError, match="not authorized"):
        base.executescript("BEGIN; DELETE FROM users;")
    assert base.query("SELECT count(*) FROM users") == [(3,)]
    trusted = forklite.loads(image(), policy="trusted").head
    with pytest.raises(forklite.SqliteError, match="within a transaction"):
        trusted.executescript("BEGIN; DELETE FROM users;")
    assert trusted.query("SELECT count(*) FROM users") == [(3,)]


def test_promote_and_compare_and_promote(db):
    base = db.head
    one = base.execute("DELETE FROM users WHERE id = 1")
    two = base.execute("DELETE FROM users WHERE id = 2")
    assert not one.same_as(base) and not one.same_as(two)

    assert db.promote(one).same_as(base)
    assert db.head.same_as(one)
    # The head moved since `base` was read, so this does nothing.
    assert db.compare_and_promote(base, two) is False
    assert db.head.same_as(one)
    assert db.compare_and_promote(one, two) is True
    assert db.head.same_as(two)
    # Every version is still there to read.
    assert base.query("SELECT count(*) FROM users") == [(3,)]
    assert db.head.query("SELECT id FROM users ORDER BY id") == [(1,), (3,)]
    with pytest.raises(TypeError):
        db.promote(db)


def test_a_database_round_trips_through_bytes_and_files(db, tmp_path):
    child = db.head.execute("INSERT INTO users VALUES (4, 'Alan', 41)")
    rows = child.query("SELECT * FROM users ORDER BY id")
    data = child.to_bytes()
    assert isinstance(data, bytes) and data.startswith(b"SQLite format 3\x00")
    assert len(data) == child.page_count * 4096

    assert forklite.loads(data).head.query("SELECT * FROM users ORDER BY id") == rows
    stock = sqlite3.connect(":memory:")
    stock.deserialize(data)
    assert stock.execute("SELECT * FROM users ORDER BY id").fetchall() == rows
    assert stock.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
    stock.close()

    path = tmp_path / "out.db"
    path.write_bytes(b"what was there before")
    assert child.save(path) is None
    assert path.read_bytes() == data
    stock = sqlite3.connect(path)
    assert stock.execute("SELECT * FROM users ORDER BY id").fetchall() == rows
    stock.close()
    assert forklite.load(path).head.query("SELECT * FROM users ORDER BY id") == rows
    with pytest.raises(OSError):
        child.save(tmp_path / "no such directory" / "out.db")


@pytest.mark.parametrize("page_size", [512, 4096, 65536])
def test_the_size_in_bytes_and_the_page_size_are_those_sqlite_gives(page_size):
    stock = sqlite3.connect(":memory:")
    stock.executescript(f"PRAGMA page_size={page_size}; CREATE TABLE t(v);")
    assert stock.execute("PRAGMA page_size").fetchall() == [(page_size,)]
    # One page for the schema and one for the table.
    assert stock.execute("PRAGMA page_count").fetchall() == [(2,)]
    data = stock.serialize()

    base = forklite.loads(data).head
    assert (base.size_bytes, base.sqlite_page_size) == (2 * page_size, page_size)
    assert len(data) == len(base.to_bytes()) == base.size_bytes
    # The unit of `page_count` is 4 KiB in each of them.
    assert base.page_count == {512: 1, 4096: 2, 65536: 32}[page_size]

    grow = "INSERT INTO t VALUES (zeroblob(200000))"
    child = base.execute(grow)
    stock.execute(grow)
    stock.commit()
    assert (child.size_bytes, child.sqlite_page_size) == (len(stock.serialize()), page_size)
    assert base.size_bytes == 2 * page_size
    stock.close()


@pytest.mark.parametrize("page_size", [512, 4096, 65536])
def test_a_file_that_ends_inside_its_last_page_is_whole_after_a_write(page_size):
    stock = sqlite3.connect(":memory:")
    stock.executescript(f"PRAGMA page_size={page_size}; CREATE TABLE u(v); CREATE TABLE t(v);")
    data = bytearray(stock.serialize())
    stock.close()
    # No count of pages, as in a file of a SQLite older than 3.7.0.
    data[28:32] = bytes(4)
    short = bytes(data[: -page_size + 100])
    base = forklite.loads(short).head
    assert base.to_bytes() == short
    after = base.execute("INSERT INTO u VALUES (7)")
    assert (base.size_bytes, after.size_bytes) == (len(short), len(data))
    assert forklite.loads(after.to_bytes()).head.query("SELECT v FROM u") == [(7,)]


def test_a_vacuum_to_another_page_size_is_seen(db):
    base = db.head
    before = (base.size_bytes, base.sqlite_page_size)
    with base.fork() as fork:
        fork.executescript("PRAGMA page_size = 512; VACUUM;")
        after = fork.snapshot()
        assert after.sqlite_page_size == 512
        assert fork.query("PRAGMA page_count") == [(after.size_bytes // 512,)]
    assert (base.size_bytes, base.sqlite_page_size) == before == (8192, 4096)


def test_an_empty_database_has_no_page_size_and_a_damaged_one_an_error():
    for empty in (forklite.Database().head, forklite.loads(b"").head):
        assert (empty.size_bytes, empty.page_count) == (0, 0)
        assert empty.sqlite_page_size is None

    data = bytearray(image())
    data[16:18] = (3000).to_bytes(2, "big")
    damaged = forklite.loads(bytes(data)).head
    assert damaged.size_bytes == len(data)
    with pytest.raises(forklite.InvalidImageError, match="page size"):
        damaged.sqlite_page_size
    # SQLite says the same of it on the first read.
    with pytest.raises(forklite.SqliteError, match="not a database"):
        damaged.query("SELECT 1 FROM users")


def test_save_replaces_a_file_whole_or_not_at_all(db, tmp_path):
    path, other_name = tmp_path / "out.db", tmp_path / "other-name.db"
    path.write_bytes(b"what was there before")
    other_name.hardlink_to(path)
    db.head.save(path)
    assert path.read_bytes() == db.head.to_bytes()
    # Another file has the name now, and the old one was not written to.
    assert other_name.read_bytes() == b"what was there before"

    # A log that SQLite would apply to the new file.
    path.write_bytes(b"what was there before")
    log = tmp_path / "out.db-wal"
    log.write_bytes(b"\x37\x7f\x06\x82")
    with pytest.raises(OSError, match="out.db-wal"):
        db.head.save(path)
    assert path.read_bytes() == b"what was there before"
    assert log.read_bytes() == b"\x37\x7f\x06\x82"
    assert sorted(p.name for p in tmp_path.iterdir()) == ["other-name.db", "out.db", "out.db-wal"]


@pytest.mark.skipif(os.name == "nt", reason="making a link takes a right on Windows")
def test_save_does_not_write_through_a_link(db, tmp_path):
    target, link = tmp_path / "target", tmp_path / "link"
    target.write_bytes(b"what was there before")
    link.symlink_to(target)
    with pytest.raises(OSError, match="is a link"):
        db.head.save(link)
    assert link.is_symlink()
    assert target.read_bytes() == b"what was there before"


def test_stats_say_what_the_pool_did():
    db = forklite.loads(image())
    before = db.stats()
    assert set(before) == {
        "live_pages",
        "live_nodes",
        "live_forks",
        "promotions",
        "pooled_connections",
        "pool_opened",
        "pool_reused",
        "pool_discarded",
        "quota_peak_pages",
        "quota_written_pages",
        "quota_refused",
    }
    assert all(isinstance(value, int) for value in before.values())
    head = db.head
    for _ in range(5):
        head.query("SELECT count(*) FROM users")
    child = head.execute("DELETE FROM users")
    db.promote(child)
    after = db.stats()
    # One connection serves every call after the first.
    assert after["pool_opened"] - before["pool_opened"] == 1
    assert after["pool_reused"] - before["pool_reused"] == 5
    assert after["pooled_connections"] == 1
    assert after["promotions"] - before["promotions"] == 1
    # Without a pool every call opens a connection.
    unpooled = forklite.loads(image(), pool_size=0)
    unpooled.head.query("SELECT 1")
    unpooled.head.query("SELECT 1")
    assert unpooled.stats()["pool_opened"] == 2 and unpooled.stats()["pool_reused"] == 0


def test_the_head_is_the_same_database_every_time(db):
    one, two = db.head, db.head
    assert one.query("SELECT name FROM users WHERE id = 3") == [("Edsger",)]
    assert two.query("SELECT name FROM users WHERE id = 3") == [("Edsger",)]


def test_a_database_loads_from_a_file_and_from_bytes(tmp_path):
    path = tmp_path / "app.db"
    path.write_bytes(image())
    rows = [(1, "Ada", 36), (2, "Grace", 45), (3, "Edsger", None)]
    for db in (forklite.load(path), forklite.load(str(path)), forklite.loads(path.read_bytes())):
        assert db.head.query("SELECT * FROM users ORDER BY id") == rows
    # The file is read once and not kept open or written.
    before = path.read_bytes()
    forklite.load(path).head.query("DELETE FROM users")
    assert path.read_bytes() == before


def test_what_cannot_be_loaded_says_why(tmp_path):
    with pytest.raises(forklite.InvalidImageError):
        forklite.loads(b"not a database")
    with pytest.raises(forklite.InvalidImageError):
        forklite.loads(image()[:-1])
    with pytest.raises(FileNotFoundError):
        forklite.load(tmp_path / "missing.db")
    with pytest.raises(TypeError):
        forklite.loads("text")


def test_parameters_must_fit_the_statement(db):
    head = db.head
    with pytest.raises(ValueError, match="takes 1 parameters and 2 were given"):
        head.query("SELECT ?", (1, 2))
    with pytest.raises(ValueError, match="takes 1 parameters and 0 were given"):
        head.query("SELECT ?")
    with pytest.raises(ValueError, match="no value was given for parameter :b"):
        head.query("SELECT :a, :b", {"a": 1})
    with pytest.raises(ValueError, match="has no name"):
        head.query("SELECT ?", {"a": 1})
    with pytest.raises(TypeError, match="not a string"):
        head.query("SELECT ?", "a")
    # A value the statement does not name is not an error, as in `sqlite3`.
    assert head.query("SELECT :a", {"a": 1, "b": 2}) == [(1,)]
    # Named placeholders take a sequence too, in the order they appear.
    assert head.query("SELECT :a, :b", (1, 2)) == [(1, 2)]


def test_one_call_runs_one_statement(db):
    head = db.head
    with pytest.raises(forklite.SqliteError):
        head.query("SELECT 1; SELECT 2")
    with pytest.raises(forklite.SqliteError):
        head.query("")
    with pytest.raises(forklite.SqliteError):
        head.query("-- nothing")
    assert head.query("SELECT 1; -- and a comment") == [(1,)]


# SQLite reads SQL up to the first NUL. What is before it here is a statement
# that deletes every user, or nothing at all, and what is after it never ran.
CUT_SHORT = [
    "DELETE FROM users\0 WHERE id = 1",
    "DELETE FROM users;\0 DELETE FROM users",
    "DELETE FROM users\0",
    "\0DELETE FROM users",
    "DELETE FROM users WHERE name <> 'a\0b'",
    "DELETE FROM users -- every one of them\0",
    "DELETE FROM users WHERE name <> 'é\0'",
]


def pool(db):
    return {name: count for name, count in db.stats().items() if name.startswith("pool")}


def test_sql_with_a_nul_in_it_is_refused_whole_as_in_the_standard_module(db):
    base = db.head
    count = "SELECT count(*) FROM users"
    stock = sqlite3.connect(":memory:", isolation_level=None)
    stock.executescript(SCHEMA)
    with base.begin() as tx, base.fork() as fork:
        before = pool(db)
        for sql in CUT_SHORT:
            for name, thing in (("Snapshot", base), ("Transaction", tx), ("Fork", fork)):
                for call in (
                    lambda: thing.query(sql),
                    lambda: thing.query_dicts(sql),
                    lambda: thing.execute(sql),
                    lambda: thing.executemany(sql, [(), ()]),
                    lambda: thing.executescript(sql),
                    lambda: thing.query(sql=sql, params=()),
                ):
                    at = sql.index("\0")
                    with pytest.raises(ValueError, match=f"NUL character, at index {at};"):
                        call()
                    # Nothing ran: the transaction and the fork are as they were.
                    assert tx.query(count) == fork.query(count) == [(3,)], (name, sql)
            for call in (
                lambda: stock.execute(sql),
                lambda: stock.executemany(sql, [(), ()]),
                lambda: stock.executescript(sql),
            ):
                # `ValueError` from `executescript`, and from the rest before Python 3.12.
                with pytest.raises((sqlite3.ProgrammingError, ValueError), match="null character"):
                    call()
        # The text is refused before a connection is taken for it.
        assert pool(db) == before
        # The transaction is still open, the fork is not closed, and both go on.
        assert tx.is_open and not fork.closed
        assert tx.execute("DELETE FROM users WHERE id = 3") == 1
        assert fork.execute("DELETE FROM users WHERE id > 1") == 2
        assert fork.snapshot().query(count) == [(1,)]
    assert tx.snapshot.query(count) == [(2,)]
    assert base.query(count) == stock.execute(count).fetchall() == [(3,)]
    stock.close()
    # One that has ended is not asked: the text is refused first.
    with pytest.raises(ValueError, match="NUL character"):
        tx.query("SELECT 1\0")
    with pytest.raises(forklite.ClosedError):
        tx.query("SELECT 1")


def test_errors_share_a_base_class(db):
    assert issubclass(forklite.SqliteError, forklite.Error)
    assert issubclass(forklite.InvalidImageError, forklite.Error)
    assert issubclass(forklite.Error, Exception)
    with pytest.raises(forklite.SqliteError, match="no such table: missing"):
        db.head.query("SELECT * FROM missing")
    with pytest.raises(forklite.SqliteError, match="syntax error"):
        db.head.query("SELEKT 1")
    # The snapshot is as usable after an error as before it.
    assert db.head.query("SELECT count(*) FROM users") == [(3,)]


def test_objects_say_what_they_are(db):
    assert repr(db).startswith("<forklite.Database, ")
    assert repr(db.head).startswith("<forklite.Snapshot, ")
    assert forklite.Database.__module__ == "forklite"
    assert forklite.Snapshot.__module__ == "forklite"
    with pytest.raises(TypeError):
        forklite.Snapshot()
    with pytest.raises(TypeError):
        forklite.Database(1)
