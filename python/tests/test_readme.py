"""The example of the README runs, and does what the text beside it says."""

import re
import sqlite3
import threading
from pathlib import Path

import forklite
import forklite.env

README = Path(__file__).resolve().parent.parent / "README.md"


def ran(number, tmp_path, monkeypatch):
    """The names an example of the README leaves, run where `app.db` is."""
    blocks = re.findall(r"```python\n(.*?)```", README.read_text(encoding="utf-8"), re.DOTALL)
    assert len(blocks) == 2
    stock = sqlite3.connect(tmp_path / "app.db")
    stock.executescript(
        "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);"
        "INSERT INTO users VALUES (1, 'Augusta'), (2, 'Grace'), (3, 'Edsger');"
    )
    stock.close()
    monkeypatch.chdir(tmp_path)
    names, errors = {}, []

    def run():
        try:
            exec(blocks[number], names)
        except BaseException as error:
            errors.append(error)

    # On a thread that can be left: an example that runs calls on threads
    # and does not end has to fail here, and not to hold the run.
    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    thread.join(20)
    if errors:
        raise errors[0]
    assert not thread.is_alive(), "the example did not end"
    return names


def test_the_first_example_runs(tmp_path, monkeypatch):
    names = ran(0, tmp_path, monkeypatch)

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


def test_the_example_of_the_episodes_runs(tmp_path, monkeypatch):
    names = ran(1, tmp_path, monkeypatch)
    env, episode = names["env"], names["episode"]
    assert names["names"] == [("Augusta",)]
    # The checkpoint was taken before the row went, and the diff after.
    all_three = [("Augusta",), ("Grace",), ("Edsger",)]
    names_of = "SELECT name FROM users ORDER BY id"
    assert names["before"].query(names_of) == all_three
    changes = names["changes"]
    assert (changes.schema_removed, changes.schema_added) == ((), ())
    (users,) = changes.tables
    assert (users.name, users.deleted, users.inserted, users.updated) == ("users", ((2,),), (), ())
    # The branch is where the episode was when it was made, on the same base.
    other = names["other"]
    assert other is not episode and other.environment is env
    assert other.sql(names_of) == [("Augusta",), ("Edsger",)]
    # The episode is back at the base, and the base is as it was.
    assert episode.checkpoint().same_as(env.base) and episode.diff().is_empty
    assert env.base.query(names_of) == all_three
    # Four episodes each saw their own change and nothing of the others.
    assert names["results"] == [[("AUGUSTA",), ("GRACE",), ("EDSGER",)]] * 4
    # Of three statements the second failed, and it alone.
    assert [outcome.ok for outcome in names["outcomes"]] == [True, False, True]
    assert names["answers"] == [[(3,)], []]
    (failure,) = names["failures"]
    assert "no such table: missing" in failure
    # What the text beside the example says the database was opened with.
    db = env.database
    assert (db.policy, db.deadline, db.quota_pages) == ("dml", 30.0, 16_384)


def test_the_readme_names_every_class_and_function():
    text = README.read_text(encoding="utf-8")
    for name in forklite.__all__:
        if not name.startswith("_"):
            assert f"`{name}`" in text or f"forklite.{name}" in text, name
    for name in forklite.env.__all__:
        assert f"`{name}`" in text, name
    # And every member of the classes of `forklite.env`.
    for cls in (forklite.env.Environment, forklite.env.Episode, forklite.env.Outcome):
        for member in vars(cls):
            if not member.startswith("_"):
                forms = (f"`{member}`", f"`{member}(", f".{member}`", f".{member}(")
                assert any(form in text for form in forms), f"{cls.__name__}.{member}"
