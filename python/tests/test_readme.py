"""Each example of the README runs, and does what the text beside it says.

An example is found by the marker on the line above it, a comment that is not
shown: `<!-- example: its-name -->`. It is an error for a block to have none,
for two to have the same, and for one to be run by no test here.
"""

import ast
import hashlib
import inspect
import re
import sqlite3
import subprocess
import sys
import threading
from pathlib import Path

import pytest

import forklite
import forklite.catalog
import forklite.env
import forklite.testing

README = Path(__file__).resolve().parent.parent / "README.md"


# The markers the tests of this run asked for.
ASKED = set()


def examples():
    """The code of every example, by its marker. Every block is one but those
    of shell commands."""
    text = README.read_text(encoding="utf-8")
    found = {}
    fenced = r"(?:^<!-- example: (\S+) -->\n)?^ *```([^\n]*)\n(.*?)^ *```$"
    for marker, language, code in re.findall(fenced, text, re.DOTALL | re.MULTILINE):
        if language != "sh":
            assert marker, f"an example has no marker on the line above it:\n{code}"
            assert marker not in found, f"two examples have the marker {marker}"
            found[marker] = code
    # And no marker is left over, of a block that is gone.
    assert sorted(re.findall(r"<!-- example: *(.*?) *-->", text)) == sorted(found)
    return found


def example(marker):
    ASKED.add(marker)
    found = examples()
    assert marker in found, f"the README has no example with the marker {marker}"
    return found[marker]


def ran(marker, tmp_path, monkeypatch, **names):
    """The names an example of the README leaves, run where `app.db` is and
    with `names` to begin with."""
    code = example(marker)
    stock = sqlite3.connect(tmp_path / "app.db")
    stock.executescript(
        "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);"
        "INSERT INTO users VALUES (1, 'Augusta'), (2, 'Grace'), (3, 'Edsger');"
    )
    stock.close()
    monkeypatch.chdir(tmp_path)
    errors = []

    def run():
        try:
            exec(code, names)
        except BaseException as error:
            errors.append(error)

    # On a thread that can be left: an example that runs calls on threads
    # and does not end has to fail here, and not to hold the run. The wait is
    # long, for a machine that is slow.
    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    thread.join(60)
    if errors:
        raise errors[0]
    assert not thread.is_alive(), "the example did not end"
    return names


def test_the_first_example_runs(tmp_path, monkeypatch):
    names = ran("first-look", tmp_path, monkeypatch)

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


def test_the_example_of_the_catalog_runs(tmp_path, monkeypatch):
    names = ran("catalog", tmp_path, monkeypatch)
    catalog, image, db = names["catalog"], names["image"], names["db"]
    # The second of the two is there, and nothing of the first.
    assert catalog.names() == ["shop"]
    assert len(list((tmp_path / "images").rglob("image.db"))) == 1
    assert Path(image.path).read_bytes() == names["smaller"].to_bytes()
    assert db.head.query("SELECT name FROM users") == [("Augusta",)]
    assert (db.policy, db.deadline, db.quota_pages) == ("dml", 5.0, None)
    with pytest.raises(FileExistsError):
        catalog.put("shop", names["base"])
    # As the text says to check the digest.
    data = open(image.path, "rb").read()
    assert hashlib.sha256(data).hexdigest() == image.sha256
    assert forklite.loads(data).head.to_bytes() == data
    text = README.read_text(encoding="utf-8")
    for cls in (forklite.catalog.Catalog, forklite.catalog.Image):
        assert f"`{cls.__name__}`" in text
        for member in vars(cls):
            if not member.startswith("_"):
                assert f"`{member}`" in text or f"`{member}(" in text, member


def test_the_example_of_the_changes_runs(tmp_path, monkeypatch):
    names = ran("changes", tmp_path, monkeypatch)
    changes, before = names["changes"], names["before"]
    # It says all that changed, and with one row more it fails.
    assert changes.no_other() == ()
    assert changes.diff.tables[0].deleted == ((2,),)
    after = names["tx"].snapshot
    more = forklite.testing.Changes(before, after.execute("INSERT INTO users VALUES (9, 'x')"))
    for call in (
        lambda: more.updated("users", {"id": 1}),
        lambda: more.deleted("users", {"id": 2}),
        lambda: more.schema_added("index", "by_name"),
    ):
        call()
    with pytest.raises(AssertionError, match="rowid=9"):
        more.no_other()

    # The queries the text gives for the rest.
    text = " ".join(README.read_text(encoding="utf-8").split())
    empty = "SELECT count(*) FROM users"
    index = "SELECT count(*) FROM sqlite_schema WHERE type = 'index' AND name = 'by_name'"
    keys, whole = "PRAGMA foreign_key_check", "PRAGMA integrity_check"
    assert all(f"`{sql}`" in text for sql in (empty, index, keys, whole, "PRAGMA user_version"))
    assert (before.query(empty), after.query(empty)) == ([(3,)], [(2,)])
    assert (before.query(index), after.query(index)) == ([(0,)], [(1,)])
    with after.fork() as fork:
        fork.executescript(
            "PRAGMA foreign_keys = OFF; CREATE TABLE posts(author REFERENCES users);"
            "INSERT INTO posts VALUES (1), (2);"
        )
        broken = fork.snapshot()
    assert after.query(keys) == [] and len(broken.query(keys)) == 1
    for policy in ("read_only", "dml", "dml_ddl"):
        held = forklite.loads(broken.to_bytes(), policy=policy).head
        assert len(held.query(keys)) == 1 and held.query("PRAGMA user_version") == [(0,)]
        with pytest.raises(forklite.SqliteError, match="not authorized"):
            held.query(whole)
        with held.fork() as fork:
            assert fork.query(whole) == [("ok",)]
    assert forklite.loads(broken.to_bytes(), policy="trusted").head.query(whole) == [("ok",)]


def test_the_section_on_the_changes_writes_each_call_as_it_is():
    text = README.read_text(encoding="utf-8")
    section = text.split("## Checking what changed")[1].split("\n## ")[0]
    for name in forklite.testing.__all__:
        assert f"`{name}`" in section or f"`{name}(" in section, name
    changes = forklite.testing.Changes
    assert f"`Changes{inspect.signature(changes)}`" in section
    for member, call in vars(changes).items():
        if callable(call) and not member.startswith("_"):
            of = str(inspect.signature(call)).replace("(self, ", "(").replace("(self)", "()")
            assert f"`{member}{of}`" in section, member
        elif not member.startswith("_"):
            assert f"`{member}`" in section, member


def test_the_example_of_the_episodes_runs(tmp_path, monkeypatch):
    names = ran("episodes", tmp_path, monkeypatch)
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
    # Two statements ran, and of the pages one row was deleted from and the
    # first, which every write changes, there is no more.
    counts = names["counts"]
    assert (counts["statements"], counts["refused"], counts["pages_changed"]) == (2, 0, 2)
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


@pytest.mark.parametrize("marker, said", [("deadline", (2.0, None)), ("quota", (None, 16_384))])
def test_the_example_of_an_option_runs(marker, said, tmp_path, monkeypatch):
    # One line, which goes on from the `import` of the first example.
    db = ran(marker, tmp_path, monkeypatch, forklite=forklite)["db"]
    assert (db.deadline, db.quota_pages) == said


# A statement that is stopped by `max_rows`, whatever that is.
ENDLESS = "WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT i FROM n"

# What another process says of the state it opened, after the example.
OPENED = f"""
import forklite

db = env.database
try:
    episode.sql("{ENDLESS}")
except forklite.LimitError as error:
    limit = str(error)
tables = [(t.name, t.deleted, [r.values for r in t.inserted], t.updated) for t in changes.tables]
episode.reset()
print((
    (db.policy, db.deadline, db.quota_pages, limit),
    notes,
    (changes.schema_removed, changes.schema_added, tables),
    episode.sql("SELECT body FROM notes"),
))
"""


def test_a_state_kept_in_a_file_is_opened_by_another_process(tmp_path, monkeypatch):
    opens = example("open-a-state")
    kept = tmp_path / "state.db"
    kept.write_bytes(b"what was there before")
    names = ran("keep-a-state", tmp_path, monkeypatch)
    first, episode = names["env"], names["episode"]
    # The file that was there is replaced, by the bytes of the checkpoint.
    assert kept.read_bytes() == episode.checkpoint().to_bytes()

    done = subprocess.run(
        [sys.executable, "-c", opens + OPENED],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert done.returncode == 0, done.stdout + done.stderr
    options, notes, changes, base = ast.literal_eval(done.stdout)
    # Every option of the first environment holds in the second.
    db = first.database
    assert options[:3] == (db.policy, db.deadline, db.quota_pages) == ("dml_ddl", 5.0, 1_024)
    with pytest.raises(forklite.LimitError) as limit:
        episode.sql(ENDLESS)
    assert options[3] == str(limit.value) and "rows" in options[3]
    # It has the row that was kept, and that is its base: the diff has the row
    # written after, and not the table that the first episode made.
    assert notes == base == [("kept",)]
    assert changes == ((), (), [("notes", (), [("new",)], ())])


def test_a_kept_state_that_another_tool_put_in_wal_mode_is_refused(tmp_path, monkeypatch):
    ran("keep-a-state", tmp_path, monkeypatch)
    for mode in ("wal", "delete"):
        stock = sqlite3.connect("state.db")
        assert stock.execute(f"PRAGMA journal_mode={mode}").fetchone() == (mode,)
        stock.close()
        if mode == "wal":
            with pytest.raises(forklite.InvalidImageError, match="WAL"):
                forklite.env.Environment.load("state.db")
    opened = forklite.env.Environment.load("state.db")
    assert opened.base.query("SELECT body FROM notes") == [("kept",)]


def test_the_example_of_the_failures_that_are_kept_runs(tmp_path, monkeypatch):
    names = ran("keep-failures", tmp_path, monkeypatch)
    fine, failed = names["outcomes"]
    assert (fine.ok, fine.kept, fine.keep_error) == (True, None, None)
    # Where the comment of the example says, and nothing else is there.
    assert "failures/item-000001/state.db" in example("keep-failures")
    path = tmp_path / "failures" / "item-000001" / "state.db"
    assert (failed.ok, failed.kept, failed.keep_error) == (False, str(path), None)
    assert [one for one in (tmp_path / "failures").rglob("*") if one.is_file()] == [path]
    keep = names["keep"]
    assert (keep.written, keep.left_out) == ((str(path),), 0)
    assert keep.bytes_written == path.stat().st_size
    # What the statement before the one that failed did is in the state.
    (users,) = names["changes"].tables
    assert [row.values for row in users.updated] == [(1, "Ada")]
    assert (users.deleted, users.inserted) == ((), ())


def test_a_kept_state_carries_no_option_no_base_and_no_checkpoint(tmp_path, monkeypatch):
    episode = ran("keep-a-state", tmp_path, monkeypatch)["episode"]
    env = forklite.env.Environment.load("state.db")
    db = env.database
    assert (db.policy, db.deadline, db.quota_pages) == ("dml", 30.0, 16_384)
    again = env.episode()
    assert again.diff().is_empty and not episode.diff().is_empty
    with pytest.raises(ValueError, match="another database"):
        again.rewind(episode.checkpoint())


def test_the_example_of_a_restored_state_runs(tmp_path, monkeypatch):
    first = ran("keep-a-state", tmp_path, monkeypatch)["episode"]
    names = {}
    exec(example("restore-a-state"), names)
    env, episode, changes = names["env"], names["episode"], names["changes"]
    assert names["notes"] == [("kept",)]
    # What the first episode had changed is in the answer.
    assert [row.name for row in changes.schema_added] == ["notes"]
    (notes,) = changes.tables
    assert (notes.name, [row.values for row in notes.inserted]) == ("notes", [("kept",)])
    # It is back at the old base, and that is the base of the environment.
    assert env is episode.environment and env.base.same_as(episode.checkpoint())
    assert env.base.to_bytes() == first.environment.base.to_bytes()
    db = env.database
    assert (db.policy, db.deadline, db.quota_pages) == ("dml_ddl", 5.0, 1_024)
    with pytest.raises(forklite.LimitError):
        episode.sql(
            "WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 1001) SELECT i FROM n"
        )


def test_the_schema_of_a_file_is_held_to_the_policy_given_at_load(tmp_path):
    path = tmp_path / "foreign.db"
    stock = sqlite3.connect(path)
    stock.executescript(
        "CREATE TABLE t(v);"
        "CREATE VIEW counted AS SELECT total_changes() AS n;"
        "CREATE TRIGGER counts AFTER INSERT ON t BEGIN SELECT total_changes(); END;"
    )
    stock.close()
    view, trigger = "SELECT n FROM counted", "INSERT INTO t VALUES (1)"
    episode = forklite.env.Environment.load(path).episode()
    assert episode.sql("SELECT v FROM t") == []
    for statement in (view, trigger):
        with pytest.raises(forklite.SqliteError, match="not authorized"):
            episode.sql(statement)
    # It is the policy that refuses them, and not the file.
    trusted = forklite.load(path, policy="trusted").head
    assert trusted.query(view) == [(0,)]
    assert trusted.execute(trigger).query("SELECT v FROM t") == [(1,)]


def test_every_example_is_run():
    # By the tests above, so this one says something in a run of the whole file.
    assert ASKED == set(examples()), "holds in a run of the whole file, and of no part of it"


def test_the_readme_names_every_class_and_function():
    text = README.read_text(encoding="utf-8")
    for name in forklite.__all__:
        if not name.startswith("_"):
            assert f"`{name}`" in text or f"forklite.{name}" in text, name
    for name in forklite.env.__all__:
        assert f"`{name}`" in text, name
    # And every member of the classes of `forklite.env`.
    env = forklite.env
    for cls in (env.Environment, env.Episode, env.Keep, env.Outcome):
        for member in vars(cls):
            if not member.startswith("_"):
                forms = (f"`{member}`", f"`{member}(", f".{member}`", f".{member}(")
                assert any(form in text for form in forms), f"{cls.__name__}.{member}"
