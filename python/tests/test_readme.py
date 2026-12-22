"""The example of the README runs, and does what the text beside it says."""

import re
import sqlite3
from pathlib import Path

import forklite

README = Path(__file__).resolve().parent.parent / "README.md"


def test_the_first_example_runs(tmp_path, monkeypatch):
    blocks = re.findall(r"```python\n(.*?)```", README.read_text(encoding="utf-8"), re.DOTALL)
    assert len(blocks) == 1
    stock = sqlite3.connect(tmp_path / "app.db")
    stock.executescript(
        "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);"
        "INSERT INTO users VALUES (1, 'Augusta'), (2, 'Grace'), (3, 'Edsger');"
    )
    stock.close()
    monkeypatch.chdir(tmp_path)
    names = {}
    exec(blocks[0], names)

    names_of = "SELECT name FROM users ORDER BY id"
    assert names["rows"] == [("Augusta",)]
    assert names["left"] == [(2,)]
    # Three versions of the database, and the head is the one promoted.
    assert names["base"].query(names_of) == [("Augusta",), ("Grace",), ("Edsger",)]
    assert names["child"].query(names_of) == [("Ada",), ("Grace",), ("Edsger",)]
    assert names["other"].query(names_of) == [("Augusta",), ("Edsger",)]
    assert names["db"].head.same_as(names["child"])
    # One row of one table differs, and nothing of the schema.
    changes = names["changes"]
    assert (changes.schema_removed, changes.schema_added, changes.is_empty) == ((), (), False)
    (users,) = changes.tables
    assert (users.name, users.key, users.columns) == ("users", ("rowid",), ("id", "name"))
    assert (users.deleted, users.inserted) == ((), ())
    assert [(row.key, row.values) for row in users.updated] == [((1,), (1, "Ada"))]


def test_the_readme_names_every_class_and_function():
    text = README.read_text(encoding="utf-8")
    for name in forklite.__all__:
        if not name.startswith("_"):
            assert f"`{name}`" in text or f"forklite.{name}" in text, name
