"""An episode sees what it would see alone, on a copy of its own.

Each episode has a twin: a `sqlite3` connection of the standard library that
holds a whole copy of the base, made with the backup API. What the episode
runs the twin runs, a checkpoint is a copy of the twin, and after every step
the rows and the schema of the two are the same. The histories are drawn by
hypothesis, so one that fails is made small.

The twin runs the SQLite that Python ships, which is not the version this
package bundles. So outcomes and contents are compared, never error text.
"""

import dis
import gc
import inspect
import queue
import sqlite3
import subprocess
import sys
import textwrap
import threading
import time

import pytest
from hypothesis import Phase, given, settings
from hypothesis import strategies as st

import forklite
from forklite.env import Environment, Episode

TABLE = "CREATE TABLE {}(id INTEGER PRIMARY KEY, k INTEGER, u INTEGER UNIQUE, v INTEGER, pad TEXT)"
ROWS = 30


def image():
    conn = sqlite3.connect(":memory:", isolation_level=None)
    for name in ("t0", "t1"):
        conn.execute(TABLE.format(name))
        conn.executemany(
            f"INSERT INTO {name}(k, u, v, pad) VALUES (?, ?, ?, ?)",
            [(n % 7, n, n * 3, "p" * (n % 5)) for n in range(1, ROWS + 1)],
        )
    data = conn.serialize()
    conn.close()
    return data


IMAGE = image()
PRESETS = ["read_only", "dml", "dml_ddl"]
# What a statement of each kind needs from the policy. A statement that is
# "refused" is refused by every preset, as a stock database would run it,
# and one that is "broken" is not SQL that runs anywhere.
ALLOWED = {
    "read_only": {"read"},
    "dml": {"read", "write"},
    "dml_ddl": {"read", "write", "schema"},
}
# Seconds of work, and an end: under no deadline it fails a test, where a
# statement with no end would hang it.
TOO_LONG = (
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 60000000) "
    "SELECT count(*) FROM c"
)


# ---------------------------------------------------------------------------
# The oracle: a stock database, and a diff applied to one.


def quoted(name):
    return '"' + name.replace('"', '""') + '"'


def stock(data=IMAGE):
    conn = sqlite3.connect(":memory:", isolation_level=None, check_same_thread=False)
    conn.deserialize(data)
    return conn


def deep_copy(twin):
    copy = sqlite3.connect(":memory:", isolation_level=None, check_same_thread=False)
    twin.backup(copy)
    return copy


SCHEMA = "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name"


def dump(query):
    """The schema, and every row of every table with its rowid. `query`
    returns the rows of a statement."""
    schema = [tuple(row) for row in query(SCHEMA)]
    out = {"sqlite_schema": schema}
    for kind, name, _, _ in schema:
        if kind == "table":
            rows = query(f"SELECT rowid, * FROM {quoted(name)} ORDER BY 1")
            out[name] = [tuple(row) for row in rows]
    return out


def twin_dump(twin):
    return dump(lambda sql: twin.execute(sql).fetchall())


def at(episode):
    """What the snapshot an episode is at holds. It does not move it."""
    return dump(episode.checkpoint().query)


def assert_pages(episode, changed):
    """Every page that differs from the base is among the `changed`, and no
    more are than the snapshot has. The contents say no more than that: a
    page can be copied and hold what it held."""
    here, base = episode.checkpoint(), episode.environment.base
    if here.same_as(base):
        assert changed == 0
        return
    ours, theirs = here.to_bytes(), base.to_bytes()
    at_least = sum(
        ours[start : start + 4096] != theirs[start : start + 4096]
        for start in range(0, len(ours), 4096)
    )
    assert at_least <= changed <= here.page_count


def apply(conn, diff):
    """Makes `conn`, a stock database that holds what the first snapshot of
    `diff` held, hold what the second held. As in test_diff.py, without the
    triggers and the views these databases do not have."""
    gone = {(row.kind, row.name) for row in diff.schema_removed}
    had = conn.execute(
        "SELECT type, name, sql FROM sqlite_schema WHERE type = 'index' AND sql IS NOT NULL"
    ).fetchall()
    for row in diff.schema_removed:
        if row.kind == "table":
            conn.execute(f"DROP TABLE {quoted(row.name)}")
        elif row.kind == "index" and row.sql is not None:
            conn.execute(f"DROP INDEX IF EXISTS {quoted(row.name)}")
    for row in diff.schema_added:
        if row.kind == "table":
            conn.execute(row.sql)
    for table in diff.tables:
        name = quoted(table.name)
        found = " AND ".join(f"{quoted(k)} = ?" for k in table.key)
        for key in [*table.deleted, *(row.key for row in table.updated)]:
            taken = conn.execute(f"DELETE FROM {name} WHERE {found}", key).rowcount
            assert taken == 1, f"{table.name}: {taken} rows have the key {key}"
        own = [k for k in table.key if k not in table.columns]
        into = ", ".join(quoted(column) for column in [*own, *table.columns])
        marks = ", ".join("?" * (len(own) + len(table.columns)))
        for row in [*table.inserted, *table.updated]:
            key = row.key if own else ()
            conn.execute(f"INSERT INTO {name}({into}) VALUES ({marks})", key + row.values)
    wanted = [sql for kind, name, sql in had if (kind, name) not in gone]
    wanted += [row.sql for row in diff.schema_added if row.kind == "index" and row.sql]
    later = []
    for sql in wanted:
        # An index of a table that was not made again is there already.
        try:
            conn.execute(sql)
        except sqlite3.Error:
            later.append(sql)
    there = {sql for (sql,) in conn.execute("SELECT sql FROM sqlite_schema")}
    for sql in later:
        assert sql in there, f"could not make `{sql}`"


# ---------------------------------------------------------------------------
# Random histories.

TABLES = st.sampled_from(["t0", "t1"])
SMALL = st.integers(min_value=0, max_value=60)
# The rows a statement touches: those whose id leaves this rest.
SOME = st.tuples(st.integers(min_value=2, max_value=5), st.integers(min_value=0, max_value=4))
PADS = st.sampled_from(["", "x", "y" * 40, "z" * 5_000])


def of(kind, quiet=False):
    """Wraps what a strategy draws, SQL and its parameters, with its kind.
    A quiet statement does nothing, and asks nothing of the policy, when
    what it names is there already or is not there."""
    return lambda drawn: (drawn[0], drawn[1], kind, quiet)


# One statement with its parameters. It may fail; the twin must fail too.
STATEMENTS = st.one_of(
    st.builds(
        # `u` is unique and drawn from few values: many of these fail.
        lambda t, row: (f"INSERT INTO {t}(k, u, v, pad) VALUES (?, ?, ?, ?)", row),
        TABLES,
        st.tuples(SMALL, SMALL, SMALL, PADS),
    ).map(of("write")),
    st.builds(
        lambda t, row: (f"INSERT INTO {t}(k, u, v) VALUES (?, ?, ?) RETURNING id, u", row),
        TABLES,
        st.tuples(SMALL, st.integers(min_value=100, max_value=10**9), SMALL),
    ).map(of("write")),
    st.builds(
        lambda t, by, some: (f"UPDATE {t} SET v = v + ? WHERE id % ? = ?", (by, *some)),
        TABLES,
        SMALL,
        SOME,
    ).map(of("write")),
    # Changes some rows and then hits the unique index.
    st.builds(
        lambda t, u, some: (f"UPDATE {t} SET u = ? WHERE id % ? = ?", (u, *some)),
        TABLES,
        SMALL,
        SOME,
    ).map(of("write")),
    st.builds(
        lambda t, pad, some: (f"UPDATE {t} SET pad = ? WHERE id % ? = ?", (pad, *some)),
        TABLES,
        PADS,
        SOME,
    ).map(of("write")),
    st.builds(lambda t, some: (f"DELETE FROM {t} WHERE id % ? = ?", some), TABLES, SOME).map(
        of("write")
    ),
    st.builds(
        lambda t, some: (f"SELECT id, k, u, v FROM {t} WHERE id % ? = ? ORDER BY id", some),
        TABLES,
        SOME,
    ).map(of("read")),
    st.builds(
        lambda t: (f"SELECT count(*), sum(v), max(u), sum(length(pad)) FROM {t}", ()), TABLES
    ).map(of("read")),
    st.just(
        ("SELECT a.id, b.id FROM t0 a JOIN t1 b ON a.k = b.k ORDER BY 1, 2 LIMIT 20", ())
    ).map(of("read")),
    st.sampled_from(
        [
            "ALTER TABLE t0 ADD COLUMN extra INTEGER DEFAULT 7",
            "ALTER TABLE t1 ADD COLUMN more TEXT",
            "CREATE INDEX i0_v ON t0(v, k)",
            "DROP INDEX i0_v",
            "DROP TABLE t1",
            TABLE.format("t1"),
            TABLE.format("t2"),
            "DROP TABLE t2",
        ]
    ).map(lambda sql: (sql, (), "schema", False)),
    st.sampled_from(
        [
            "CREATE TABLE IF NOT EXISTS t2(id INTEGER PRIMARY KEY, v)",
            "DROP TABLE IF EXISTS t2",
            "CREATE INDEX IF NOT EXISTS i1_k ON t1(k)",
            "DROP INDEX IF EXISTS i1_k",
        ]
    ).map(lambda sql: (sql, (), "schema", True)),
    st.sampled_from(
        [
            "BEGIN",
            "COMMIT",
            "ROLLBACK",
            "SAVEPOINT s",
            "PRAGMA journal_mode = WAL",
            "CREATE TEMP TABLE scratch(a)",
            "ATTACH DATABASE ':memory:' AS other",
        ]
    ).map(lambda sql: (sql, (), "refused", False)),
    st.sampled_from(["SELEC", "SELECT * FROM missing", "SELECT 1; SELECT 2", "", "-- nothing"]).map(
        lambda sql: (sql, (), "broken", False)
    ),
)

NODES = st.integers(min_value=0, max_value=2**16)
SQL = st.tuples(st.just("sql"), STATEMENTS)
# What an episode does. A node is the number of a checkpoint, reduced to the
# checkpoints there are.
OPS = st.one_of(
    SQL,
    SQL,
    SQL,
    st.tuples(st.just("checkpoint"), st.none()),
    st.tuples(st.just("rewind"), NODES),
    st.tuples(st.just("reset"), st.none()),
    st.tuples(st.just("diff"), st.none()),
)


class Player:
    """One episode and its twin. `kept` is the checkpoints taken so far, each
    with a copy of the twin as it was; the first is the base."""

    def __init__(self, episode, kept):
        self.episode = episode
        self.policy = episode.environment.database.policy
        self.kept = kept
        self.base_twin = kept[0][1]
        self.twin = deep_copy(self.base_twin)
        self.ran = self.refused = 0

    def step(self, op, arg):
        episode = self.episode
        if op == "sql":
            self.statement(*arg)
        elif op == "checkpoint":
            self.kept.append((episode.checkpoint(), deep_copy(self.twin)))
        elif op == "rewind":
            snapshot, twin = self.kept[arg % len(self.kept)]
            assert episode.rewind(snapshot) is None
            assert episode.checkpoint().same_as(snapshot)
            self.twin = deep_copy(twin)
        elif op == "reset":
            assert episode.reset() is None
            assert episode.checkpoint().same_as(episode.environment.base)
            self.twin = deep_copy(self.base_twin)
        else:
            self.diff()
        assert at(episode) == twin_dump(self.twin), (op, arg)
        stats = episode.stats()
        assert (stats["statements"], stats["refused"]) == (self.ran, self.refused), (op, arg)
        assert_pages(episode, stats["pages_changed"])

    def statement(self, sql, params, kind, quiet):
        episode = self.episode
        before = episode.checkpoint()
        self.ran += 1
        if kind not in ALLOWED[self.policy]:
            try:
                rows = episode.sql(sql, params)
            except forklite.SqliteError as error:
                self.refused += error.code == sqlite3.SQLITE_AUTH
                if kind != "broken" and error.code != sqlite3.SQLITE_AUTH:
                    # Not refused, then: SQLite found it wrong before it asked
                    # the policy, as it does of an index that is not there.
                    # So it is wrong for the twin as well.
                    assert kind != "refused", (sql, str(error))
                    with pytest.raises(sqlite3.Error):
                        deep_copy(self.twin).execute(sql, params)
            else:
                assert quiet and rows == [], f"`{sql}` ran under {self.policy}"
            assert episode.checkpoint().same_as(before), sql
            return
        try:
            expected = self.twin.execute(sql, params).fetchall()
        except sqlite3.Error:
            with pytest.raises(forklite.SqliteError):
                episode.sql(sql, params)
            assert episode.checkpoint().same_as(before), sql
            return
        assert episode.sql(sql, params) == expected, sql
        if kind == "read":
            assert episode.checkpoint().same_as(before), sql

    def diff(self):
        """The diff of the episode, applied to a copy of the base, gives what
        the episode is at."""
        diff = self.episode.diff()
        copy = deep_copy(self.base_twin)
        apply(copy, diff)
        wanted = twin_dump(self.twin)
        assert twin_dump(copy) == wanted
        assert diff.is_empty == (wanted == twin_dump(self.base_twin))
        copy.close()


def opened(policy, **options):
    env = Environment.loads(IMAGE, policy=policy, **options)
    return env, [(env.base, stock())]


@pytest.mark.parametrize("policy", PRESETS)
@settings(max_examples=120, deadline=None)
@given(history=st.lists(OPS, min_size=1, max_size=20))
def test_an_episode_sees_what_its_twin_sees_after_every_step(policy, history):
    env, kept = opened(policy)
    player = Player(env.episode(), kept)
    for op, arg in history:
        player.step(op, arg)
    player.diff()
    player.episode.reset()
    assert at(player.episode) == twin_dump(player.base_twin)
    assert player.episode.diff().is_empty
    # No checkpoint changed after it was taken, and neither did the base.
    for snapshot, twin in kept:
        assert dump(snapshot.query) == twin_dump(twin)
    assert env.base.same_as(kept[0][0])


@pytest.mark.parametrize("policy", PRESETS)
@settings(max_examples=120, deadline=None)
@given(history=st.lists(st.tuples(NODES, OPS), min_size=1, max_size=24))
def test_episodes_taken_in_turns_each_see_what_their_twins_see(policy, history):
    # One thread takes a step of one episode and then a step of another, in
    # an order that is drawn, so every interleaving of the steps can be. The
    # checkpoints are shared: an episode is rewound to one another took.
    env, kept = opened(policy)
    players = [Player(env.episode(), kept) for _ in range(4)]
    for which, (op, arg) in history:
        player = players[which % len(players)]
        others = [(other, other.episode.checkpoint()) for other in players if other is not player]
        player.step(op, arg)
        for other, was in others:
            assert other.episode.checkpoint().same_as(was)
    for player in players:
        assert at(player.episode) == twin_dump(player.twin)
        player.diff()
    for snapshot, twin in kept:
        assert dump(snapshot.query) == twin_dump(twin)


def alone(policy, history):
    """What an episode is at after `history`, with no other episode."""
    env, kept = opened(policy)
    player = Player(env.episode(), kept)
    for op, arg in history:
        player.step(op, arg)
    return at(player.episode)


# The connections the database keeps and the threads asked for: as many
# threads as connections, no pool and so one thread, more threads than
# connections, and no pool under four threads.
POOLS = [(16, None), (0, None), (2, 6), (0, 4)]
# Every phase but the one that makes a failing example small. What fails
# between threads fails in another place each time it is run again, and
# hypothesis then spends minutes on it: a planted defect that shared one
# episode between the calls took three minutes to fail, and five another
# time. The test of the episodes taken in turns is the one that shrinks.
AS_DRAWN = [Phase.explicit, Phase.reuse, Phase.generate]


@pytest.mark.parametrize("policy", ["dml", "dml_ddl"])
@pytest.mark.parametrize(("pool_size", "workers"), POOLS)
@settings(max_examples=25, deadline=None, phases=AS_DRAWN)
@given(histories=st.lists(st.lists(OPS, max_size=12), min_size=2, max_size=6))
def test_episodes_run_at_once_each_see_what_they_see_alone(policy, pool_size, workers, histories):
    env = Environment.loads(IMAGE, policy=policy, pool_size=pool_size)
    gc.collect()
    before = env.database.stats()
    pending = queue.SimpleQueue()
    for number, history in enumerate(histories):
        pending.put((number, history))

    def task(episode):
        number, history = pending.get_nowait()
        # A twin of its own: nothing here is shared between two threads.
        player = Player(episode, [(env.base, stock())])
        for op, arg in history:
            player.step(op, arg)
        return number, at(episode)

    results = env.run(task, len(histories), workers)
    assert sorted(number for number, _ in results) == list(range(len(histories)))
    del task
    gc.collect()
    after = env.database.stats()
    # Nothing an episode made is left: the pages are those of the base, no
    # fork is alive and the pool holds no more than it is for.
    assert after["live_pages"] == before["live_pages"]
    assert after["live_forks"] == before["live_forks"]
    assert after["pooled_connections"] <= pool_size
    assert after["pool_discarded"] == 0
    for number, seen in results:
        assert seen == alone(policy, histories[number]), number


# ---------------------------------------------------------------------------
# What an environment is made of.


def said(db):
    return db.pool_size, db.policy, db.deadline, db.quota_pages


def ways_to_open(tmp_path):
    path = tmp_path / "base.db"
    path.write_bytes(IMAGE)
    return [
        ("load", lambda **options: Environment.load(path, **options)),
        ("load, by a str", lambda **options: Environment.load(str(path), **options)),
        ("loads", lambda **options: Environment.loads(IMAGE, **options)),
    ]


def test_an_environment_of_a_database_takes_it_as_it_is():
    # No default of the environment is applied to a database it is handed.
    plain = forklite.loads(IMAGE)
    env = Environment(plain)
    assert env.database is plain
    assert said(env.database) == (16, "dml_ddl", None, None)
    episode = env.episode()
    # No quota and the policy that changes the schema: both of these run.
    episode.sql("CREATE TABLE made(a)")
    episode.sql("SAVEPOINT s")
    told = forklite.loads(IMAGE, pool_size=3, policy="read_only", deadline=2.5, quota_pages=99)
    assert said(Environment(told).database) == (3, "read_only", 2.5, 99)


def test_an_environment_that_opens_its_database_gives_it_a_deadline_a_policy_and_a_quota(
    tmp_path,
):
    for name, open_ in ways_to_open(tmp_path):
        env = open_()
        assert type(env) is Environment, name
        assert said(env.database) == (16, "dml", 30.0, 16_384), name
        assert at(env.episode()) == twin_dump(stock()), name
        # Each of them unless told, `None` among what it is told.
        told = open_(pool_size=3, policy="dml_ddl", deadline=1.5, quota_pages=100)
        assert said(told.database) == (3, "dml_ddl", 1.5, 100), name
        none = open_(policy="read_only", deadline=None, quota_pages=None)
        assert said(none.database) == (16, "read_only", None, None), name
        # The limits on what a statement returns reach the database too.
        few = open_(max_rows=2).episode()
        assert few.sql("SELECT id FROM t0 LIMIT 2") == [(1,), (2,)], name
        with pytest.raises(forklite.LimitError):
            few.sql("SELECT id FROM t0 LIMIT 3")
        short = open_(max_bytes=20).episode()
        with pytest.raises(forklite.LimitError):
            short.sql("SELECT pad FROM t0")
        for option in ("cache_pages", "lookaside"):
            with pytest.raises(TypeError):
                open_(**{option: "no"})
        with pytest.raises(TypeError):
            open_(unknown=1)


def test_a_subclass_opens_an_environment_of_its_own_class(tmp_path):
    class Named(Environment):
        """Has something of its own, so it is told from its parent."""

        __slots__ = ("name",)

    path = tmp_path / "base.db"
    path.write_bytes(IMAGE)
    for env in (Named.load(path), Named.loads(IMAGE)):
        assert type(env) is Named
        env.name = "mine"
        assert env.episode().environment is env
    assert type(Environment.loads(IMAGE)) is Environment


def keywords(callable_):
    return {
        parameter.name: parameter.default
        for parameter in inspect.signature(callable_).parameters.values()
        if parameter.kind is inspect.Parameter.KEYWORD_ONLY
    }


def test_an_environment_opens_a_database_with_the_options_the_package_opens_one_with():
    # The same options in the same order. Only three of them have another
    # value when nothing is said.
    for ours, theirs in ((Environment.load, forklite.load), (Environment.loads, forklite.loads)):
        mine, packages = keywords(ours), keywords(theirs)
        assert list(mine) == list(packages)
        # The extension does not say what two of its options are when
        # nothing is said. They are held below, by what they do.
        unsaid = {name for name, value in packages.items() if value is ...}
        assert unsaid == {"max_rows", "max_bytes"}
        other = {
            name: value
            for name, value in mine.items()
            if name not in unsaid and value != packages[name]
        }
        assert other == {"policy": "dml", "deadline": 30.0, "quota_pages": 16_384}


COUNT_TO = (
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < ?) SELECT n FROM c"
)


def limits(run):
    """What a database says when a statement returns a row too many, and a
    byte too many. The limits are in the words."""
    said = []
    for sql, params in (
        (COUNT_TO, (1_000_001,)),
        ("SELECT zeroblob(?), zeroblob(?)", (2**25 - 8, 2**25 - 7)),
    ):
        with pytest.raises(forklite.LimitError) as over:
            run(sql, params)
        said.append(str(over.value))
    return said


def test_an_environment_hands_over_as_much_as_the_package_does_when_nothing_is_said(tmp_path):
    packages = limits(forklite.loads(IMAGE).head.query)
    assert "1000000 rows" in packages[0] and "67108864 bytes" in packages[1]
    for name, open_ in ways_to_open(tmp_path)[1:]:
        assert limits(open_().episode().sql) == packages, name
        assert len(open_().episode().sql(COUNT_TO, (1_000_000,))) == 1_000_000, name


def test_a_database_under_trusted_is_refused(tmp_path):
    with pytest.raises(ValueError, match="trusted"):
        Environment(forklite.loads(IMAGE, policy="trusted"))
    with pytest.raises(ValueError, match="trusted"):
        Environment(forklite.Database(policy="trusted"))
    for name, open_ in ways_to_open(tmp_path):
        with pytest.raises(ValueError, match="trusted"):
            open_(policy="trusted")
        # A name that is no policy is refused as the package refuses it.
        with pytest.raises(ValueError):
            open_(policy="anything")
    for policy in PRESETS:
        assert Environment(forklite.loads(IMAGE, policy=policy)).database.policy == policy


def test_the_base_is_the_head_as_it_was_unless_another_is_given():
    db = forklite.loads(IMAGE, policy="dml")
    head = db.head
    env = Environment(db)
    assert env.base.same_as(head)
    # The base does not follow the head.
    moved = head.execute("DELETE FROM t0")
    db.promote(moved)
    assert env.base.same_as(head) and not env.base.same_as(db.head)
    assert env.episode().sql("SELECT count(*) FROM t0") == [(ROWS,)]
    # A base that is given: any snapshot of the database, the head or not.
    other = head.execute("DELETE FROM t1 WHERE id > 5")
    given_one = Environment(db, other)
    assert given_one.base.same_as(other)
    episode = given_one.episode()
    assert episode.sql("SELECT count(*) FROM t1") == [(5,)]
    assert episode.diff().is_empty
    assert Environment(db, base=db.head).base.same_as(moved)
    assert Environment(db, None).base.same_as(moved)


def derived(db):
    """A snapshot from every way there is to come by one."""
    head = db.head
    tx = head.begin()
    tx.execute("DELETE FROM t0 WHERE id = 1")
    committed = tx.commit()
    with head.begin() as block:
        block.execute("DELETE FROM t0 WHERE id = 2")
    with head.fork() as fork:
        fork.execute("DELETE FROM t0 WHERE id = 3")
        forked = fork.snapshot()
    with db.fork() as fork:
        of_the_database = fork.snapshot()
    env = Environment(db)
    episode = env.episode()
    episode.sql("DELETE FROM t0 WHERE id = 4")
    return {
        "the head": head,
        "a statement": head.execute("DELETE FROM t0 WHERE id = 5"),
        "many statements": head.executemany("DELETE FROM t0 WHERE id = ?", [(6,), (7,)]),
        "a script": head.executescript("DELETE FROM t0 WHERE id = 8;"),
        "a commit": committed,
        "a transaction": tx.snapshot,
        "a block": block.snapshot,
        "a fork": forked,
        "a fork of the database": of_the_database,
        "a checkpoint": episode.checkpoint(),
        "a base": env.base,
    }


def test_an_episode_is_rewound_to_any_snapshot_of_its_database_and_to_no_other():
    ours = forklite.loads(IMAGE, policy="dml")
    theirs = forklite.loads(IMAGE, policy="dml")
    env = Environment(ours)
    episode = env.episode()
    episode.sql("DELETE FROM t1")
    here = episode.checkpoint()
    own, foreign = derived(ours), derived(theirs)
    assert len(own) == len(foreign) == 11
    for name, snapshot in foreign.items():
        with pytest.raises(ValueError, match="another database"):
            episode.rewind(snapshot)
        assert episode.checkpoint().same_as(here), name
        with pytest.raises(ValueError, match="another database"):
            Environment(ours, snapshot)
        with pytest.raises(ValueError, match="another database"):
            Environment(ours, base=snapshot)
    for name, snapshot in own.items():
        # It is the database that is asked, not where the snapshot came
        # from: none of these descends from where the episode is.
        episode.rewind(snapshot)
        assert episode.checkpoint().same_as(snapshot), name
        assert at(episode) == dump(snapshot.query), name
        assert Environment(ours, snapshot).base.same_as(snapshot), name
    # What another database promoted is of that database, and is refused
    # here like any other of its snapshots.
    promoted = theirs.promote(own["a statement"])
    episode.rewind(here)
    with pytest.raises(ValueError, match="another database"):
        episode.rewind(promoted)
    assert episode.checkpoint().same_as(here)


def test_two_episodes_start_at_the_base_and_share_nothing_after():
    env = Environment.loads(IMAGE)
    one, other = env.episode(), env.episode()
    assert type(one) is Episode and one is not other
    assert one.environment is env and other.environment is env
    assert one.checkpoint().same_as(env.base) and other.checkpoint().same_as(env.base)
    assert one.sql("DELETE FROM t0 WHERE id <= 10 RETURNING id") == [(n,) for n in range(1, 11)]
    assert one.sql("SELECT count(*) FROM t0") == [(ROWS - 10,)]
    assert other.sql("SELECT count(*) FROM t0") == [(ROWS,)]
    assert other.checkpoint().same_as(env.base)
    assert env.episode().sql("SELECT count(*) FROM t0") == [(ROWS,)]
    assert Episode(env).sql("SELECT count(*) FROM t0") == [(ROWS,)]
    # The head of the database is not what an episode moves.
    assert env.database.head.same_as(env.base)


def test_a_statement_that_reads_leaves_the_episode_at_the_same_snapshot():
    env = Environment.loads(IMAGE, policy="read_only")
    episode = env.episode()
    # The first statement opens the connection that serves the others.
    assert episode.sql("SELECT 1") == [(1,)]
    gc.collect()
    before = env.database.stats()
    for _ in range(50):
        assert episode.sql("SELECT count(*) FROM t0 WHERE id > ?", (10,)) == [(ROWS - 10,)]
        assert episode.sql("SELECT v FROM t1 WHERE id = :id", {"id": 2}) == [(6,)]
        assert episode.checkpoint().same_as(env.base)
    gc.collect()
    after = env.database.stats()
    # A hundred statements made no version: not a page and not a node more.
    assert (after["live_pages"], after["live_nodes"]) == (
        before["live_pages"],
        before["live_nodes"],
    )
    # And a write that changes no row is no version either.
    writer = Environment.loads(IMAGE).episode()
    assert writer.sql("UPDATE t0 SET v = 0 WHERE id < 0") == []
    assert writer.checkpoint().same_as(writer.environment.base)


SQLITE_CODES = {
    "error": sqlite3.SQLITE_ERROR,
    "constraint": sqlite3.SQLITE_CONSTRAINT,
    "refused": sqlite3.SQLITE_AUTH,
    "out of time": sqlite3.SQLITE_INTERRUPT,
    "over the quota": sqlite3.SQLITE_FULL,
}
# Two hundred rows of a page each, where the quota of the test is 64 pages.
TOO_MUCH = (
    "INSERT INTO t0(pad) SELECT hex(zeroblob(2000)) FROM "
    "(WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 200) "
    "SELECT n FROM c)"
)
# A statement that fails, its parameters, and how: the result code of
# SQLite, or `None` for an error SQLite did not report, or the class of an
# error that is not SQLite's.
FAILING = [
    ("SELEC", None, "error"),
    ("SELECT * FROM missing", None, "error"),
    ("INSERT INTO t0(u) VALUES (?)", (5,), "constraint"),
    # It changes rows before it reaches one that is in the way.
    ("UPDATE t0 SET u = 5 WHERE id > 20", None, "constraint"),
    ("CREATE TABLE made(a)", None, "refused"),
    ("DROP TABLE t0", None, "refused"),
    ("COMMIT", None, "refused"),
    ("ROLLBACK", None, "refused"),
    ("SAVEPOINT s", None, "refused"),
    ("PRAGMA journal_mode = WAL", None, "refused"),
    (TOO_LONG, None, "out of time"),
    (TOO_MUCH, None, "over the quota"),
    ("SELECT 1; SELECT 2", None, None),
    ("DELETE FROM t0; DELETE FROM t1", None, None),
    ("", None, None),
    # More rows than the database hands over, from a read and from a write
    # that had written them all.
    ("SELECT id FROM t0", None, forklite.LimitError),
    ("UPDATE t0 SET v = v + 1 RETURNING id", None, forklite.LimitError),
    ("DELETE FROM t0 RETURNING id", None, forklite.LimitError),
    ("SELECT 1\0", None, ValueError),
    ("DELETE FROM t0 WHERE id = :id", {"other": 1}, ValueError),
    ("DELETE FROM t0 WHERE id = ?", (object(),), TypeError),
    ("DELETE FROM t0 WHERE id = ?", 7, TypeError),
    (b"DELETE FROM t0", None, TypeError),
    (None, None, TypeError),
]


def test_a_statement_that_fails_leaves_the_episode_where_it_was():
    env = Environment.loads(IMAGE, deadline=0.3, quota_pages=64, max_rows=5)
    episode = env.episode()
    twin = stock()
    write = "UPDATE t0 SET v = v + ? WHERE id = ?"
    for number, (sql, params, how) in enumerate(FAILING):
        # Somewhere that is not the base, and not where the last one failed.
        assert episode.sql(write, (number, 1 + number)) == []
        twin.execute(write, (number, 1 + number))
        here = episode.checkpoint()
        if how is None or isinstance(how, str):
            with pytest.raises(forklite.SqliteError) as failed:
                episode.sql(sql, params)
            assert failed.value.code == (how and SQLITE_CODES[how]), sql
        else:
            with pytest.raises(how):
                episode.sql(sql, params)
        assert episode.checkpoint().same_as(here), sql
        # Read from its image: the database hands over five rows at a time.
        assert twin_dump(stock(here.to_bytes())) == twin_dump(twin), sql
    # Each of them was refused to this statement alone: the next one runs,
    # and the statement that was over the quota fits a quota that is larger.
    assert episode.sql("SELECT count(*) FROM t0") == [(ROWS,)]
    assert env.database.stats()["quota_refused"] >= 1
    roomy = Environment.loads(IMAGE, quota_pages=4_096).episode()
    assert roomy.sql(TOO_MUCH) == []
    assert roomy.sql("SELECT count(*) FROM t0") == [(ROWS + 200,)]


def test_the_diff_of_an_episode_is_from_the_base_to_where_it_is():
    db = forklite.loads(IMAGE, policy="dml")
    # A base that is not the head, so the two cannot be taken for each other.
    base = db.head.execute("DELETE FROM t1 WHERE id > 3")
    episode = Environment(db, base).episode()
    assert episode.diff().is_empty
    episode.sql("UPDATE t1 SET v = -1 WHERE id = 2")
    episode.sql("INSERT INTO t1(id, v) VALUES (50, 5)")
    diff = episode.diff()
    assert (diff.schema_removed, diff.schema_added) == ((), ())
    (table,) = diff.tables
    assert table.name == "t1" and table.deleted == ()
    assert [row.key for row in table.inserted] == [(50,)]
    assert [(row.key, row.values[3]) for row in table.updated] == [((2,), -1)]
    # A checkpoint in between is not what the diff starts at.
    middle = episode.checkpoint()
    episode.sql("DELETE FROM t1 WHERE id = 1")
    (table,) = episode.diff().tables
    assert table.deleted == ((1,),) and len(table.inserted) == len(table.updated) == 1
    episode.rewind(middle)
    (table,) = episode.diff().tables
    assert table.deleted == ()
    episode.reset()
    assert episode.diff().is_empty and episode.checkpoint().same_as(base)


def test_only_a_database_a_snapshot_and_an_environment_are_taken():
    db = forklite.loads(IMAGE)
    env = Environment(db)
    episode = env.episode()
    for wrong in (None, 42, "base.db", IMAGE, db.head, env):
        with pytest.raises(TypeError):
            Environment(wrong)
    for wrong in (42, "head", db, env, episode):
        with pytest.raises(TypeError):
            Environment(db, wrong)
        with pytest.raises(TypeError):
            episode.rewind(wrong)
    with pytest.raises(TypeError):
        episode.rewind(None)
    for wrong in (None, 42, db, db.head, episode):
        with pytest.raises(TypeError):
            Episode(wrong)
    assert episode.checkpoint().same_as(env.base)


def test_what_an_environment_and_an_episode_say_cannot_be_set():
    env = Environment.loads(IMAGE)
    episode = env.episode()
    for thing, name in ((env, "database"), (env, "base"), (episode, "environment")):
        with pytest.raises(AttributeError):
            setattr(thing, name, None)
    # Nor is there a place for a name that is misspelt.
    for thing in (env, episode):
        with pytest.raises(AttributeError):
            thing.current = env.base


# ---------------------------------------------------------------------------
# Many episodes at once.

# How long a test waits for threads that should be there. A test that has to
# fail does so after this long, and never hangs.
WAIT = 10


def meeting(env, parties, episodes=None, workers=None, wait=WAIT):
    """Runs episodes that each wait for `parties` of them to be running at
    one time. It returns if that many ran at once, and raises
    `BrokenBarrierError` if they did not within `wait` seconds."""
    barrier = threading.Barrier(parties, timeout=wait)

    def task(_episode):
        barrier.wait()

    return env.run(task, parties if episodes is None else episodes, workers)


def test_there_are_as_many_threads_as_the_database_keeps_connections():
    env = Environment.loads(IMAGE, pool_size=3)
    # Three at one time, twice over, and never four.
    assert meeting(env, 3, episodes=6) == [None] * 6
    with pytest.raises(threading.BrokenBarrierError):
        meeting(env, 4, wait=1)


def test_there_is_one_thread_when_the_database_keeps_no_connection():
    env = Environment.loads(IMAGE, pool_size=0)
    assert meeting(env, 1, episodes=3) == [None] * 3
    with pytest.raises(threading.BrokenBarrierError):
        meeting(env, 2, wait=1)
    assert env.run(lambda episode: episode.sql("SELECT count(*) FROM t0"), 3) == [[(ROWS,)]] * 3


def test_the_threads_asked_for_are_the_threads_there_are():
    # More than the pool, fewer than the pool, and with no pool.
    few = Environment.loads(IMAGE, pool_size=2)
    assert meeting(few, 5, workers=5) == [None] * 5
    with pytest.raises(threading.BrokenBarrierError):
        meeting(few, 6, workers=5, wait=1)
    many = Environment.loads(IMAGE, pool_size=8)
    assert meeting(many, 2, episodes=4, workers=2) == [None] * 4
    with pytest.raises(threading.BrokenBarrierError):
        meeting(many, 3, workers=2, wait=1)
    none = Environment.loads(IMAGE, pool_size=0)
    assert meeting(none, 4, workers=4) == [None] * 4
    assert meeting(none, 1, episodes=2, workers=1) == [None] * 2


class Numbered(Environment):
    """An environment that keeps the episodes it made, in order."""

    __slots__ = ("made",)

    def episode(self):
        made = super().episode()
        self.made.append(made)
        return made


def test_the_results_are_in_the_order_the_episodes_were_made():
    env = Numbered(forklite.loads(IMAGE, policy="dml"))
    env.made = []
    count = 8

    def task(episode):
        number = next(n for n, made in enumerate(env.made) if made is episode)
        # The later an episode was made, the sooner it is done.
        time.sleep((count - number) * 0.03)
        episode.sql("DELETE FROM t0 WHERE id <= ?", (number,))
        return number, episode.sql("SELECT count(*) FROM t0")

    results = env.run(task, count, workers=count)
    assert results == [(number, [(ROWS - number,)]) for number in range(count)]
    # An episode for each call, each of them new and none of them shared.
    assert len(env.made) == len({id(made) for made in env.made}) == count
    assert [made.sql("SELECT count(*) FROM t0") for made in env.made] == [
        [(ROWS - number,)] for number in range(count)
    ]


def test_every_call_has_a_new_episode_at_the_base():
    env = Environment.loads(IMAGE)
    seen = []

    def task(episode):
        assert type(episode) is Episode and episode.environment is env
        assert episode.checkpoint().same_as(env.base)
        seen.append(episode)
        episode.sql("DELETE FROM t0")
        return episode.sql("SELECT count(*) FROM t0")

    for workers in (None, 1, 3):
        seen.clear()
        assert env.run(task, 5, workers) == [[(0,)]] * 5
        assert len({id(episode) for episode in seen}) == 5
    assert env.run(task, 0) == [] and env.run(task, 0, 1) == []
    assert env.run(task, episodes=2, workers=2) == [[(0,)]] * 2
    assert env.episode().sql("SELECT count(*) FROM t0") == [(ROWS,)]


def test_an_error_of_a_call_is_raised_and_the_calls_not_begun_are_not_made():
    env = Environment.loads(IMAGE)
    calls = []

    class Stop(Exception):
        pass

    def task(episode):
        calls.append(episode)
        if len(calls) == 3:
            raise Stop("the third")
        return len(calls)

    with pytest.raises(Stop, match="the third"):
        env.run(task, 10, workers=1)
    assert len(calls) == 3
    # An error of SQL is an error like any other, with what it carries.
    with pytest.raises(forklite.SqliteError) as refused:
        env.run(lambda episode: episode.sql("DROP TABLE t0"), 4)
    assert refused.value.code == sqlite3.SQLITE_AUTH
    # The earliest episode that failed is the one that is heard, and the
    # calls that had begun are waited for.
    ended = []
    barrier = threading.Barrier(3, timeout=WAIT)

    def together(episode):
        number = barrier.wait()
        try:
            if number != 1:
                raise Stop(str(number))
            time.sleep(0.2)
        finally:
            ended.append(number)

    with pytest.raises(Stop):
        env.run(together, 3, workers=3)
    assert sorted(ended) == [0, 1, 2]
    # The environment is not the worse for it.
    assert env.run(lambda episode: episode.sql("SELECT count(*) FROM t0"), 2) == [[(ROWS,)]] * 2


def test_an_interrupt_of_the_calling_thread_stops_the_calls_and_waits_for_those_begun():
    # The interrupts go to the main thread, so `run` is called there, in a
    # process of its own that is ended if it does not end.
    body = """
    import _thread, itertools, sqlite3, threading
    from forklite.env import Environment

    conn = sqlite3.connect(":memory:")
    conn.execute("CREATE TABLE t(a)")
    env = Environment.loads(conn.serialize())
    begun = threading.Barrier(2, timeout=5)
    never = threading.Event()
    numbers = itertools.count()
    calls, ended = [], []

    def task(episode):
        number = next(numbers)
        calls.append(number)
        if number < 2:
            begun.wait()
            # One after the other, the second when the first call is over.
            never.wait(0.2 + 0.3 * number)
            _thread.interrupt_main()
            never.wait(0.2)
        else:
            never.wait(0.05)
        ended.append(number)

    try:
        env.run(task, 100, 2)
    except KeyboardInterrupt:
        assert sorted(ended) == sorted(calls), (calls, ended)
        assert {0, 1} <= set(ended), ended
        assert len(calls) < 100, "every call was made"
        print("interrupted")
    """
    done = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(body)],
        capture_output=True,
        text=True,
        timeout=3 * WAIT,
    )
    assert (done.returncode, done.stdout) == (0, "interrupted\n"), done.stdout + done.stderr


@pytest.mark.parametrize("kind", [RuntimeError, KeyboardInterrupt])
def test_an_error_while_the_episodes_are_made_stops_the_calls(kind, monkeypatch):
    begun, failed, waited_for = threading.Event(), threading.Event(), threading.Event()
    made, calls, ended = [], [], []

    class Failing(Environment):
        def episode(self):
            if len(made) == 4:
                assert begun.wait(WAIT)
                failed.set()
                raise kind("the fifth")
            made.append(None)
            return super().episode()

    class Waits(queue.SimpleQueue):
        """Tells when `run` waits for the calls, the error put away."""

        def get(self, *args, **options):
            if failed.is_set():
                waited_for.set()
            return super().get(*args, **options)

    def task(_episode):
        calls.append(None)
        if len(calls) == 1:
            begun.set()
            # Under way until the error has stopped the calls.
            waited_for.wait(WAIT)
        ended.append(None)

    monkeypatch.setattr("forklite.env.SimpleQueue", Waits)
    with pytest.raises(kind, match="the fifth"):
        Failing.loads(IMAGE).run(task, 10, workers=1)
    assert (len(made), len(calls), len(ended)) == (4, 1, 1)


@pytest.mark.parametrize(
    "told, interrupted, raised",
    [(False, False, "Sent"), (True, False, "Sent"), (True, True, "KeyboardInterrupt")],
    ids=["as it is entered", "as it is told", "as it is told, and an interrupt"],
)
def test_an_exception_sent_as_a_call_begins_leaves_nothing_to_wait_for(told, interrupted, raised):
    # A profile hook raises it in a thread of the pool, at the step where
    # Python would raise one that another thread sent. In a process of its
    # own, which ends itself if `run` does not end.
    body = f"""
    import _thread, faulthandler, sqlite3, sys, threading
    from forklite.env import Environment

    faulthandler.dump_traceback_later({WAIT}, exit=True)
    told, interrupted = {told}, {interrupted}
    conn = sqlite3.connect(":memory:")
    conn.execute("CREATE TABLE t(a)")
    env = Environment.loads(conn.serialize())
    sent = threading.Event()
    entered, calls = set(), []

    class Sent(Exception):
        pass

    def hook(frame, event, arg):
        if frame.f_code.co_qualname != "Environment.run.<locals>.call":
            return
        one = threading.get_ident()
        if event == "call":
            entered.add(one)
        elif event == "c_return" and arg.__name__ == "append" and one in entered:
            entered.remove(one)  # the first `append` of the call
        else:
            return
        # With an interrupt, while another call is under way to send it.
        if told == (event == "c_return") and not sent.is_set() and (calls or not interrupted):
            sent.set()
            raise Sent

    def task(episode):
        calls.append(None)
        if interrupted and len(calls) == 1:
            sent.wait()
            _thread.interrupt_main()

    threading.setprofile(hook)
    try:
        env.run(task, 10, 2 if interrupted else 1)
    except (Sent, KeyboardInterrupt) as error:
        print(type(error).__name__)
    """
    done = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(body)],
        capture_output=True,
        text=True,
        timeout=3 * WAIT,
    )
    assert (done.returncode, done.stdout) == (0, raised + "\n"), done.stdout + done.stderr


def test_the_counts_of_a_run_are_counts():
    env = Environment.loads(IMAGE)
    calls = []
    for episodes, workers in ((-1, None), (1, 0), (1, -2), (0, 0), (3, 0)):
        with pytest.raises(ValueError):
            env.run(calls.append, episodes, workers)
    for episodes, workers in ((1.0, None), ("3", None), (None, None), (1, 1.5), (1, "2")):
        with pytest.raises(TypeError):
            env.run(calls.append, episodes, workers)
    assert calls == []
    with pytest.raises(TypeError):
        env.run(None, 1)


# ---------------------------------------------------------------------------
# An episode that branches.

COUNT = "SELECT count(*) FROM t0"


def branched(player, kept):
    """A branch of the episode of `player`, with a twin that is a copy of the
    twin of `player` as it is now."""
    branch = Player(player.episode.branch(), kept)
    branch.twin = deep_copy(player.twin)
    return branch


@pytest.mark.parametrize("policy", ["dml", "dml_ddl"])
@settings(max_examples=120, deadline=None)
@given(
    history=st.lists(
        st.tuples(NODES, st.one_of(OPS, OPS, st.just(("branch", None)))),
        min_size=1,
        max_size=24,
    )
)
def test_branches_taken_in_turns_each_see_what_their_twins_see(policy, history):
    # As the test of the episodes taken in turns, from one episode: every
    # other one is a branch of it, or of a branch, made where that one was.
    env, kept = opened(policy)
    players = [Player(env.episode(), kept)]
    for which, (op, arg) in history:
        player = players[which % len(players)]
        were = [(other, other.episode.checkpoint()) for other in players]
        if op == "branch":
            branch = branched(player, kept)
            assert branch.episode.checkpoint().same_as(player.episode.checkpoint())
            assert at(branch.episode) == twin_dump(branch.twin)
            players.append(branch)
        else:
            player.step(op, arg)
        for other, was in were:
            if op == "branch" or other is not player:
                assert other.episode.checkpoint().same_as(was)
    for player in players:
        assert at(player.episode) == twin_dump(player.twin)
        player.diff()
        player.step("reset", None)
    for snapshot, twin in kept:
        assert dump(snapshot.query) == twin_dump(twin)


def side_by_side(*tasks):
    """Calls each of `tasks` with one barrier for them all, on a thread of
    its own. The first error of a thread is raised here, and breaks the
    barrier: none waits at it for one that is gone, and what is not over
    within `WAIT` seconds fails."""
    barrier = threading.Barrier(len(tasks), timeout=WAIT)
    errors = []

    def work(task):
        try:
            task(barrier)
        except BaseException as error:
            # Kept before the others are let go, so it is the first.
            errors.append(error)
            barrier.abort()

    threads = [threading.Thread(target=work, args=(task,), daemon=True) for task in tasks]
    for thread in threads:
        thread.start()
    end = time.monotonic() + WAIT
    for thread in threads:
        thread.join(max(0, end - time.monotonic()))
    if errors:
        raise errors[0]
    assert not any(thread.is_alive() for thread in threads), f"not over in {WAIT} seconds"


@pytest.mark.parametrize("pool_size", [16, 1, 0])
@settings(max_examples=25, deadline=None, phases=AS_DRAWN)
@given(
    before=st.lists(OPS, max_size=6),
    rounds=st.lists(st.tuples(OPS, OPS), min_size=1, max_size=12),
)
def test_an_episode_and_its_branch_run_at_once_as_if_alone(pool_size, before, rounds):
    env, kept = opened("dml_ddl", pool_size=pool_size)
    parent = Player(env.episode(), kept)
    for op, arg in before:
        parent.step(op, arg)
    # Checkpoints and twins of its own: the threads share the database of
    # the episodes and nothing of the test.
    branch = branched(parent, [(snapshot, deep_copy(twin)) for snapshot, twin in kept])

    def plays(player, steps):
        def task(barrier):
            for op, arg in steps:
                barrier.wait()
                player.step(op, arg)

        return task

    # The steps of a round begin together.
    mine, its = zip(*rounds, strict=True)
    side_by_side(plays(parent, mine), plays(branch, its))
    for player in (parent, branch):
        assert at(player.episode) == twin_dump(player.twin)
        player.diff()


def test_an_episode_and_its_branch_read_at_once_each_its_own_rows():
    # What the two would take from each other for a moment only, the few
    # steps of the histories above seldom meet. Thousands of reads do.
    env = Environment.loads(IMAGE)
    episode = env.episode()
    branch = episode.branch()
    episode.sql("DELETE FROM t0 WHERE id > 10")
    branch.sql("DELETE FROM t0 WHERE id <= 10")

    def reads(reader, rows):
        def task(barrier):
            barrier.wait()
            for _ in range(2_000):
                assert reader.sql("SELECT min(id), max(id), count(*) FROM t0") == rows

        return task

    side_by_side(reads(episode, [(1, 10, 10)]), reads(branch, [(11, ROWS, ROWS - 10)]))


def test_a_branch_is_an_episode_that_starts_where_the_other_is():
    env = Environment.loads(IMAGE)
    episode = env.episode()
    # Of an episode that did nothing: at the base.
    untouched = episode.branch()
    assert type(untouched) is Episode and untouched is not episode
    assert untouched.environment is env
    assert untouched.checkpoint().same_as(env.base) and untouched.diff().is_empty
    # Of one that wrote, was rewound and wrote again: at the last of these.
    episode.sql("DELETE FROM t0 WHERE id = 1")
    one_gone = episode.checkpoint()
    episode.sql("DELETE FROM t0 WHERE id = 2")
    episode.rewind(one_gone)
    episode.sql("DELETE FROM t0 WHERE id = 3")
    branch = episode.branch()
    assert branch.checkpoint().same_as(episode.checkpoint())
    assert branch.sql("SELECT id FROM t0 WHERE id <= 4") == [(2,), (4,)]
    # And what was branched before is where it was.
    assert untouched.sql(COUNT) == [(ROWS,)]


def test_an_episode_and_its_branches_move_one_without_the_others():
    env = Environment.loads(IMAGE)
    episode = env.episode()
    episode.sql("DELETE FROM t0 WHERE id <= 5")
    branch = episode.branch()
    episode.sql("DELETE FROM t0 WHERE id = 10")
    assert branch.sql(COUNT) == [(ROWS - 5,)]
    branch.sql("DELETE FROM t0 WHERE id > 20")
    assert episode.sql(COUNT) == [(ROWS - 6,)]
    # A branch of the branch has what the branch had, and nothing after.
    third = branch.branch()
    branch.sql("DELETE FROM t0")
    third.sql("DELETE FROM t0 WHERE id = 6")
    assert third.sql("SELECT min(id), max(id), count(*) FROM t0") == [(7, 20, 14)]
    assert episode.sql(COUNT) == [(ROWS - 6,)] and branch.sql(COUNT) == [(0,)]
    # Neither the base nor the head of the database is what they move.
    assert env.base.query(COUNT) == [(ROWS,)] and env.database.head.same_as(env.base)


def test_a_branch_is_reset_to_the_base_and_not_to_where_it_was_made():
    db = forklite.loads(IMAGE, policy="dml")
    # A base that is not the head, so the two cannot be taken for each other.
    base = db.head.execute("DELETE FROM t0 WHERE id > 20")
    episode = Environment(db, base).episode()
    episode.sql("DELETE FROM t0 WHERE id = 1")
    branch = episode.branch()
    made_at = branch.checkpoint()
    branch.sql("DELETE FROM t0 WHERE id = 2")
    here = episode.checkpoint()
    branch.reset()
    assert branch.checkpoint().same_as(base) and episode.checkpoint().same_as(here)
    # Where it was made is a checkpoint like any other, for who took it.
    branch.rewind(made_at)
    assert branch.sql(COUNT) == [(19,)]
    episode.reset()
    assert episode.checkpoint().same_as(base) and branch.checkpoint().same_as(made_at)
    # An episode can be somewhere that does not descend from the base. Its
    # branch is there too, and is reset to the base all the same.
    aside = db.head.execute("DELETE FROM t0 WHERE id <> 7")
    episode.rewind(aside)
    branch = episode.branch()
    assert branch.checkpoint().same_as(aside)
    branch.reset()
    assert branch.checkpoint().same_as(base)


def test_the_diff_of_a_branch_is_from_the_base():
    env = Environment.loads(IMAGE)
    episode = env.episode()
    episode.sql("DELETE FROM t0 WHERE id = 1")
    branch = episode.branch()
    # It wrote nothing yet, and differs from the base by what the other did.
    (table,) = branch.diff().tables
    assert (table.name, table.deleted, table.inserted, table.updated) == ("t0", ((1,),), (), ())
    branch.sql("DELETE FROM t0 WHERE id = 2")
    episode.sql("DELETE FROM t0 WHERE id = 3")
    (table,) = branch.diff().tables
    assert table.deleted == ((1,), (2,))
    (table,) = episode.diff().tables
    assert table.deleted == ((1,), (3,))
    branch.reset()
    assert branch.diff().is_empty and not episode.diff().is_empty


@pytest.mark.parametrize("pool_size", [16, 0])
def test_a_branch_makes_no_version_and_asks_the_pool_for_nothing(pool_size):
    env = Environment.loads(IMAGE, pool_size=pool_size)
    episode = env.episode()
    episode.sql("DELETE FROM t0 WHERE id = 1")
    here = episode.checkpoint()
    gc.collect()
    before = env.database.stats()
    branches = [episode.branch() for _ in range(100)]
    for _ in range(100):
        branches.append(branches[-1].branch())
    gc.collect()
    # Not a page or a node more, no fork left open, and no call that asked
    # for a connection of the pool or had one opened in its place. A fork
    # that was opened and closed again is in none of these counts.
    assert env.database.stats() == before
    assert all(branch.checkpoint().same_as(here) for branch in branches)


def test_a_branch_keeps_what_it_is_at_and_nothing_of_the_episode_it_came_from():
    env = Environment.loads(IMAGE)
    episode = env.episode()
    # The first statement opens the connection that serves the others.
    episode.sql(COUNT)

    def live():
        gc.collect()
        stats = env.database.stats()
        return stats["live_pages"], stats["live_nodes"]

    at_the_base = live()
    episode.sql("UPDATE t0 SET pad = ?", ("z" * 5_000,))
    written = live()
    assert written[0] > at_the_base[0] + ROWS
    branch = episode.branch()
    # What the first one writes after the branch goes with it.
    episode.sql("UPDATE t1 SET pad = ?", ("z" * 5_000,))
    assert live()[0] > written[0] + ROWS
    del episode
    assert live() == written
    assert branch.sql("SELECT sum(length(pad)) FROM t0") == [(5_000 * ROWS,)]
    branch.reset()
    assert live() == at_the_base


class Noted(Episode):
    """An episode that keeps the text of what it ran."""

    __slots__ = ("ran",)

    def __init__(self, environment):
        super().__init__(environment)
        self.ran = []

    def sql(self, statement, params=None):
        self.ran.append(statement)
        return super().sql(statement, params)


def test_a_branch_is_of_the_class_of_the_episode_it_came_from():
    episode = Noted(Environment.loads(IMAGE))
    episode.sql("DELETE FROM t0 WHERE id = 1")
    branch = episode.branch()
    # Made as any other of its class is: what the class adds starts anew.
    assert type(branch) is Noted and branch.ran == []
    assert branch.sql(COUNT) == [(ROWS - 1,)]
    assert branch.ran == [COUNT] and len(episode.ran) == 1


# ---------------------------------------------------------------------------
# What an episode did.


def counts(episode):
    stats = episode.stats()
    return stats["statements"], stats["refused"]


# Of the statements that fail, those SQLite never had: what was given for
# the text or for a parameter could not be taken.
NOT_GIVEN = [
    ("SELECT 1\0", None),
    (b"DELETE FROM t0", None),
    (None, None),
    ("SELECT \ud800", None),
    ("DELETE FROM t0 WHERE id = ?", 7),
    ("DELETE FROM t0 WHERE id = ?", "7"),
    ("DELETE FROM t0 WHERE id = ?", (object(),)),
    ("DELETE FROM t0 WHERE id = ?", (2**70,)),
    ("DELETE FROM t0 WHERE id = ?", ("\ud800",)),
    # Refused, had SQLite been asked.
    ("DROP TABLE t0", 7),
]
# Those it had and the policy refused. The last two have the code of an
# error of the SQL, and only their message says it.
REFUSED = [
    ("CREATE TABLE made(a)", None),
    ("ATTACH DATABASE ':memory:' AS other", None),
    ("PRAGMA journal_mode = WAL", None),
    ("COMMIT", None),
    # Found before the parameters are looked at.
    ("DROP TABLE t0", (1, 2)),
    ("SELECT load_extension('x')", None),
    ("SELECT id FROM t0 WHERE total_changes() > ?", (0,)),
]
# Those that failed in another way, or did not fail.
OTHERS = [
    ("SELECT count(*) FROM t0", None),
    ("DELETE FROM t0 WHERE id = 1", None),
    ("UPDATE t0 SET v = 0 WHERE id < 0", None),
    ("SELEC", None),
    ("", None),
    ("SELECT 1; SELECT 2", None),
    ("SELECT no_such_function(1)", None),
    ('SELECT * FROM "not authorized to use function"', None),
    ("INSERT INTO t0(u) VALUES (?)", (5,)),
    ("DELETE FROM t0 WHERE id = ?", None),
    ("DELETE FROM t0 WHERE id = ?", (1, 2)),
    ("DELETE FROM t0 WHERE id = :id", {"other": 1}),
    (TOO_LONG, None),
    (TOO_MUCH, None),
    ("SELECT id FROM t0", None),
    ("SELECT CAST(x'ff' AS TEXT)", None),
]


def test_a_statement_counts_once_sqlite_has_it_whatever_becomes_of_it():
    env = Environment.loads(IMAGE, deadline=0.3, quota_pages=64, max_rows=5)
    episode = env.episode()
    assert episode.stats() == {
        "statements": 0,
        "refused": 0,
        "sql_seconds": 0.0,
        "pages_changed": 0,
    }
    raised = []
    ran = refused = 0
    for statements, given, no in ((NOT_GIVEN, 0, 0), (REFUSED, 1, 1), (OTHERS, 1, 0)):
        for sql, params in statements:
            before = episode.stats()["sql_seconds"]
            try:
                episode.sql(sql, params)
            except Exception as error:
                raised.append(error)
            ran, refused = ran + given, refused + no
            assert counts(episode) == (ran, refused), sql
            # Its time counts, also when it is not a statement.
            assert episode.stats()["sql_seconds"] > before, sql
    assert (ran, refused) == (23, 7)
    # Each of the ways to fail was met.
    codes = {getattr(error, "code", type(error)) for error in raised}
    assert codes == {
        None,
        TypeError,
        ValueError,
        OverflowError,
        UnicodeEncodeError,
        forklite.LimitError,
        *SQLITE_CODES.values(),
    }


def test_a_savepoint_is_refused_by_a_quota_and_not_without_one():
    for quota, refused in ((64, 1), (None, 0)):
        episode = Environment.loads(IMAGE, quota_pages=quota).episode()
        try:
            episode.sql("SAVEPOINT s")
        except forklite.SqliteError as error:
            assert error.code == sqlite3.SQLITE_AUTH
        assert counts(episode) == (1, refused)


def test_an_error_that_only_says_it_is_a_refusal_is_none():
    episode = Environment.loads(IMAGE, policy="dml_ddl").episode()
    episode.sql(
        "CREATE TRIGGER no BEFORE DELETE ON t0 BEGIN "
        "SELECT RAISE(ABORT, 'not authorized to use function: x'); END"
    )
    with pytest.raises(forklite.SqliteError, match="^not authorized to use function"):
        episode.sql("DELETE FROM t0")
    assert counts(episode) == (2, 0)


def test_a_check_that_calls_what_the_policy_refuses_is_a_refusal():
    # It is refused when the statement runs, and not as it is compiled.
    with forklite.Database().fork() as fork:
        fork.execute("CREATE TABLE t(a CHECK (total_changes() >= 0))")
        image = fork.snapshot().to_bytes()
    episode = Environment.loads(image).episode()
    with pytest.raises(forklite.SqliteError):
        episode.sql("INSERT INTO t VALUES (1)")
    assert counts(episode) == (1, 1)


class Slow:
    """A snapshot in the place of the one an episode is at, which takes
    `seconds` to give a connection, or has none to give."""

    def __init__(self, snapshot, seconds=0.0, error=None):
        self.snapshot, self.seconds, self.error = snapshot, seconds, error

    def begin(self):
        time.sleep(self.seconds)
        if self.error is not None:
            raise self.error
        return self.snapshot.begin()


def test_a_call_that_had_no_connection_ran_no_statement():
    episode = Environment.loads(IMAGE).episode()
    here = episode.checkpoint()
    refusal = forklite.SqliteError("not authorized")
    refusal.code = sqlite3.SQLITE_AUTH
    episode._current = Slow(here, 0.05, refusal)
    with pytest.raises(forklite.SqliteError):
        episode.sql("SELECT 1")
    episode._current = here
    assert counts(episode) == (0, 0)
    assert episode.stats()["sql_seconds"] >= 0.04


def test_the_seconds_are_those_inside_the_calls():
    episode = Environment.loads(IMAGE, deadline=0.2).episode()
    # The wait for the connection is in them.
    episode._current = Slow(episode.checkpoint(), 0.1)
    began = time.perf_counter()
    assert episode.sql("SELECT 1") == [(1,)]
    outside = time.perf_counter() - began
    first = episode.stats()["sql_seconds"]
    assert isinstance(first, float) and 0.09 <= first <= outside
    # What is between two calls is not.
    time.sleep(0.3)
    assert episode.stats()["sql_seconds"] == first
    # They add up, those of a call that fails too.
    began = time.perf_counter()
    with pytest.raises(forklite.SqliteError):
        episode.sql(TOO_LONG)
    outside = time.perf_counter() - began
    assert 0.19 <= episode.stats()["sql_seconds"] - first <= outside


class Interrupted:
    """One call of `sql` with an interrupt at the `place`-th of the steps
    where Python can raise one: after a call, as a function begins and as a
    loop goes round. The trace raises it there, whatever the time is."""

    STEPS = ("CALL", "RESUME", "JUMP_BACKWARD", "POP_JUMP_B", "BEFORE_WITH", "WITH_EXCEPT_START")

    def __init__(self, episode, place):
        self.episode, self.left = episode, place
        self.takes, self.asked = {}, False

    def trace(self, frame, event, _arg):
        # The method, and the body it shares with `sql_preview`.
        if frame.f_code not in (Episode.sql.__code__, Episode._statement.__code__):
            return None
        frame.f_trace_opcodes = True
        if event == "opcode":
            # Before a step: what counts is the one that was made.
            if self.takes.get(frame):
                self.left -= 1
                if self.left == 0:
                    raise KeyboardInterrupt
            step = dis.opname[frame.f_code.co_code[frame.f_lasti]]
            self.takes[frame] = step.startswith(self.STEPS)
        return self.trace

    def profile(self, _frame, event, arg):
        if event == "c_call" and arg.__name__ == "query":
            self.asked = True

    def sql(self, statement):
        """What the call raised, or `None`."""
        raised = [None]

        def call(_barrier):
            sys.setprofile(self.profile)
            sys.settrace(self.trace)
            try:
                self.episode.sql(statement)
            except BaseException as error:
                raised[0] = error
            finally:
                sys.settrace(None)
                sys.setprofile(None)
                self.takes.clear()

        # On a thread of its own: one that is interrupted in this way can keep
        # an exception that was put away as the one it handles, and every later
        # failure on it is shown as if it came of that one.
        side_by_side(call)
        return raised[0]


@pytest.mark.parametrize(
    ("statement", "refused"),
    [("UPDATE t0 SET v = v + 1 RETURNING v", 0), ("SELEC", 0), ("DROP TABLE t0", 1)],
)
def test_an_interrupt_leaves_the_episode_where_it_was_and_the_counts_right(statement, refused):
    episode = Environment.loads(IMAGE).episode()
    episode.sql("UPDATE t0 SET v = 0")
    here = episode.checkpoint()
    ran, no = counts(episode)
    # Once with no interrupt: Python 3.12 can trace no step the first time.
    Interrupted(episode.branch(), 0).sql(statement)
    place, asked = 0, set()
    while True:
        place += 1
        call = Interrupted(episode, place)
        error = call.sql(statement)
        # The interrupt is counted like any other end: once, if SQLite had
        # the statement, and as a refusal, if it was one.
        ran, no = ran + call.asked, no + call.asked * refused
        assert counts(episode) == (ran, no), place
        if call.left > 0:
            break
        assert type(error) is KeyboardInterrupt, place
        assert episode.checkpoint().same_as(here), place
        asked.add(call.asked)
    # There were such places before SQLite had the statement and after it,
    # and with no interrupt the call is as any other.
    assert asked == {False, True} and place > 5
    assert episode.checkpoint().same_as(here) == (error is not None)


def test_a_branch_starts_at_zero_and_going_back_keeps_what_was_done():
    env = Environment.loads(IMAGE)
    episode = env.episode()
    episode.sql("UPDATE t0 SET v = -1 WHERE id = 1")
    one_written = episode.checkpoint()
    with pytest.raises(forklite.SqliteError):
        episode.sql("DROP TABLE t0")
    episode.sql("UPDATE t1 SET pad = ?", ("z" * 5_000,))
    done = episode.stats()
    assert (done["statements"], done["refused"]) == (3, 1)
    assert done["pages_changed"] > ROWS
    # The pages are of where the branch is, and nothing else came with it.
    branch = episode.branch()
    fresh = {"statements": 0, "refused": 0, "sql_seconds": 0.0}
    assert branch.stats() == {**fresh, "pages_changed": done["pages_changed"]}
    branch.sql(COUNT)
    assert counts(branch) == (1, 0) and episode.stats() == done
    # The page of the row and the first one, which every write changes.
    episode.rewind(one_written)
    assert episode.stats() == {**done, "pages_changed": 2}
    episode.reset()
    assert episode.stats() == {**done, "pages_changed": 0}
    episode.sql(COUNT)
    assert counts(episode) == (4, 1)
    # An episode of its own, and a dict that is the caller's.
    episode.stats()["statements"] = 99
    assert counts(episode) == (4, 1) and counts(env.episode()) == (0, 0)


def test_the_pages_are_from_the_base_and_not_from_the_head():
    db = forklite.loads(IMAGE, policy="dml")
    base = db.head.execute("UPDATE t0 SET pad = ?", ("z" * 5_000,))
    episode = Environment(db, base).episode()
    assert episode.stats()["pages_changed"] == 0
    episode.sql("UPDATE t1 SET v = -1 WHERE id = 1")
    assert episode.stats()["pages_changed"] == 2


def test_a_change_that_is_undone_leaves_pages_that_were_written():
    episode = Environment.loads(IMAGE).episode()
    episode.sql("UPDATE t0 SET v = v + 1")
    episode.sql("UPDATE t0 SET v = v - 1")
    assert episode.diff().is_empty and episode.stats()["pages_changed"] >= 2


def test_pages_that_only_the_base_has_are_not_pages_of_the_episode():
    conn = sqlite3.connect(":memory:", isolation_level=None)
    conn.execute("PRAGMA auto_vacuum = FULL")
    conn.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, pad)")
    conn.execute(
        "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 100) "
        "INSERT INTO t SELECT n, zeroblob(4000) FROM c"
    )
    env = Environment.loads(conn.serialize())
    episode = env.episode()
    episode.sql("DELETE FROM t")
    here = episode.checkpoint()
    # The database is shorter now, and what was cut off is not counted.
    assert here.page_count < 10 < 100 < env.base.page_count
    changed = episode.stats()["pages_changed"]
    assert 0 < changed
    assert_pages(episode, changed)


def test_no_call_of_several_threads_is_lost_from_the_counts():
    env = Environment.loads(IMAGE)
    episode = env.episode()
    threads, each = 8, 1_500

    def calls(barrier):
        barrier.wait()
        for number in range(each):
            if number % 3 == 0:
                with pytest.raises(forklite.SqliteError):
                    episode.sql("DROP TABLE t0")
            elif number % 3 == 1:
                episode.sql("UPDATE t0 SET v = v + 1 WHERE id = 1")
            else:
                with pytest.raises(TypeError):
                    episode.sql(None)
                # A call is counted whole.
                ran, refused = counts(episode)
                assert refused <= ran

    # A thread is made to give way as often as Python lets it: a count that is
    # read in one step and written in another is then lost now and again.
    interval = sys.getswitchinterval()
    sys.setswitchinterval(1e-6)
    try:
        side_by_side(*[calls] * threads)
    finally:
        sys.setswitchinterval(interval)
    assert counts(episode) == (threads * each * 2 // 3, threads * each // 3)


def test_the_hook_of_a_map_can_ask_what_an_episode_did():
    seen = {}

    def note(outcome, item, index, episode):
        seen[index] = (outcome.ok, *counts(episode))

    def task(episode, statements):
        for statement in statements:
            episode.sql(statement)

    items = [[], ["SELECT 1"] * 3, ["SELECT 1", "DROP TABLE t0", "SELECT 1"]]
    Environment.loads(IMAGE).map(task, items, on_outcome=note)
    assert seen == {0: (True, 0, 0), 1: (True, 3, 0), 2: (False, 2, 1)}


def test_an_episode_of_a_subclass_counts_what_reaches_the_sql_of_its_base():
    env = Environment.loads(IMAGE)

    class Twice(Episode):
        def sql(self, statement, params=None):
            super().sql(statement, params)
            return super().sql(statement, params)

    class Aside(Episode):
        def sql(self, statement, params=None):
            return self.checkpoint().query(statement, params)

    class Unmade(Episode):
        def __init__(self, environment):
            pass

    for kind, ran in ((Noted, 1), (Twice, 2), (Aside, 0)):
        episode = kind(env)
        assert episode.sql(COUNT) == [(ROWS,)]
        assert counts(episode) == (ran, 0), kind
        assert counts(episode.branch()) == (0, 0), kind
    # One that was never made is of no use, in this as in the rest.
    unmade = Unmade(env)
    for call in (lambda: unmade.sql(COUNT), unmade.checkpoint, unmade.diff, unmade.stats):
        with pytest.raises(AttributeError):
            call()
