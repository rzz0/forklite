"""An episode restored from two files is the one that was saved.

What it holds is compared with the first episode and with a stock `sqlite3`
connection that opens the same files. The SQLite of the two is not of one
version, so rows and schemas are compared, never error text.
"""

import ast
import hashlib
import inspect
import os
import sqlite3
import subprocess
import sys
from pathlib import Path

import pytest
from hypothesis import given, settings
from hypothesis import strategies as st

import forklite
from forklite.catalog import Catalog
from forklite.env import Environment, Episode

BASE = """
    CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT, score REAL, seal BLOB);
    INSERT INTO users VALUES
        (1, 'Augusta', 1.5, x'00ff'), (2, 'Grace', NULL, x''), (3, 'Edsger', -2.0, NULL);
    CREATE TABLE stock(shop TEXT, item TEXT, n INTEGER, PRIMARY KEY (shop, item)) WITHOUT ROWID;
    INSERT INTO stock VALUES ('north', 'nail', 4), ('north', 'saw', 1), ('south', 'nail', 9);
    CREATE INDEX by_name ON users(name);
    CREATE VIEW low AS SELECT shop, item FROM stock WHERE n < 5;
"""
# What an episode does under "dml_ddl": each kind of difference a diff has.
WORK = [
    "INSERT INTO users(name, score) VALUES ('Ada', 0.25), ('Kurt', 3)",
    "UPDATE users SET name = upper(name) WHERE id = 2",
    "DELETE FROM users WHERE id = 1",
    "UPDATE stock SET n = n + 1 WHERE shop = 'north'",
    "DELETE FROM stock WHERE item = 'saw'",
    "INSERT OR REPLACE INTO stock VALUES ('east', 'glue', 7)",
    "CREATE TABLE IF NOT EXISTS notes(body TEXT)",
    "ALTER TABLE users ADD COLUMN seen INTEGER DEFAULT 0",
    "DROP INDEX IF EXISTS by_name",
    "DROP VIEW IF EXISTS low",
    "CREATE INDEX IF NOT EXISTS by_n ON stock(n)",
]


def made(path, script, *pragmas):
    """A file that stock SQLite wrote."""
    conn = sqlite3.connect(path, isolation_level=None)
    for pragma in pragmas:
        conn.execute(f"PRAGMA {pragma}")
    conn.executescript(script)
    conn.close()
    return path


def dump(query):
    """The schema, and every row of every table. `query` returns the rows of
    a statement."""
    schema = query("SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name")
    out = {"sqlite_schema": [tuple(row) for row in schema]}
    for kind, name, _, _ in schema:
        if kind == "table":
            rows = [tuple(row) for row in query(f'SELECT * FROM "{name}"')]
            out[name] = sorted(rows, key=repr)
    return out


def of_the_file(path):
    """What stock SQLite reads in a file."""
    conn = sqlite3.connect(path)
    try:
        return dump(lambda sql: conn.execute(sql).fetchall())
    finally:
        conn.close()


def at(episode):
    """What the snapshot an episode is at holds. It does not move it."""
    return dump(episode.checkpoint().query)


def plain(diff):
    """A diff in values that `ast.literal_eval` reads."""

    def rows(some):
        return [(row.key, row.values) for row in some]

    def schema(some):
        return [(row.kind, row.name, row.table, row.sql) for row in some]

    return (
        schema(diff.schema_removed),
        schema(diff.schema_added),
        [
            (t.name, t.key, t.columns, t.deleted, rows(t.inserted), rows(t.updated))
            for t in diff.tables
        ],
    )


@pytest.fixture
def files(tmp_path):
    """The paths of a state and of its base, and the episode it was."""
    base = made(tmp_path / "base.db", BASE)
    first = Environment.load(base, policy="dml_ddl").episode()
    for statement in WORK:
        first.sql(statement)
    state = tmp_path / "state.db"
    first.checkpoint().save(state)
    return state, base, first


ELSEWHERE = """
import sys

sys.path.insert(0, sys.argv[1])
from test_restore import Environment, at, plain

episode = Environment.restore("state.db", "base.db", policy="dml")
state, changes = at(episode), plain(episode.diff())
here = episode.checkpoint()
episode.sql("DELETE FROM users")
moved = at(episode)
episode.rewind(here)
again = at(episode)
episode.reset()
print((state, changes, moved, again, at(episode), episode.diff().is_empty))
"""


def test_another_process_has_the_episode_as_it_was(files):
    state, base, first = files
    done = subprocess.run(
        [sys.executable, "-c", ELSEWHERE, str(Path(__file__).parent)],
        cwd=state.parent,
        capture_output=True,
        text=True,
        encoding="utf-8",
        env={**os.environ, "PYTHONIOENCODING": "utf-8"},
        timeout=300,
    )
    assert done.returncode == 0, done.stdout + done.stderr
    restored, changes, moved, again, reset, none_left = ast.literal_eval(done.stdout)
    assert restored == of_the_file(state) == at(first)
    # From the old base, and all that the first process had: every kind.
    assert changes == plain(first.diff())
    removed, added, tables = changes
    assert {row[1] for row in removed} >= {"by_name", "low"}
    assert {row[1] for row in added} >= {"notes", "by_n"}
    assert {name for name, *_ in tables} == {"users", "stock"}
    # It goes on from the state, back to it, and back to the old base.
    assert moved == {**restored, "users": []}
    assert again == restored
    assert reset == of_the_file(base) != restored
    assert none_left is True


@settings(max_examples=40, deadline=None)
@given(
    before=st.lists(st.sampled_from(WORK), max_size=4),
    after=st.lists(st.sampled_from(WORK), max_size=6),
)
def test_a_restored_episode_has_the_diff_the_first_had(tmp_path_factory, before, after):
    folder = tmp_path_factory.mktemp("history")
    state, base = folder / "state.db", folder / "base.db"

    def run(episode, statements):
        for statement in statements:
            try:
                episode.sql(statement)
            except forklite.SqliteError:  # the column is there already
                pass

    start = Environment.load(made(folder / "start.db", BASE), policy="dml_ddl").episode()
    run(start, before)
    start.checkpoint().save(base)
    # The base of the first is no file here, but the version that was saved.
    first = Environment(start.environment.database, start.checkpoint()).episode()
    run(first, after)
    first.checkpoint().save(state)

    episode = Environment.restore(state, base)
    assert at(episode) == of_the_file(state) == at(first)
    assert plain(episode.diff()) == plain(first.diff())
    episode.reset()
    assert at(episode) == of_the_file(base)


def test_the_two_ways_to_open_a_state_have_two_bases(files):
    state, base, _ = files
    opened, restored = Environment.load(state).episode(), Environment.restore(state, base)
    assert at(opened) == at(restored)
    assert opened.diff().is_empty and not restored.diff().is_empty
    opened.reset()
    restored.reset()
    assert at(opened) == of_the_file(state) and at(restored) == of_the_file(base)


def test_the_environment_is_one_of_the_base(files):
    state, base, first = files
    episode = Environment.restore(str(state), str(base))
    env, db = episode.environment, episode.environment.database
    assert type(env) is Environment and type(episode) is Episode
    # The head is the base, as after a `load` of it, and both snapshots are of
    # the new database.
    here = episode.checkpoint()
    assert env.base.same_as(db.head) and not here.same_as(env.base)
    assert env.base.is_of(db) and here.is_of(db)
    assert env.base.to_bytes() == base.read_bytes() and here.to_bytes() == state.read_bytes()
    # What starts anew starts at the base, and the counts at zero.
    assert at(env.episode()) == at(Environment(db).episode()) == of_the_file(base)
    assert env.run(at, episodes=2) == [of_the_file(base)] * 2
    counts = episode.stats()
    assert (counts["statements"], counts["refused"], counts["sql_seconds"]) == (0, 0, 0)
    # A branch and a checkpoint are as those of any episode.
    branch = episode.branch()
    branch.sql("DELETE FROM stock")
    assert at(episode) == of_the_file(state) and at(branch)["stock"] == []
    episode.rewind(branch.checkpoint())
    assert at(episode)["stock"] == []
    for foreign in (first.checkpoint(), first.environment.base, forklite.load(state).head):
        with pytest.raises(ValueError, match="another database"):
            episode.rewind(foreign)


def test_the_files_are_read_once(files):
    state, base, first = files
    episode = Environment.restore(state, base)
    before = of_the_file(base)
    state.unlink()
    base.unlink()
    assert at(episode) == at(first) and plain(episode.diff()) == plain(first.diff())
    episode.reset()
    assert at(episode) == before


def test_a_subclass_restores_into_an_environment_of_its_own_class(files):
    class Noted(Episode):
        __slots__ = ()

    class Named(Environment):
        """Makes episodes of its own, as a program may."""

        __slots__ = ("name",)

        def __init__(self, database, base=None):
            super().__init__(database, base)
            self.name = "mine"

        def episode(self):
            return Noted(self)

    state, base, _ = files
    episode = Named.restore(state, base)
    assert type(episode) is Noted and type(episode.environment) is Named
    assert episode.environment.name == "mine"
    assert at(episode) == of_the_file(state)
    episode.reset()
    assert at(episode) == of_the_file(base)


# ---------------------------------------------------------------------------
# What holds the two.


def keywords(callable_):
    return [
        (parameter.name, parameter.default)
        for parameter in inspect.signature(callable_).parameters.values()
        if parameter.kind is inspect.Parameter.KEYWORD_ONLY
    ]


def test_the_options_are_those_of_load(files):
    state, base, _ = files
    assert keywords(Environment.restore) == keywords(Environment.load)

    def said(**options):
        db = Environment.restore(state, base, **options).environment.database
        return db.pool_size, db.policy, db.deadline, db.quota_pages

    assert said() == (16, "dml", 30.0, 16_384)
    told = {"pool_size": 3, "policy": "read_only", "deadline": 1.5, "quota_pages": 100}
    assert said(**told) == (3, "read_only", 1.5, 100)
    assert said(deadline=None, quota_pages=None) == (16, "dml", None, None)
    for option in ("cache_pages", "lookaside"):
        with pytest.raises(TypeError):
            said(**{option: "no"})
    with pytest.raises(TypeError):
        said(unknown=1)
    # Neither is about a file, so no file is named.
    for policy in ("trusted", "anything"):
        with pytest.raises(ValueError, match="policy") as refused:
            said(policy=policy)
        assert "the state" not in str(refused.value) and "the base" not in str(refused.value)


# Long enough to be asked for the time, and with an end: under no deadline it
# fails a test, where a statement with no end would hang it.
LONG = (
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 100000) "
    "SELECT count(*) FROM c"
)


@pytest.mark.parametrize(
    "options, statement, error, code",
    [
        ({"policy": "read_only"}, "DELETE FROM users", forklite.SqliteError, sqlite3.SQLITE_AUTH),
        ({"policy": "dml"}, "CREATE TABLE x(a)", forklite.SqliteError, sqlite3.SQLITE_AUTH),
        ({"deadline": 0}, LONG, forklite.SqliteError, sqlite3.SQLITE_INTERRUPT),
        ({"quota_pages": 0}, "DELETE FROM users", forklite.SqliteError, sqlite3.SQLITE_FULL),
        ({"max_rows": 1}, "SELECT id FROM users", forklite.LimitError, None),
        ({"max_bytes": 20}, "SELECT id FROM users", forklite.LimitError, None),
    ],
)
def test_the_options_hold_the_state_and_the_base(files, options, statement, error, code):
    state, base, _ = files
    episode = Environment.restore(state, base, **options)
    # At the state, and then at the base.
    for _ in range(2):
        with pytest.raises(error) as refused:
            episode.sql(statement)
        assert getattr(refused.value, "code", None) == code
        episode.reset()


def test_the_limits_hold_the_diff(files):
    state, base, _ = files
    with pytest.raises(forklite.LimitError):
        Environment.restore(state, base, max_rows=1).diff()


def test_a_schema_written_under_a_loose_policy_is_held_to_the_strict_one(tmp_path):
    base = made(tmp_path / "base.db", "CREATE TABLE t(v); INSERT INTO t VALUES (1)")
    # A policy that holds nothing lets the program write what "dml" refuses.
    loose = forklite.load(base, policy="trusted").head.executescript(
        "CREATE VIEW counted AS SELECT total_changes() AS n;"
        "CREATE TRIGGER counts AFTER INSERT ON t BEGIN SELECT total_changes(); END;"
    )
    view, trigger = "SELECT n FROM counted", "INSERT INTO t VALUES (2)"
    assert loose.query(view) == [(0,)]
    assert loose.execute(trigger).query("SELECT v FROM t") == [(1,), (2,)]
    state = tmp_path / "state.db"
    loose.save(state)
    # As the state, and as the base, where a reset goes.
    as_the_state, as_the_base = Environment.restore(state, base), Environment.restore(base, state)
    as_the_base.reset()
    for episode in (as_the_state, as_the_base):
        assert episode.sql("SELECT v FROM t") == [(1,)]
        for statement in (view, trigger):
            with pytest.raises(forklite.SqliteError, match="not authorized"):
                episode.sql(statement)
        with pytest.raises(forklite.SqliteError, match="not authorized"):
            episode.sql("DROP VIEW counted")


# ---------------------------------------------------------------------------
# Files that are not what they should be, and pairs that are no pair.


def test_an_error_names_the_file_it_is_about(files, tmp_path):
    state, base, _ = files
    text, cut, log = tmp_path / "text.db", tmp_path / "cut.db", tmp_path / "log.db"
    text.write_text("no database " * 20)
    cut.write_bytes(base.read_bytes()[:-4096])
    made(log, "CREATE TABLE t(v)", "journal_mode=WAL")
    bad = [
        (tmp_path / "missing.db", FileNotFoundError, None),
        (tmp_path, OSError, None),
        (text, forklite.InvalidImageError, "not a SQLite database"),
        (cut, forklite.InvalidImageError, "shorter"),
        (log, forklite.InvalidImageError, "WAL"),
    ]
    for path, error, why in bad:
        with pytest.raises(error, match=why) as about_the_state:
            Environment.restore(path, base)
        with pytest.raises(error, match=why) as about_the_base:
            Environment.restore(state, path)
        with pytest.raises(error, match=why) as about_both:
            Environment.restore(path, path)
        for raised, which in (
            (about_the_state, "state"),
            (about_the_base, "base"),
            (about_both, "state"),
        ):
            assert str(raised.value).startswith(f"the {which}, {str(path)!r}: "), raised.value


def test_a_base_is_a_path_and_not_a_digest_nor_a_snapshot(files):
    state, base, first = files
    digest = hashlib.sha256(base.read_bytes()).hexdigest()
    with pytest.raises(FileNotFoundError, match=f"the base, '{digest}'"):
        Environment.restore(state, digest)
    for wrong in (None, base.read_bytes(), first.environment.base, first.environment):
        with pytest.raises(TypeError):
            Environment.restore(state, wrong)
        with pytest.raises(TypeError):
            Environment.restore(wrong, base)
    with pytest.raises(TypeError):
        Environment.restore(state)


def test_an_image_of_a_catalog_is_given_by_its_path(files, tmp_path):
    state, base, first = files
    catalog = Catalog(tmp_path / "images")
    catalog.put("base", first.environment.base)
    catalog.put("state", first.checkpoint())
    kept = catalog.get("base")
    # A digest that was kept says of a file whether it is that image.
    assert hashlib.sha256(Path(kept.path).read_bytes()).hexdigest() == kept.sha256
    assert hashlib.sha256(base.read_bytes()).hexdigest() == kept.sha256
    assert hashlib.sha256(state.read_bytes()).hexdigest() != kept.sha256
    episode = Environment.restore(catalog.get("state").path, kept.path)
    assert at(episode) == at(first) and plain(episode.diff()) == plain(first.diff())
    with pytest.raises(TypeError):
        Environment.restore(state, kept)


def test_a_file_of_no_bytes_is_an_empty_database(files, tmp_path):
    state, base, _ = files
    empty = tmp_path / "empty.db"
    empty.write_bytes(b"")
    episode = Environment.restore(state, empty)
    assert len(episode.diff().schema_added) == len(at(episode)["sqlite_schema"])
    episode.reset()
    assert at(episode) == {"sqlite_schema": []}
    assert at(Environment.restore(empty, base)) == {"sqlite_schema": []}


def test_two_encodings_are_restored_and_the_diff_raises(tmp_path):
    wide = made(tmp_path / "wide.db", BASE, "encoding='UTF-16le'")
    narrow = made(tmp_path / "narrow.db", BASE + "DELETE FROM users WHERE id = 1;")
    for state, base in ((wide, narrow), (narrow, wide)):
        episode = Environment.restore(state, base)
        here = episode.checkpoint()
        with pytest.raises(forklite.SqliteError, match="same text encoding"):
            episode.diff()
        # The rest works, on connections that serve the one and the other.
        for n in range(3):
            assert at(episode) == of_the_file(state)
            episode.sql("INSERT INTO users(id, name) VALUES (9, ?)", ("Gr\u00fc\u00dfe",))
            found = episode.sql("SELECT id FROM users WHERE name = ?", ("Gr\u00fc\u00dfe",))
            assert found == [(9,)], n
            episode.reset()
            assert at(episode) == of_the_file(base)
            assert episode.diff().is_empty
            episode.sql("UPDATE users SET name = 'x' WHERE name = 'Grace'")
            assert episode.sql("SELECT id FROM users WHERE name = 'x'") == [(2,)]
            episode.rewind(here)


@pytest.mark.parametrize("of_the_state, of_the_base", [(1024, 8192), (8192, 1024), (65536, 512)])
def test_two_page_sizes_are_no_obstacle(tmp_path, of_the_state, of_the_base):
    more = "INSERT INTO users(id, name) VALUES (7, 'Ada'); DELETE FROM stock WHERE n = 9;"
    state = made(tmp_path / "state.db", BASE + more, f"page_size={of_the_state}")
    base = made(tmp_path / "base.db", BASE, f"page_size={of_the_base}")
    episode = Environment.restore(state, base)
    here = episode.checkpoint()
    assert here.sqlite_page_size == of_the_state
    assert episode.environment.base.sqlite_page_size == of_the_base
    for _ in range(3):
        assert at(episode) == of_the_file(state)
        assert plain(episode.diff()) == (
            [],
            [],
            [
                ("stock", ("shop", "item"), ("shop", "item", "n"), (("south", "nail"),), [], []),
                (
                    "users",
                    ("rowid",),
                    ("id", "name", "score", "seal"),
                    (),
                    [((7,), (7, "Ada", None, None))],
                    [],
                ),
            ],
        )
        episode.sql("UPDATE users SET score = 1")
        assert episode.sql("SELECT count(*) FROM users WHERE score = 1") == [(4,)]
        episode.reset()
        assert at(episode) == of_the_file(base)
        episode.sql("DELETE FROM users WHERE id = 1")
        assert episode.sql("SELECT count(*) FROM users") == [(2,)]
        episode.rewind(here)


def test_equal_files_have_no_diff_and_share_no_page(files, tmp_path):
    state, _, _ = files
    copy = tmp_path / "copy.db"
    copy.write_bytes(state.read_bytes())
    # Two files, and one file given twice.
    for base in (copy, state):
        episode = Environment.restore(state, base)
        here = episode.checkpoint()
        assert episode.diff().is_empty
        assert not here.same_as(episode.environment.base)
        assert episode.stats()["pages_changed"] == here.page_count > 3
        episode.reset()
        assert episode.stats()["pages_changed"] == 0


def test_two_files_that_are_swapped_have_the_diff_of_the_way_back(files):
    state, base, _ = files
    episode = Environment.restore(base, state)
    assert at(episode) == of_the_file(base)
    back = Environment.load(state).base.diff(forklite.load(base).head)
    assert plain(episode.diff()) == plain(back) != plain(Environment.restore(state, base).diff())
    episode.reset()
    assert at(episode) == of_the_file(state)


def test_a_state_that_was_not_made_from_the_base_has_an_exact_diff(tmp_path):
    base = made(
        tmp_path / "base.db",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, 'a'), (2, 'b');"
        "CREATE TABLE gone(x)",
    )
    # Made by itself, with another history and other pages for its tables.
    state = made(
        tmp_path / "state.db",
        "CREATE TABLE other(y); INSERT INTO other VALUES (5);"
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (3, 'c'), (2, 2), (1, 'a')",
    )
    episode = Environment.restore(state, base)
    assert plain(episode.diff()) == (
        [("table", "gone", "gone", "CREATE TABLE gone(x)")],
        [("table", "other", "other", "CREATE TABLE other(y)")],
        [
            ("other", ("rowid",), ("y",), (), [((1,), (5,))], []),
            ("t", ("rowid",), ("id", "v"), (), [((3,), (3, "c"))], [((2,), (2, 2))]),
        ],
    )


PAGES = """
import gc
import sys

import forklite
from forklite.env import Environment

def live():
    gc.collect()
    return forklite.Database(pool_size=0).stats()["live_pages"]

assert live() == 0
episode = Environment.restore("state.db", "base.db")
env = episode.environment
both = episode.checkpoint().page_count + env.base.page_count
assert live() == both, (live(), both)
assert episode.stats()["pages_changed"] == episode.checkpoint().page_count
# The state goes with the last who has it, and the base with the environment.
episode.reset()
assert live() == env.base.page_count
del episode, env
assert live() == 0
"""


def test_what_is_in_memory_is_the_two_images_and_no_third(files):
    # The count is of the whole process, so it is asked in one of its own.
    done = subprocess.run(
        [sys.executable, "-c", PAGES],
        cwd=files[0].parent,
        capture_output=True,
        text=True,
        timeout=300,
    )
    assert done.returncode == 0, done.stdout + done.stderr
