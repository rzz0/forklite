"""What the classes and functions of the package do."""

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
