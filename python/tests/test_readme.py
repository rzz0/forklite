"""Each example of the README runs, and does what the text beside it says.

An example is found by the marker on the line above it, a comment that is not
shown: `<!-- example: its-name -->`. It is an error for a block to have none,
for two to have the same, and for one to be run by no test here.
"""

import ast
import gc
import hashlib
import inspect
import json
import re
import sqlite3
import subprocess
import sys
import threading
from contextlib import closing
from pathlib import Path

import pytest
from hypothesis import settings
from hypothesis import strategies as st
from hypothesis.stateful import RuleBasedStateMachine, rule, run_state_machine_as_test

import forklite
import forklite.catalog
import forklite.env
import forklite.stdlib
import forklite.testing

README = Path(__file__).resolve().parent.parent / "README.md"


# The markers the tests of this run asked for.
ASKED = set()

# For the test that runs the fixtures of the README.
pytest_plugins = "pytester"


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


# What `app.db` holds, the file that the examples open.
APP = (
    "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);"
    "INSERT INTO users VALUES (1, 'Augusta'), (2, 'Grace'), (3, 'Edsger');"
)


def ran(marker, tmp_path, monkeypatch, **names):
    """The names an example of the README leaves, run where `app.db` is and
    with `names` to begin with."""
    code = example(marker)
    stock = sqlite3.connect(tmp_path / "app.db")
    stock.executescript(APP)
    stock.close()
    monkeypatch.chdir(tmp_path)
    run_to_its_end(code, names)
    return names


def run_to_its_end(code, names):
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


@pytest.fixture
def swept():
    """For a test that reads the counts of `stats()`, which are of the process:
    what the tests before it left is gone, and does not go in the middle.

    After a test that failed Python has its traceback, with all that its frames
    hold, until pytest calls the next test, which is after this."""
    sys.last_exc = sys.last_value = sys.last_traceback = None
    gc.collect()


def dump(snapshot):
    """All that stock SQLite finds in the bytes of a snapshot, as SQL."""
    with closing(sqlite3.connect(":memory:")) as conn:
        conn.deserialize(snapshot.to_bytes())
        return list(conn.iterdump())


def test_the_first_example_runs_with_no_file_there(tmp_path, monkeypatch):
    # Without `ran`, which makes one: whoever pastes the example has none.
    names = {}
    monkeypatch.chdir(tmp_path)
    run_to_its_end(example("first-look"), names)
    assert list(tmp_path.iterdir()) == []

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
    # The file the other examples open is the one the text says how to write.
    save = 'base.save("app.db")'
    assert f"`{save}` writes it" in README.read_text(encoding="utf-8")
    exec(save, names)
    with closing(sqlite3.connect(":memory:")) as stock:
        stock.executescript(APP)
        assert dump(forklite.load("app.db").head) == list(stock.iterdump())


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



# Migrations that are wrong in one way each, and the check of the README that
# rejects each. Each is made from the one that passes.
def wrong_migrations(up):
    after = up.replace("COMMIT;", "{}; COMMIT;")
    index = "CREATE INDEX order_item_order ON order_item(order_id);"
    key = "order_id INTEGER NOT NULL REFERENCES orders(id)"
    price = "price_cents INTEGER NOT NULL CHECK (price_cents >= 0)"
    cents = "CAST(round(price * 100) AS INTEGER)"
    ignore = "PRAGMA ignore_check_constraints = ON; UPDATE order_item SET price_cents = -1"
    cases = {
        "keeps the old column": ("columns", after.format("ALTER TABLE order_item ADD price REAL")),
        "drops the primary key": ("columns", up.replace("id INTEGER PRIMARY KEY", "id INTEGER")),
        "lets the price be missing": ("columns", up.replace(price, "price_cents INTEGER")),
        "gives a default": ("columns", up.replace(price, price + " DEFAULT 0")),
        "drops the foreign key": ("foreign keys", up.replace(key, "order_id INTEGER NOT NULL")),
        "loses the index": ("indexes", up.replace(index, "")),
        "loses an order": ("orphans", after.format("DELETE FROM orders WHERE id = 2")),
        "stores a negative price": ("integrity", after.format(ignore)),
        "loses an item": ("rows", after.format("DELETE FROM order_item WHERE id = 3")),
        "moves an item": ("rows", after.format("UPDATE order_item SET order_id = 2")),
        "stores a fraction": (
            "types",
            after.format("UPDATE order_item SET price_cents = price_cents + 0.25 WHERE id = 1"),
        ),
        "cuts the fraction": ("amounts", up.replace(cents, "CAST(price * 100 AS INTEGER)")),
        "forgets the check": ("negative price", up.replace(" CHECK (price_cents >= 0)", "")),
        "changes another table": (
            "other tables",
            after.format("UPDATE orders SET placed_on = '2026-03-01' WHERE id = 1"),
        ),
        "makes a view": ("other schema", after.format("CREATE VIEW v AS SELECT 1")),
        "refuses a sound row": (
            "a sound row",
            up.replace("price_cents >= 0", "price_cents >= 0 AND price_cents <> 500"),
        ),
        "takes a row of no order": (
            "no order",
            after.format(
                "CREATE TRIGGER t BEFORE INSERT ON order_item WHEN new.order_id = 9"
                " BEGIN SELECT RAISE(IGNORE); END"
            ),
        ),
        "drops a row with no price": (
            "no price",
            up.replace(price, price.replace("NOT NULL", "NOT NULL ON CONFLICT IGNORE")),
        ),
    }
    for name, (_, script) in cases.items():
        assert script.replace("{}; ", "") != up, f"{name} is the migration that passes"
    return cases


def wrong_ways_down(down):
    after = down.replace("COMMIT;", "{}; COMMIT;")
    index = "CREATE INDEX order_item_order ON order_item(order_id);"
    ignore = "PRAGMA ignore_check_constraints = ON; UPDATE order_item SET price = -1"
    cases = {
        "loses the index": ("structure", down.replace(index, "")),
        "loses an order": ("orphans", after.format("DELETE FROM orders WHERE id = 2")),
        "stores a negative price": ("integrity", after.format(ignore)),
        "loses an item": ("rows", after.format("DELETE FROM order_item WHERE id = 3")),
        "keeps the cents": ("prices", down.replace("price_cents / 100.0", "price_cents")),
        "forgets the check": ("negative price", down.replace(" CHECK (price >= 0)", "")),
        "changes another table": (
            "other tables",
            after.format("UPDATE orders SET placed_on = '2026-03-01' WHERE id = 1"),
        ),
        "makes a view": ("other schema", after.format("CREATE VIEW v AS SELECT 1")),
    }
    for name, (_, script) in cases.items():
        assert script.replace("{}; ", "") != down, f"{name} is the way down that passes"
    return cases


def test_the_example_of_a_migration_runs(tmp_path, monkeypatch):
    names = ran("migration", tmp_path, monkeypatch)
    assert names["verdicts"] == {"round": "passed", "cut": "rejected: amounts"}
    base, check, migrate, up = (names[name] for name in ("base", "check", "migrate", "UP"))
    before = dump(base)
    for name, (rejected_by, script) in wrong_migrations(up).items():
        with pytest.raises(AssertionError) as failed:
            check(base, migrate(base, script))
        assert str(failed.value).partition("\n")[0] == rejected_by, name

    # The same for the way down, from where the way up ended.
    check_down, after_up = names["check_down"], migrate(base, up)
    for name, (rejected_by, script) in wrong_ways_down(names["DOWN"]).items():
        with pytest.raises(AssertionError) as failed:
            check_down(base, migrate(after_up, script))
        assert str(failed.value).partition("\n")[0] == rejected_by, name

    # Statistics of ANALYZE that go with the old table are no change of the data.
    with base.fork() as fork:
        fork.execute("ANALYZE")
        counted = fork.snapshot()
    check(counted, migrate(counted, up))

    # A table it made again loses its triggers, unless the script makes them again.
    watched = base.execute(
        "CREATE TRIGGER counted AFTER INSERT ON order_item BEGIN SELECT 1; END"
    )
    with pytest.raises(AssertionError, match="other schema"):
        check(watched, migrate(watched, up))

    # A script that does not run to its end gives no state.
    with pytest.raises(forklite.SqliteError, match="no such table"):
        migrate(base, "DELETE FROM order_item; DELETE FROM missing;")
    with pytest.raises(forklite.TransactionOpenError):
        migrate(base, "BEGIN; DELETE FROM order_item;")
    assert dump(base) == before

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


def test_the_example_of_the_first_rows_runs(tmp_path, monkeypatch):
    names = ran("first-rows", tmp_path, monkeypatch)
    written = re.findall(r"^preview\.(\w+) +# (.*)$", example("first-rows"), re.MULTILINE)
    assert [name for name, _ in written] == ["columns", "rows", "finished"]
    for name, value in written:
        assert getattr(names["preview"], name) == ast.literal_eval(value), name
    # The defaults the text gives.
    given = str(inspect.signature(forklite.Snapshot.query_preview))
    assert given == "(self, /, sql, params=None, *, max_rows=100, max_bytes=1048576)"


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


def test_the_record_example_gives_what_is_written_under_it(tmp_path, monkeypatch):
    names = ran("record", tmp_path, monkeypatch)
    written = re.findall(r"^(\w+) = \[.*\n# (\[.*\])$", example("record"), re.MULTILINE)
    assert [name for name, _ in written] == ["moves", "states"]
    for name, value in written:
        assert names[name] == ast.literal_eval(value), name
    event = names["record"].events[2]
    assert event.has_params and event.ended == "done" and "Ada" not in repr(event)

    # The example that goes on from it, and the drawing that is shown.
    record = names["record"]
    exec(example("record-as-files"), names)
    kept = {end: (tmp_path / f"episode.{end}").read_text() for end in ("json", "mmd", "dot")}
    assert json.loads(kept["json"]) == record.to_dict() and "Ada" not in kept["json"]
    assert kept["mmd"].split("\n") == example("record-in-mermaid").split("\n")
    assert kept["dot"] == record.to_dot()
    text = README.read_text(encoding="utf-8")
    for method in ("to_dict", "to_mermaid", "to_dot"):
        assert f"**`{method}{inspect.signature(getattr(record, method))}`**" in text, method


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


def test_code_with_its_own_connection_is_compared_with_the_state_it_began_at(tmp_path, monkeypatch):
    names = ran("own-connection-by-file", tmp_path, monkeypatch)
    base = names["base"]

    def changed():
        """What the one table that differs has, and that nothing else does."""
        changes = names["changes"]
        assert (changes.schema_removed, changes.schema_added) == ((), ())
        (users,) = changes.tables
        assert users.name == "users"
        rows = [[(row.key, row.values) for row in rows] for rows in (users.inserted, users.updated)]
        return users.deleted, *rows

    assert changed() == ((), [], [((1,), (1, "Ada"))])
    # The second goes on from the first, and starts at the same state.
    exec(example("own-connection-in-memory"), names)
    assert changed() == (((2,),), [], [])
    (bundled,) = base.query("SELECT sqlite_version()")
    assert names["versions"] == (sqlite3.sqlite_version, *bundled)

    # In WAL mode the file is refused while the code has it open and after.
    leave = example("leave-wal-mode")
    idle = sqlite3.connect("test.db")
    writer = sqlite3.connect("test.db")
    assert writer.execute("PRAGMA journal_mode=WAL").fetchall() == [("wal",)]
    with writer:
        writer.execute("UPDATE users SET name = 'Barbara' WHERE id = 3")
    with pytest.raises(forklite.InvalidImageError, match="WAL mode"):
        forklite.load("test.db")
    with monkeypatch.context() as patched:
        # Not to wait the five seconds of the default.
        connect = sqlite3.connect
        patched.setattr(sqlite3, "connect", lambda path: connect(path, timeout=0))
        assert said(
            "This raises `database is locked` while a connection that has run a statement"
            " on it is open"
        )
        with pytest.raises(sqlite3.OperationalError, match="database is locked"):
            exec(leave, names)
    writer.close()
    with pytest.raises(forklite.InvalidImageError, match="WAL mode"):
        forklite.load("test.db")
    # A connection that has run nothing is not in the way.
    exec(leave, names)
    idle.close()
    names["changes"] = base.diff(forklite.load("test.db").head)
    assert changed() == ((), [], [((1,), (1, "Ada")), ((3,), (3, "Barbara"))])


NO_EXTENSIONS = not hasattr(sqlite3.Connection, "enable_load_extension")


def test_a_connection_of_the_standard_module_on_a_branch(tmp_path, monkeypatch):
    marker = "stdlib"
    if NO_EXTENSIONS:
        example(marker)
        pytest.skip("the module sqlite3 of this Python loads no extension")
    names = ran(marker, tmp_path, monkeypatch)
    (users,) = names["changes"].tables
    assert [(row.key, row.values) for row in users.updated] == [((1,), (1, "Ada"))]
    assert (users.deleted, users.inserted) == ((), ())
    assert names["base"].query("SELECT name FROM users WHERE id = 1") == [("Augusta",)]


def test_sqlalchemy_on_a_branch(tmp_path, monkeypatch):
    # SQLAlchemy is not among the tools the tests are run with, so this one
    # runs where somebody has it. python/experiments/sqlalchemy has the rest.
    code = example("stdlib-sqlalchemy")
    pytest.importorskip("sqlalchemy")
    names = ran("stdlib", tmp_path, monkeypatch)
    run_to_its_end(code, names)
    (users,) = names["changes"].tables
    assert (users.deleted, users.inserted, users.updated) == (((2,),), (), ())


def test_the_section_on_the_standard_module_names_every_member():
    text = README.read_text(encoding="utf-8")
    section = text.split("## Python's own `sqlite3` on a branch")[1].split("\n## ")[0]
    cls = forklite.stdlib.StdlibFork
    assert forklite.stdlib.__all__ == [cls.__name__]
    assert f"`{cls.__name__}{inspect.signature(cls)}`" in section
    for member in vars(cls):
        if not member.startswith("_"):
            assert f"`{member}(" in section, member


def test_a_fork_for_each_test(tmp_path, monkeypatch):
    names = ran("a-fork-for-each-test", tmp_path, monkeypatch)
    base = names["base"]
    before = dump(base)
    names["test_rename"]()
    names["test_rename"]()
    assert dump(base) == before


def test_a_fork_from_a_fixture(pytester, monkeypatch, swept):
    made = []
    load = forklite.env.Environment.load

    def loaded(path):
        made.append(load(path))
        return made[-1]

    monkeypatch.setattr(forklite.env.Environment, "load", loaded)
    with closing(sqlite3.connect(pytester.path / "app.db")) as stock:
        stock.executescript(
            "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);"
            "INSERT INTO users VALUES (1, 'Augusta');"
        )
    pytester.makeconftest(example("a-fork-from-a-fixture"))
    pytester.makepyfile(
        """
        import pytest

        NAMES = "SELECT name FROM users"

        @pytest.mark.parametrize("name", ["Ada", "Grace"])
        @pytest.mark.parametrize("on", ["db", "episode"])
        def test_writes_the_row_the_others_write(name, on, request):
            held = request.getfixturevalue(on)
            query, write = (held.query, held.execute) if on == "db" else (held.sql, held.sql)
            assert query(NAMES) == [("Augusta",)]
            write("UPDATE users SET name = ?", (name,))
            assert query(NAMES) == [(name,)]

        def test_fails(db):
            db.executescript("BEGIN; DELETE FROM users;")
            assert not db.query(NAMES) and False

        def test_is_interrupted(db, env):
            assert env.database.stats()["live_forks"] == 1
            db.execute("DELETE FROM users")
            raise KeyboardInterrupt

        def test_is_not_reached(db):
            pass
        """
    )
    result = pytester.runpytest_inprocess("-p", "no:cacheprovider", no_reraise_ctrlc=True)
    result.assert_outcomes(passed=4, failed=1)
    assert result.ret == pytest.ExitCode.INTERRUPTED
    # One base for them all, as it was, and no fork is left of any test.
    (env,) = made
    assert env.database.stats()["live_forks"] == 0
    assert env.base.query("SELECT name FROM users") == [("Augusta",)]


def test_the_databases_of_the_tests_that_failed(pytester, swept):
    with closing(sqlite3.connect(pytester.path / "app.db")) as stock:
        stock.executescript(
            "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);"
            "INSERT INTO users VALUES (1, 'Augusta');"
        )
    pytester.makeconftest(example("a-pytest-plugin"))
    pytester.makepyfile(
        example("a-test-of-the-plugin")
        + "\ndef test_fails(forklite_fork):\n    test_rename(forklite_fork)\n    assert False\n"
    )
    result = pytester.runpytest_inprocess("-p", "no:cacheprovider", "--forklite-keep=kept")
    result.assert_outcomes(passed=1, failed=1)
    (directory,) = (pytester.path / "kept").iterdir()
    names = [
        forklite.load(directory / file).head.query("SELECT name FROM users")
        for file in ("before.db", "after.db")
    ]
    assert names == [[("Augusta",)], [("Ada",)]]


# What another process says of the failure it opened, after the example.
OPENED_AGAIN = """
def said(changes):
    assert not (changes.schema_removed or changes.schema_added)
    return [(t.name, t.deleted, [r.values for r in t.inserted], [r.values for r in t.updated])
            for t in changes.tables]

restored = Environment.restore(f"{kept}/after.db", f"{kept}/before.db")
print((said(changes), said(tried), said(other), said(restored.diff()), env.database.policy))
"""


def test_a_kept_failure_is_opened_again_by_another_process(pytester, swept):
    # The database is what makes the test of the README fail. The number in the
    # log is another one if a change does not start from where the test began,
    # and the text beside it is another one in each run.
    with closing(sqlite3.connect(pytester.path / "app.db")) as stock:
        stock.executescript(
            "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);"
            "CREATE TABLE posts(author REFERENCES users);"
            "CREATE TABLE log(line, run);"
            "CREATE TRIGGER shouts AFTER UPDATE ON users BEGIN"
            " UPDATE users SET name = upper(name) WHERE id = new.id;"
            " INSERT INTO log SELECT count(*), hex(randomblob(16)) FROM log; END;"
            "INSERT INTO users VALUES (1, 'Augusta'), (2, 'Edsger');"
        )
    pytester.makeconftest(example("a-pytest-plugin"))
    orphan = "INSERT INTO posts VALUES (9)"
    pytester.makepyfile(
        test_users=example("a-test-of-the-plugin")
        + f"""
def test_orphan(forklite_fork):
    forklite_fork.execute("PRAGMA foreign_keys = OFF")
    forklite_fork.execute({orphan!r})
    assert False
"""
    )
    result = pytester.runpytest_inprocess("-p", "no:cacheprovider", "--forklite-keep=kept")
    result.assert_outcomes(failed=2)
    kept = pytester.path / "kept"
    assert len(list(kept.iterdir())) == 2
    files = {path: path.read_bytes() for path in kept.rglob("*") if path.is_file()}
    assert len(files) == 6

    done = subprocess.run(
        [sys.executable, "-c", example("open-a-kept-failure") + OPENED_AGAIN],
        cwd=pytester.path,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert done.returncode == 0, done.stdout + done.stderr
    changes, tried, other, restored, policy = ast.literal_eval(done.stdout)
    # The row as the test left it. The same statement does the same from there.
    assert changes == restored
    runs = set()
    for found, name in (changes, "ADA"), (tried, "ADA"), (other, "GRACE"):
        ((_, _, ((line, run),), _), _) = found
        assert found == [("log", (), [(0, run)], []), ("users", (), [], [(1, name)])]
        assert line == 0
        runs.add(run)
    # Three runs of a statement: that of the test, on the fork and in the episode.
    assert len(runs) == 3
    assert policy == "dml"
    assert {path: path.read_bytes() for path in kept.rglob("*") if path.is_file()} == files

    # What the test set on its fork is not in the files.
    (directory,) = kept.glob("*orphan")
    database = forklite.load(directory / "after.db")
    assert (database.policy, database.deadline, database.quota_pages) == ("dml_ddl", None, None)
    assert database.head.query("SELECT author FROM posts") == [(9,)]
    with database.head.fork() as fork, pytest.raises(forklite.SqliteError, match="FOREIGN KEY"):
        fork.execute(orphan)


# In every process, in a file of its own: who made a database, and who loaded
# the file. Of two processes that append to one file at the same moment, Windows
# can lose the line of one.
WATCHES = """
import os
import forklite

worker = os.environ.get("PYTEST_XDIST_WORKER")

def watched(name):
    call = getattr(forklite, name)
    def watch(*args, **options):
        with open(f"calls-{worker}.txt", "a") as out:
            out.write(f"{name}\\n")
        return call(*args, **options)
    setattr(forklite, name, watch)

watched("Database")
watched("load")
"""


@pytest.mark.parametrize("workers", [0, 2])
def test_a_base_for_workers_is_made_once_and_before_them(workers, pytester, monkeypatch):
    monkeypatch.setenv("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")
    pytester.makeconftest(example("a-base-for-workers"))
    pytester.makepyfile(
        watches=WATCHES,
        test_it="""
        import pytest

        @pytest.mark.parametrize("number", range(4))
        def test_it(forklite_fork, number):
            assert forklite_fork.query("SELECT * FROM users") == [(1, "Augusta")]
            forklite_fork.execute("DELETE FROM users")
        """,
    )
    # Of a run that was cut short, and to be replaced.
    (pytester.path / "base.db").write_bytes(b"old")
    named = ["-p", "xdist", "-n", "2"] if workers else []
    result = pytester.run(
        sys.executable, "-m", "pytest", "-p", "no:cacheprovider", "-p", "watches", *named, timeout=90
    )
    result.assert_outcomes(passed=4)
    calls = {path.stem: path.read_text().split() for path in pytester.path.glob("calls-*.txt")}
    if workers:
        # That it was made before them is in what they read: not the old file.
        assert calls == {"calls-None": ["Database"], "calls-gw0": ["load"], "calls-gw1": ["load"]}
    else:
        assert calls == {"calls-None": ["Database", "load"]}


def dump_of(snapshot, path):
    """As `dump`, by a file: not every `sqlite3` has `deserialize`."""
    snapshot.save(path)
    with closing(sqlite3.connect(path)) as conn:
        return list(conn.iterdump())


class Made:
    """A plugin of pytest that keeps the snapshots the fixtures give, and what
    each has when it is made. With `by_name` the tests run in that order, and
    not in the one pytest gives them for their `params`."""

    def __init__(self, path):
        self.path, self.states, self.options, self.by_name = path, [], set(), False

    @pytest.hookimpl(trylast=True)
    def pytest_collection_modifyitems(self, items):
        if self.by_name:
            items.sort(key=lambda item: item.name)

    @pytest.hookimpl(wrapper=True)
    def pytest_fixture_setup(self, fixturedef):
        value = yield
        if isinstance(value, forklite.Database):
            self.options.add((value.deadline, value.policy, value.quota_pages))
        if isinstance(value, forklite.Snapshot):
            self.states.append((fixturedef.argname, value, dump_of(value, self.path)))
        return value


# A test for each state, which leaves nothing there of what it was given.
SPOILS = """
def spoil(database, state):
    with state.fork() as db:
        db.executescript("DROP TABLE orders; DELETE FROM customers;")
        assert db.query("SELECT name FROM sqlite_schema") == [("customers",)]
    episode = Environment(database, base=state).episode()
    episode.sql("DELETE FROM orders")
    episode.sql("UPDATE customers SET name = 'x'")
    episode.sql("CREATE TABLE more(v)")
    state.execute("INSERT INTO customers VALUES (7, 'more')")
"""


def test_states_made_from_other_states(pytester, swept):
    pytester.makeconftest(example("states-from-states"))
    names = ["schema", "customers", "ordered", "paid"]
    tests = [
        f"\ndef test_{turn}_{name}(database, {name}):\n    spoil(database, {name})\n"
        for turn in ("first", "again")
        for name in names
    ]
    pytester.makepyfile(example("tests-at-a-state") + SPOILS + "".join(tests))
    made = Made(pytester.path / "state.db")
    result = pytester.runpytest_inprocess("-p", "no:cacheprovider", plugins=[made])
    # The two of the README and two of each of these, for one order and for three.
    result.assert_outcomes(passed=2 * 2 + 2 * (1 + 1 + 2 + 2))
    assert sorted(name for name, _, _ in made.states) == sorted(names + names[2:])
    assert said("with, here a deadline and the policy `\"dml_ddl\"`.")
    assert made.options == {(5.0, "dml_ddl", None)}

    # Each has what a stock database has at that step, also after the tests.
    twin = {}
    for orders in (1, 3):
        with closing(sqlite3.connect(":memory:")) as conn:
            for name, sql in (
                (
                    "schema",
                    "CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT);"
                    "CREATE TABLE orders(id INTEGER PRIMARY KEY,"
                    " customer REFERENCES customers, state TEXT);",
                ),
                ("customers", "INSERT INTO customers VALUES (1, 'Ada'), (2, 'Grace');"),
                ("ordered", "INSERT INTO orders(customer, state) VALUES (2, 'open');" * orders),
                ("paid", "UPDATE orders SET state = 'paid';"),
            ):
                conn.executescript(sql)
                twin.setdefault(name, []).append(list(conn.iterdump()))
    for name, state, first in made.states:
        assert first in twin[name], name
        assert dump_of(state, made.path) == first, name
    assert len({tuple(first) for _, _, first in made.states}) == len(made.states)

    # What no test asks for is not made.
    made.states.clear()
    asks = ("-k", "test_first_customers")
    result = pytester.runpytest_inprocess("-p", "no:cacheprovider", *asks, plugins=[made])
    result.assert_outcomes(passed=1, deselected=15)
    assert [name for name, _, _ in made.states] == names[:2]

    # Each test for one order and for three, in turns: there and back again.
    made.states.clear()
    made.by_name = True
    asks = ("-k", "cleanup or refund")
    result = pytester.runpytest_inprocess("-p", "no:cacheprovider", *asks, plugins=[made])
    result.assert_outcomes(passed=4, deselected=12)
    assert said("made again if the order of the tests goes back to its value")
    assert [name for name, _, _ in made.states] == names[:2] + names[2:] * 4


def test_a_state_costs_the_pages_it_does_not_share_with_its_parent(tmp_path, swept):
    assert said("**What a state costs** is the pages it does not share with its parent.")
    # The quota is there for its count of the pages that are written.
    database = forklite.Database(quota_pages=10_000)
    stats = database.stats
    empty = stats()["live_pages"]
    base = database.head.executescript(MANY)
    first = stats()["live_pages"]
    assert first - empty >= base.page_count > 80
    states, wrote = [base], 0
    for step in range(20):
        parent = states[-1]
        already = stats()["quota_written_pages"]
        states.append(parent.execute(f"{CHANGE} WHERE id = ?", (100 * step + 1,)))
        written = stats()["quota_written_pages"] - already
        episode = forklite.env.Environment(database, base=parent).episode()
        episode.rewind(states[-1])
        assert 0 < episode.stats()["pages_changed"] <= written
        wrote += episode.stats()["pages_changed"]
    # All of them together are the base and what each wrote, which is less than
    # the base once more.
    assert stats()["live_pages"] == first + wrote < 2 * first - empty
    assert [changed_rows(state) for state in states] == list(range(21))

    # A change to a parent is another state, and none of the others has it.
    assert said("does not reach the state. Make it again from that one.")
    dumps = [dump_of(state, tmp_path / "state.db") for state in states]
    assert changed_rows(states[1].execute("DELETE FROM t")) == 0
    database.promote(states[1].execute("DROP TABLE t"))
    database.promote(base)
    assert [dump_of(state, tmp_path / "state.db") for state in states] == dumps

    # The last does not need those before it, and with it the pages go.
    assert said("such as its fixture, and does not need its parent for that.")
    held = stats()["live_pages"]
    del parent, episode, base, states[:-1]
    gc.collect()
    database.promote(states[0])
    assert dump_of(states[0], tmp_path / "state.db") == dumps[-1]
    assert stats()["live_pages"] < held
    database.promote(forklite.Database().head)
    states.clear()
    gc.collect()
    assert stats()["live_pages"] == empty


USERS = [(1, "Augusta"), (2, "Grace"), (3, "Edsger")]


class Watched:
    """An environment, or its base, that reads the users as each run begins."""

    def __init__(self, env):
        self.env, self.base, self.seen = env, self, []

    def episode(self):
        episode = self.env.episode()
        self.seen.append(episode.sql("SELECT id, name FROM users ORDER BY id"))
        return episode

    def fork(self):
        fork = self.env.base.fork()
        self.seen.append(fork.query("SELECT id, name FROM users ORDER BY id"))
        return fork

    def runs(self):
        """How many runs began, each at the base."""
        assert all(rows == USERS for rows in self.seen)
        return len(self.seen)


# Every health check is on. No example is timed, and each run draws the same.
CHECKED = settings(
    max_examples=100,
    stateful_step_count=8,
    deadline=None,
    suppress_health_check=(),
    derandomize=True,
    database=None,
)


def test_every_example_of_a_property_starts_at_the_base(tmp_path, monkeypatch, swept):
    names = ran("a-machine-on-an-episode", tmp_path, monkeypatch)
    exec(example("a-fork-for-each-example"), names)
    env = names["env"]
    machine = names["env"] = Watched(env)
    names["TestUsers"].settings = CHECKED
    names["TestUsers"]("runTest").runTest()
    assert machine.runs() >= 100

    forks = names["env"] = Watched(env)
    CHECKED(names["test_rename"])()
    assert forks.runs() >= 100
    assert env.database.stats()["live_forks"] == 0

    # A bug in the code under test is found, and shrinks to one step from the
    # base: every run on the way there began at it too.
    code = example("a-machine-on-an-episode")
    assert "WHERE id = ?" in code
    exec(code.replace("WHERE id = ?", "WHERE id >= ?"), names)
    shrunk = names["env"] = Watched(env)
    with pytest.raises(AssertionError) as failed:
        run_state_machine_as_test(names["Users"], settings=CHECKED)
    steps = re.findall(r"state\.(delete\w*\(.*\))", "\n".join(failed.value.__notes__))
    assert steps == ["delete_one(id=1)"]
    assert shrunk.runs() > 1
    # The two branches find one that depends on the order.
    last = "WHERE id = ? AND id = (SELECT max(id) FROM users)"
    exec(code.replace("WHERE id = ?", last), names)
    with pytest.raises(AssertionError):
        names["Users"]().delete_in_either_order(2, 3)


def orders_after(path, actions):
    """What a stock database has when the actions of the path were done to the
    base of the search: its dump, its orders and those that break the rule."""
    with closing(sqlite3.connect(":memory:")) as conn:
        conn.executescript(
            "CREATE TABLE orders"
            "(id INTEGER PRIMARY KEY, shipped INT DEFAULT 0, cancelled INT DEFAULT 0);"
            "INSERT INTO orders DEFAULT VALUES;"
        )
        for name in path:
            conn.execute(actions[name])
        conn.commit()
        orders = conn.execute("SELECT * FROM orders ORDER BY id").fetchall()
        broken = [id for id, shipped, cancelled in orders if shipped and cancelled]
        return list(conn.iterdump()), orders, broken


def broken_paths(actions, depth):
    """The paths a stock database breaks the rule at the end of, and not
    before. The shortest come first."""
    paths, found = [()], []
    for _ in range(depth):
        paths = [(*path, name) for path in paths for name in actions]
        found += [path for path in paths if orders_after(path, actions)[2]]
        paths = [path for path in paths if path not in found]
    return found


def alive():
    """The pages, the nodes of their trees and the forks of the process."""
    gc.collect()
    stats = forklite.Database(pool_size=0).stats()
    return stats["live_pages"], stats["live_nodes"], stats["live_forks"]


def test_every_node_of_a_search_is_what_its_path_makes(tmp_path, swept):
    search, shortest = example("a-search-on-forks").split("shortest = ")
    deep = "range(3)"
    assert search.count(deep) == 1
    empty, base_alone = alive(), None
    for depth in range(4):
        names = {}
        exec(search.replace(deep, f"range({depth})"), names)
        base, actions, level = names["base"], names["actions"], names["level"]
        assert list(actions) == ["order", "ship", "cancel"]
        # Every node there is at this depth, and no two for one path.
        assert len(dict(level)) == len(level) == [1, 3, 8, 21][depth]
        for path, node in level:
            assert len(path) == depth
            stock, _, broken = orders_after(path, actions)
            assert dump_of(node, tmp_path / "node.db") == stock and not broken, path
        assert names["found"] == broken_paths(actions, depth)
        assert dump_of(base, tmp_path / "node.db") == orders_after((), actions)[0]
        # Without the nodes the counts are those of the base alone, and without
        # that they are where they began.
        with_the_nodes = alive()
        database = names["database"]
        names.clear()
        level.clear()
        node = None
        # At depth 0 there is no other node.
        base_alone = base_alone or with_the_nodes
        assert alive() == base_alone != empty
        assert depth == 0 or with_the_nodes > base_alone
        assert database.stats()["live_pages"] == base_alone[0]
        database = base = None
        assert alive() == empty
    assert ast.literal_eval(shortest.split("#")[1].strip()) == broken_paths(actions, 3)[0]


def test_the_ends_of_a_group_are_what_their_steps_make(tmp_path, swept):
    before = alive()
    code, names = example("a-group-of-attempts"), {}
    kept, last = code.split("del ends")
    exec(kept, names)
    told = kept.rstrip().splitlines()[-1]
    assert names["rewards"] == ast.literal_eval(told.lstrip("# "))
    # Every end is alive, and is what the same steps make of a stock copy.
    start, ends = names["start"], names["ends"]
    at_the_start = dump_of(start, tmp_path / "start.db")
    assert list(ends) == list(names["attempts"]) and len(ends) == 3
    for name, steps in names["attempts"].items():
        with closing(sqlite3.connect(tmp_path / "start.db")) as conn:
            for sql in steps:
                conn.execute(sql)
            assert dump_of(ends[name], tmp_path / "end.db") == list(conn.iterdump()), name
            assert conn.execute(names["wanted"]).fetchone()[0] == names["rewards"][name], name
            conn.rollback()
    assert dump_of(start, tmp_path / "start.db") == at_the_start
    assert ends["nothing"].same_as(start)
    # An end holds the pages that were written, and they go with it.
    with_the_ends, ends = alive(), None
    exec("del ends" + last, names)
    assert alive() < with_the_ends
    # A statement that fails leaves the state it was given.
    with pytest.raises(forklite.SqliteError):
        names["attempt"](start, ["UPDATE stock SET held = 0", "DROP TABLE nothing"])
    assert dump_of(start, tmp_path / "start.db") == at_the_start
    start = None
    names.clear()
    assert alive() == before


def test_a_search_on_episodes_finds_the_same(tmp_path, monkeypatch, swept):
    names, nodes = {}, []
    exec(example("a-search-on-forks"), names)
    assert names["shortest"] == ("ship", "cancel")
    sql = forklite.env.Episode.sql

    def watched(episode, statement, params=None):
        before = episode.checkpoint()
        rows = sql(episode, statement, params)
        if statement in names["actions"].values():
            nodes.append((before, statement, episode.checkpoint()))
        return rows

    code = example("a-search-on-episodes")
    with monkeypatch.context() as patched:
        patched.setattr(forklite.env.Episode, "sql", watched)
        run_to_its_end(code, names)
    actions, env = names["actions"], names["env"]
    assert sorted(names["found_too"]) == sorted(names["found"]) == sorted(broken_paths(actions, 3))
    # Each node is what the same statement makes of its parent in a stock
    # database: 3 and 9 and the children of the 8 of these that hold the rule.
    assert len(nodes) == 3 + 9 + 24
    for before, statement, after in nodes:
        before.save(tmp_path / "stock.db")
        with closing(sqlite3.connect(tmp_path / "stock.db")) as conn, conn:
            conn.execute(statement)
            assert dump_of(after, tmp_path / "node.db") == list(conn.iterdump())
    assert dump_of(env.base, tmp_path / "node.db") == orders_after((), actions)[0]
    assert names["start"].checkpoint().same_as(env.base)
    # The policy refused to drop the table, which left the episode where it was.
    with pytest.raises(forklite.SqliteError, match="not authorized"):
        env.episode().sql(names["proposed"]["drop"])

    # It keeps the nodes of a path for each thread, however many there are, and
    # what the statement under way writes. A node has no more pages of its own
    # than the database has.
    assert said("no more than the nodes on the path each thread is on")
    nodes.clear()
    names["level"].clear()
    del names["below"], names["walks"], before, after
    gc.collect()
    stats, held = env.database.stats, []
    without = stats()["live_pages"]

    def counted(episode, statement, params=None):
        rows = sql(episode, statement, params)
        held.append(stats()["live_pages"] - without)
        return rows

    deep = "len(path) < 3"
    assert code.count(deep) == 1
    with monkeypatch.context() as patched:
        patched.setattr(forklite.env.Episode, "sql", counted)
        walk = code[code.index("def walk") :].replace(deep, "len(path) < 6")
        run_to_its_end(walk, names)
    assert names["start"].checkpoint().page_count == 2
    assert 0 < max(held) <= len(names["proposed"]) * (6 + 1) * 2 < len(held) / 10


def test_children_of_one_node_are_made_on_threads(tmp_path, swept):
    names = {}
    exec(example("a-search-on-forks"), names)
    base, child, actions = names["base"], names["child"], names["actions"]
    paths = [(first, *second) for first in actions for second in [(), *zip(actions)]]
    orders = {path: orders_after(path, actions)[1] for path in paths}
    together = threading.Barrier(9, timeout=20)
    made = [[] for _ in range(9)]

    def work(me):
        first = list(actions)[me % 3]
        for _ in range(20):
            together.wait()
            node = child(base, actions[first])
            made[me].append(((first,), node))
            for second in actions:
                made[me].append(((first, second), child(node, actions[second])))

    threads = [threading.Thread(target=work, args=(me,), daemon=True) for me in range(9)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(60)
    assert [len(nodes) for nodes in made] == [80] * 9
    for path, node in (one for nodes in made for one in nodes):
        assert node.query("SELECT * FROM orders ORDER BY id") == orders[path], path
    assert dump_of(base, tmp_path / "node.db") == orders_after((), actions)[0]


def test_what_a_search_can_know_of_two_nodes(swept):
    names = {}
    exec(example("a-search-on-forks"), names)
    base, child, actions = names["base"], names["child"], names["actions"]
    assert said("`same_as` is false of two nodes that were written apart. A `diff` tells")
    cancelled = child(base, actions["cancel"])
    one = child(child(cancelled, actions["order"]), actions["cancel"])
    other = child(child(base, actions["order"]), actions["cancel"])
    assert not one.same_as(other)
    changes = one.diff_summary(other)
    assert changes.is_empty and not changes.same_image and len(changes.tables) == 1
    touched = "SELECT * FROM orders ORDER BY id"
    assert len({tuple(node.query(touched)) for node in (one, other, cancelled)}) == 2
    assert type(one.query(touched)) is list
    # There is no order to ship.
    assert said("`same_as` can be true of a child and its parent, after an action")
    assert child(cancelled, actions["ship"]).same_as(cancelled)
    assert not child(cancelled, actions["order"]).same_as(cancelled)
    # It can be false as well where nothing differs.
    again = child(cancelled, "REPLACE INTO orders SELECT * FROM orders")
    assert cancelled.diff(again).is_empty and not again.same_as(cancelled)


def test_a_search_where_the_rule_holds_and_one_where_an_action_fails(swept):
    forks, episodes = example("a-search-on-forks"), example("a-search-on-episodes")
    cancel, order = '"UPDATE orders SET cancelled = 1"', '"INSERT INTO orders DEFAULT VALUES"'
    assert forks.count(cancel) == forks.count(order) == 1

    names = {}
    code = forks.replace(cancel, '"UPDATE orders SET cancelled = 1 WHERE NOT shipped"')
    run_to_its_end(code + episodes, names)
    assert (names["found"], names["shortest"], names["found_too"]) == ([], None, [])
    assert len(names["level"]) == 3**3

    # The second order is refused: it has the key of the first.
    names = {}
    assert said("as a statement that fails ends this search")
    with pytest.raises(forklite.SqliteError, match="UNIQUE"):
        exec(forks.replace(order, '"INSERT INTO orders(id) VALUES (2)"'), names)
    run_to_its_end(episodes, names)
    actions = {**names["actions"], "order": ast.literal_eval(order)}
    paths = broken_paths(actions, 3)
    assert sorted(names["found_too"]) == sorted(path for path in paths if path.count("order") < 2)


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
    for cls in (getattr(forklite.env, name) for name in forklite.env.__all__):
        for member in vars(cls):
            if not member.startswith("_"):
                forms = (f"`{member}`", f"`{member}(", f".{member}`", f".{member}(")
                assert any(form in text for form in forms), f"{cls.__name__}.{member}"


# A state with one of each kind of thing, and what the code under test does.
STATE = """
CREATE TABLE item(id INTEGER PRIMARY KEY, name TEXT, data);
CREATE TABLE log(line);
CREATE TABLE price(code TEXT, day INTEGER, cents, PRIMARY KEY(code, day)) WITHOUT ROWID;
CREATE INDEX item_name ON item(name);
CREATE TRIGGER renamed AFTER UPDATE OF name ON item
BEGIN INSERT INTO log VALUES (old.name || ' > ' || new.name); END;
CREATE VIEW dear AS SELECT code FROM price WHERE cents > 100;
INSERT INTO item VALUES (1, 'Zoë', NULL), (2, 'два', x'00ff'), (3, 'three', 3);
INSERT INTO price VALUES ('é', 1, 50), ('é', 2, 150), ('z', 1, NULL);
"""
CODE = (
    ("UPDATE item SET name = ?, data = ? WHERE id = 1", ("日本", b"\x00\xfe")),
    ("DELETE FROM item WHERE id = 2", ()),
    ("INSERT INTO item VALUES (?, ?, ?)", (4, None, "ß")),
    ("UPDATE item SET data = 3.0 WHERE id = 3", ()),
    ("UPDATE price SET cents = NULL WHERE code = ? AND day = 2", ("é",)),
    ("DELETE FROM price WHERE code = 'z'", ()),
    ("INSERT INTO price VALUES (?, ?, ?)", ("ñ", 1, b"")),
    ("DROP VIEW dear", ()),
    ("CREATE VIEW cheap AS SELECT code FROM price WHERE cents < 100", ()),
    ("CREATE INDEX price_cents ON price(cents)", ()),
)


def run_the_code(conn):
    with conn:
        for sql, values in CODE:
            conn.execute(sql, values)


def by_file(base, code, path):
    base.save(path)
    with closing(sqlite3.connect(path)) as conn:
        code(conn)
    return forklite.load(path).head


def in_memory(base, code, path):
    with closing(sqlite3.connect(":memory:")) as conn:
        conn.deserialize(base.to_bytes())
        code(conn)
        return forklite.loads(conn.serialize()).head


both_ways = pytest.mark.parametrize("way", [by_file, in_memory])


@both_ways
def test_a_round_trip_leaves_what_a_stock_database_has(way, tmp_path):
    base = forklite.Database().head.executescript(STATE)
    after = way(base, run_the_code, tmp_path / "test.db")
    twin = sqlite3.connect(":memory:")
    twin.executescript(STATE)
    run_the_code(twin)
    for sql in (
        "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name",
        "SELECT rowid, *, typeof(name), typeof(data) FROM item ORDER BY rowid",
        "SELECT rowid, * FROM log ORDER BY rowid",
        "SELECT *, typeof(cents) FROM price ORDER BY code, day",
        "SELECT * FROM cheap",
        "SELECT id FROM item INDEXED BY item_name WHERE name = '日本'",
    ):
        rows = after.query(sql)
        assert rows and rows == twin.execute(sql).fetchall(), sql
    assert after.fork().query("PRAGMA integrity_check") == [("ok",)]

    # And the diff is what the code changed, with the line of the trigger.
    changes = base.diff(after)
    assert [(row.kind, row.name) for row in changes.schema_removed] == [("view", "dear")]
    added = {(row.kind, row.name) for row in changes.schema_added}
    assert added == {("view", "cheap"), ("index", "price_cents")}
    assert {
        table.name: (
            table.key,
            table.deleted,
            [(row.key, row.values) for row in table.inserted],
            [(row.key, row.values) for row in table.updated],
        )
        for table in changes.tables
    } == {
        "item": (
            ("rowid",),
            ((2,),),
            [((4,), (4, None, "ß"))],
            [((1,), (1, "日本", b"\x00\xfe")), ((3,), (3, "three", 3.0))],
        ),
        "log": (("rowid",), (), [((1,), ("Zoë > 日本",))], []),
        "price": (
            ("code", "day"),
            (("z", 1),),
            [(("ñ", 1), ("ñ", 1, b""))],
            [(("é", 2), ("é", 2, None))],
        ),
    }


@both_ways
def test_what_comes_back_is_another_database(way, tmp_path):
    options = {"policy": "read_only", "max_rows": 2, "deadline": 60.0, "quota_pages": 64}
    base = forklite.loads(forklite.Database().head.executescript(STATE).to_bytes(), **options)
    same = way(base.head, lambda conn: None, tmp_path / "test.db")
    changes = base.head.diff_summary(same)
    # Nothing differs, and no page is shared: every table was looked at.
    assert changes.is_empty and not changes.same_image
    assert [table.name for table in changes.tables] == ["item", "log", "price"]
    assert not same.is_of(base)
    # The policy of the first did not hold the code, nor does it what came back.
    after = way(base.head, run_the_code, tmp_path / "test.db")
    after.execute("DELETE FROM item")
    # Its limit of rows does hold the diff, from either side.
    for first, second in ((base.head, after), (after, base.head)):
        with pytest.raises(forklite.LimitError, match="more than 2 rows"):
            first.diff(second)
    assert not forklite.loads(base.head.to_bytes()).head.diff(after).is_empty


def said(words):
    """Whether the README has these words, wherever its lines end."""
    return words in " ".join(README.read_text(encoding="utf-8").split())


# Three thousand rows, and a change to each that leaves its length as it is.
MANY = """
CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 3000)
INSERT INTO t SELECT i, printf('old %0100d', i) FROM n;
"""
CHANGE = "UPDATE t SET v = 'new' || substr(v, 4)"


def changed_rows(snapshot):
    ((count,),) = snapshot.query("SELECT count(*) FROM t WHERE v LIKE 'new%'")
    return count


def is_damaged(snapshot):
    try:
        return snapshot.fork().query("PRAGMA integrity_check") != [("ok",)]
    except forklite.SqliteError:
        return True


@both_ways
def test_a_transaction_that_is_open_is_not_noticed(way, tmp_path):
    assert said("what comes back can have none, a part or all of what it changed, or be damaged")
    base = forklite.Database().head.executescript(MANY)
    path = tmp_path / "test.db"

    def read_back(conn):
        assert conn.in_transaction
        return (forklite.load(path) if way is by_file else forklite.loads(conn.serialize())).head

    def small(conn):
        conn.execute(CHANGE + " WHERE id = 1")
        assert changed_rows(read_back(conn)) == 0

    def large(conn):
        # Larger than the cache, so it is written to the database as it goes.
        conn.execute("PRAGMA cache_size = 2")
        conn.execute(CHANGE)
        assert 0 < changed_rows(read_back(conn)) < 3000
        # Open, and with no transaction, the connection does no harm.
        conn.commit()
        assert not conn.in_transaction
        after = (forklite.load(path) if way is by_file else forklite.loads(conn.serialize())).head
        assert changed_rows(after) == 3000 and not is_damaged(after)

    def of_many_pages(conn):
        conn.execute("PRAGMA cache_size = 2")
        conn.execute(CHANGE)
        assert is_damaged(read_back(conn))

    way(base, small, path)
    way(base, large, path)
    way(base.execute("CREATE INDEX t_v ON t(v)"), of_many_pages, path)


def test_the_example_in_memory_stops_at_a_commit_that_is_missing():
    # A connection that did not begin with `deserialize` gives all of what was
    # not committed.
    with closing(sqlite3.connect(":memory:")) as conn:
        conn.execute("CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT)")
        conn.execute("INSERT INTO users VALUES (2, 'Grace')")
        assert conn.in_transaction
        base = forklite.loads(conn.serialize()).head
    assert base.query("SELECT name FROM users") == [("Grace",)]
    code = example("own-connection-in-memory")
    commits = "    with conn:\n        conn.execute("
    assert commits in code
    names = {"sqlite3": sqlite3, "closing": closing, "forklite": forklite, "base": base}
    exec(code, dict(names))
    with pytest.raises(AssertionError):
        exec(code.replace(commits, "    conn.execute("), dict(names))
    assert said("A connection made with `autocommit=False` always fails it")
    if sys.version_info >= (3, 12):
        with closing(sqlite3.connect(":memory:", autocommit=False)) as conn:
            conn.execute("CREATE TABLE t(v)")
            conn.commit()
            assert conn.in_transaction


@pytest.mark.parametrize("journal", ["DELETE", "MEMORY", "OFF"])
def test_the_file_of_a_process_that_was_killed_is_mended(journal, tmp_path, monkeypatch):
    assert said(
        "It also mends the file of a process that was killed in a transaction, unless that"
        " process had its journal in memory or off."
    )
    monkeypatch.chdir(tmp_path)
    base = forklite.Database().head.executescript(MANY)
    base.save("test.db")
    killed = (
        "import os, sqlite3; conn = sqlite3.connect('test.db');"
        "conn.execute('PRAGMA cache_size = 2');"
        f"conn.execute('PRAGMA journal_mode = {journal}');"
        f'conn.execute("{CHANGE}"); os._exit(7)'
    )
    assert subprocess.run([sys.executable, "-c", killed], timeout=60).returncode == 7
    on_disk = journal == "DELETE"
    assert Path("test.db-journal").exists() == on_disk
    assert 0 < changed_rows(forklite.load("test.db").head) < 3000
    exec(example("leave-wal-mode"), {"sqlite3": sqlite3, "closing": closing})
    assert base.diff(forklite.load("test.db").head).is_empty == on_disk


def test_an_empty_database_goes_by_a_file(tmp_path):
    empty = forklite.Database().head
    assert empty.to_bytes() == b""
    with closing(sqlite3.connect(":memory:")) as conn, pytest.raises(MemoryError):
        conn.deserialize(b"")
    # Whether the code makes something or nothing. `serialize()` of a connection
    # on which nothing was made raises in some versions of SQLite, 3.45.1 for one.
    assert said("**An empty database** goes by a file.")
    after = by_file(empty, lambda conn: None, tmp_path / "test.db")
    assert empty.diff(after).is_empty
    after = by_file(empty, lambda conn: conn.execute("CREATE TABLE t(v)"), tmp_path / "test.db")
    assert [row.name for row in empty.diff(after).schema_added] == ["t"]


def test_what_only_one_build_of_sqlite_has():
    # A word no version knows stands for one that is newer than the reader.
    with closing(sqlite3.connect(":memory:")) as conn:
        conn.executescript(
            "CREATE TABLE t(v); CREATE TABLE later(v);"
            "PRAGMA writable_schema = ON;"
            "UPDATE sqlite_schema SET sql = sql || ' LATER' WHERE name = 'later';"
        )
        image = conn.serialize()
    with pytest.raises(forklite.SqliteError, match="malformed database schema"):
        forklite.loads(image).head.query("SELECT v FROM t")
    with closing(sqlite3.connect(":memory:")) as conn:
        conn.deserialize(image)
        with pytest.raises(sqlite3.DatabaseError, match="malformed database schema"):
            conn.execute("SELECT v FROM t")

    with closing(sqlite3.connect(":memory:")) as conn:
        conn.create_function("twice", 1, lambda value: 2 * value)
        conn.create_collation("mine", lambda a, b: (a > b) - (a < b))
        conn.executescript(
            "CREATE TABLE t(v); INSERT INTO t VALUES (1);"
            "CREATE VIEW doubled AS SELECT twice(v) FROM t;"
        )
        first = forklite.loads(conn.serialize()).head
        assert first.query("SELECT v FROM t") == [(1,)]
        with pytest.raises(forklite.SqliteError, match="no such function: twice"):
            first.query("SELECT * FROM doubled")
        with conn:
            conn.execute("INSERT INTO t VALUES (2)")
        assert len(first.diff(forklite.loads(conn.serialize()).head).tables) == 1

        # A collation is needed for every column such a table stores, and for
        # none of another table.
        assert said("`WITHOUT ROWID` that stores a column with one, in its key or not")
        for columns, compared in (
            ("(k TEXT COLLATE mine PRIMARY KEY, v) WITHOUT ROWID", False),
            ("(k PRIMARY KEY, v TEXT COLLATE mine) WITHOUT ROWID", False),
            ("(k PRIMARY KEY, v AS (k) COLLATE mine) WITHOUT ROWID", True),
            ("(k TEXT COLLATE mine PRIMARY KEY, v TEXT COLLATE mine)", True),
        ):
            conn.execute(f"CREATE TABLE k{columns}")
            before = forklite.loads(conn.serialize()).head
            with conn:
                conn.execute("INSERT INTO k(k) VALUES ('a')")
            after = forklite.loads(conn.serialize()).head
            if compared:
                assert [table.name for table in before.diff(after).tables] == ["k"], columns
            else:
                with pytest.raises(forklite.SqliteError):
                    before.diff(after)
            conn.execute("DROP TABLE k")


def test_forks_of_one_base_on_threads_see_nothing_of_each_other(swept):
    # A base made by SQL, as the text says, that outlives the fork.
    database = forklite.Database()
    with database.fork() as fork:
        fork.executescript(STATE)
        base = fork.snapshot()
    counts = database.stats()
    before = dump(base)
    together = threading.Barrier(8, timeout=20)
    ends = [None] * 8    # what each has at the end

    def work(me):
        with closing(sqlite3.connect(":memory:")) as twin, base.fork() as fork:
            twin.executescript(STATE)
            for step in range(12):
                together.wait()
                key = (me * step) % 3 + 1
                for sql, values in (
                    ("UPDATE item SET name = ? WHERE id = ?", (f"{me} at {step}", key)),
                    ("INSERT INTO log VALUES (?)", (me,)),
                    ("DELETE FROM price WHERE day = ?", (step - me,)),
                ):
                    fork.execute(sql, values)
                    twin.execute(sql, values)
                twin.commit()
                assert dump(fork.snapshot()) == list(twin.iterdump())
            together.wait()
            ends[me] = dump(fork.snapshot())

    threads = [threading.Thread(target=work, args=(me,), daemon=True) for me in range(8)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(60)
    assert all(ends) and len({tuple(end) for end in ends}) == 8
    assert dump(base) == before
    gc.collect()
    after = database.stats()
    for name in ("live_pages", "live_nodes", "live_forks"):
        assert after[name] == counts[name], name


def test_what_a_fork_is_for_a_test(swept):
    with forklite.Database().fork() as fork:
        fork.executescript(
            "CREATE TABLE p(id INTEGER PRIMARY KEY); CREATE TABLE c(p REFERENCES p(id));"
        )
        base = fork.snapshot()
    # A base made by SQL is of a database of its own, so an environment is made
    # of its bytes.
    assert said("The fixture `env` then returns `Environment.loads(base.to_bytes())`.")
    with pytest.raises(ValueError, match="another database"):
        forklite.env.Environment(forklite.Database(), base)
    env = forklite.env.Environment.loads(base.to_bytes())
    assert env.base.to_bytes() == base.to_bytes()
    orphan = "INSERT INTO c VALUES (1)"
    # Foreign keys: enforced, but where a fork says otherwise.
    with closing(sqlite3.connect(":memory:")) as stock:
        stock.deserialize(base.to_bytes())
        assert stock.execute(orphan).rowcount == 1
    with pytest.raises(forklite.SqliteError, match="FOREIGN KEY"):
        env.episode().sql(orphan)
    with pytest.raises(forklite.SqliteError, match="not authorized"):
        env.episode().sql("PRAGMA foreign_keys = OFF")
    pages = env.database.stats()["live_pages"]
    with env.base.fork() as fork:
        # It copied no page.
        assert env.database.stats()["live_pages"] == pages
        with pytest.raises(forklite.SqliteError, match="FOREIGN KEY"):
            fork.execute(orphan)
        fork.execute("PRAGMA foreign_keys = OFF")
        assert fork.execute(orphan) == 1
        fork.execute("PRAGMA foreign_keys = ON")
        with pytest.raises(forklite.SqliteError, match="FOREIGN KEY"):
            fork.execute(orphan)
        # The state after, when the transaction is over. One that only read is
        # not in the way.
        fork.execute("BEGIN")
        assert fork.query("SELECT id FROM p") == []
        assert fork.snapshot().query("SELECT id FROM p") == []
        fork.execute("COMMIT")
        assert said("while a write transaction is open, also one that changed nothing")
        for begins in ("BEGIN IMMEDIATE", "BEGIN; UPDATE p SET id = 2 WHERE id = 1"):
            fork.executescript(begins)
            with pytest.raises(forklite.TransactionOpenError):
                fork.snapshot()
            fork.execute("COMMIT")
            fork.snapshot()
        fork.executescript("BEGIN; INSERT INTO p VALUES (1);")
        with pytest.raises(forklite.TransactionOpenError):
            fork.snapshot()
        fork.execute("COMMIT")
        assert fork.snapshot().query("SELECT id FROM p") == [(1,)]
        with pytest.raises(forklite.SqliteError, match="no such function: sqrt"):
            fork.query("SELECT sqrt(4)")
    assert not hasattr(forklite.env.Environment, "reset")
    for name in dir(forklite.Database) + dir(forklite.Fork):
        assert "function" not in name and "collation" not in name

    # A fork reads the schema: one that cannot be read stops it, and not `loads`.
    with closing(sqlite3.connect(":memory:")) as stock:
        stock.executescript(
            "CREATE TABLE t(v); PRAGMA writable_schema = ON;"
            "UPDATE sqlite_schema SET sql = 'CREATE TABLE t(v) LATER';"
        )
        unread = forklite.loads(stock.serialize()).head
    with pytest.raises(forklite.SqliteError, match="malformed database schema"):
        unread.fork()


def test_a_fixture_of_one_test_is_refused_by_hypothesis(pytester):
    forklite.Database().head.execute("CREATE TABLE users(name TEXT)").save("app.db")
    pytester.makeconftest(example("a-fork-from-a-fixture"))
    pytester.makepyfile(
        """
        from hypothesis import HealthCheck, given, settings, strategies as st

        @given(name=st.none())
        def test_with_db(db, name):
            pass

        @settings(suppress_health_check=[HealthCheck.function_scoped_fixture])
        @given(name=st.text())
        def test_that_silences_the_check(db, name):
            assert db.query("SELECT name FROM users") == []
            db.execute("INSERT INTO users VALUES (?)", (name,))

        @given(name=st.none())
        def test_with_env(env, name):
            assert env.base.query("SELECT name FROM users") == []
        """
    )
    result = pytester.runpytest_inprocess("-p", "no:cacheprovider")
    result.assert_outcomes(passed=1, failed=2)
    result.stdout.fnmatch_lines(["*FailedHealthCheck*function-scoped fixture*"])


def test_a_machine_on_a_fork_closes_it(swept):
    database = forklite.Database()
    base = database.head.executescript(STATE + "CREATE TABLE part(item REFERENCES item(id));")
    made = []
    assert said("with `PRAGMA foreign_keys = ON`, as it is here")

    class Items(RuleBasedStateMachine):
        fails = False

        def __init__(self):
            super().__init__()
            self.fork = base.fork()
            made.append(self.fork)
            self.stock = sqlite3.connect(":memory:", isolation_level=None)
            self.stock.deserialize(base.to_bytes())
            self.stock.execute("PRAGMA foreign_keys = ON")

        @rule(id=st.integers(1, 4))
        def add_part(self, id):
            taken = []
            for conn in (self.fork, self.stock):
                try:
                    conn.execute("INSERT INTO part VALUES (?)", (id,))
                    taken.append(True)
                except (forklite.SqliteError, sqlite3.IntegrityError):
                    taken.append(False)
            assert taken == [id < 4] * 2

        @rule(id=st.integers(1, 4), name=st.none() | st.text())
        def rename(self, id, name):
            for conn in (self.fork, self.stock):
                conn.execute("UPDATE item SET name = ? WHERE id = ?", (name, id))
            assert not self.fails
            rows = "SELECT * FROM item, log"
            assert self.fork.query(rows) == self.stock.execute(rows).fetchall()

        def teardown(self):
            self.fork.close()
            self.stock.close()

    class Fails(Items):
        fails = True

    run_state_machine_as_test(Items, settings=settings(CHECKED, max_examples=20))
    with pytest.raises(AssertionError):
        run_state_machine_as_test(Fails, settings=CHECKED)
    assert len(made) > 20 and all(fork.closed for fork in made)
    assert database.stats()["live_forks"] == 0
