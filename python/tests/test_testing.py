"""The expectations of `forklite.testing`: what holds, what does not, and what
could not be evaluated, which is never told as either.

The random histories are those of `test_diff.py`. What is expected of one is
made from the `sqlite3` twins of its two snapshots alone: their rows are
compared here, in Python, and neither a diff nor the package has a part in it.
"""

import itertools
import sqlite3
from types import SimpleNamespace

import pytest
from hypothesis import given, settings
from hypothesis import strategies as st

import forklite
from forklite import testing
from forklite.testing import Changes, NotEvaluatedError
from test_diff import ROOT, STEPS, deep_copy, exactly, grow, quoted

# ---------------------------------------------------------------------------
# Against the twins.

# What tells the rows of each table of a history apart.
KEYS = {"t0": ["rowid"], "t1": ["id"], "t2": ["rowid"], "t 3": ["k", "id"]}


def statements(twin):
    return {
        (kind, name): sql
        for kind, name, sql in twin.execute("SELECT type, name, sql FROM sqlite_schema")
    }


def rows_of(twin, table):
    """Every row of a table by its key, as a dict that has the key too."""
    key = KEYS[table]
    also = "rowid, " if key == ["rowid"] else ""
    cursor = twin.execute(f"SELECT {also}* FROM {quoted(table)}")
    names = [column[0] for column in cursor.description]
    if also:
        # SQLite calls it by the column it is one with, where there is one.
        names[0] = "rowid"
    rows = [dict(zip(names, row)) for row in cursor]
    return {tuple(row[name] for name in key): row for row in rows}


def by_the_twins(first, second):
    """The calls that say what differs, each a method with its arguments, and
    the tables no diff compares."""
    was, now = statements(first), statements(second)
    calls = [("schema_removed", each, {}) for each in was if was[each] != now.get(each)]
    calls += [("schema_added", each, {}) for each in now if now[each] != was.get(each)]
    accept = [
        name
        for kind, name in was
        if kind == "table" and was[kind, name] != now.get((kind, name))
    ]
    for kind, table in now:
        if kind != "table" or table in accept:
            continue
        old = rows_of(first, table) if (kind, table) in was else {}
        new = rows_of(second, table)
        for key in sorted(old.keys() | new.keys(), key=repr):
            where = dict(zip(KEYS[table], key))
            if key not in new:
                calls.append(("deleted", (table, where), {"was": old[key]}))
            elif key not in old:
                calls.append(("inserted", (table, where), {"now": new[key]}))
            elif exactly(old[key].values()) != exactly(new[key].values()):
                calls.append(("updated", (table, where), {"was": old[key], "now": new[key]}))
    return calls, accept


def make(changes, calls, by_every_column=False):
    for method, args, values in calls:
        if by_every_column and values:
            # As `where` goes: by what `after` has, or `before` of a row that
            # is gone.
            args = (args[0], values.get("now", values.get("was")))
        getattr(changes, method)(*args, **values)


def named(call):
    """What a message has to say of a change that was left out."""
    method, (first, second), _ = call
    if method.startswith("schema"):
        return [method, f"{first} {second!r}"]
    return [f"{first!r}, 1 {method}:", ", ".join(f"{k}={v!r}" for k, v in second.items())]


def one_too_many(calls, table, key, method):
    """A call that no change is there for."""
    where = dict(zip(KEYS[table], key))
    assert not any(call[:2] == (method, (table, where)) for call in calls)
    return method, (table, where), {}


def held_to_the_twins(first, first_twin, second, second_twin, pick):
    calls, accept = by_the_twins(first_twin, second_twin)
    changes = Changes(first, second, accept=accept)
    make(changes, calls, by_every_column=pick % 2)
    assert changes.no_other() == ()

    # With any one left out the check fails, and says which.
    if calls:
        out = pick % len(calls)
        short = Changes(first, second, accept=accept)
        make(short, calls[:out] + calls[out + 1 :])
        with pytest.raises(AssertionError) as failed:
            short.no_other()
        for said in ["not accounted for: 1", *named(calls[out])]:
            assert said in str(failed.value)
        # It was named, and is there once.
        with pytest.raises(AssertionError, match="named by a call before"):
            make(changes, [calls[out]])
    # A row that was updated is not accounted for by some of its columns.
    updates = [at for at, call in enumerate(calls) if call[0] == "updated"]
    if updates:
        at = updates[pick % len(updates)]
        _, args, values = calls[at]
        was, now = values["was"], values["now"]
        differ = [name for name in now if exactly([was[name]]) != exactly([now[name]])]
        out = differ[pick % len(differ)]
        some = {side: {k: v for k, v in of.items() if k != out} for side, of in values.items()}
        rest = calls[:at] + calls[at + 1 :]
        short = Changes(first, second, accept=accept)
        make(short, [*rest, ("updated", args, some)])
        with pytest.raises(AssertionError) as failed:
            short.no_other()
        key = ", ".join(f"{k}={v!r}" for k, v in args[1].items())
        title = f"not accounted for: 1\n  {args[0]!r}, 1 updated in another column too:"
        assert f"{title}\n    {key}: {out} from " in str(failed.value)
        assert str(failed.value).count(" from ") == 1
        told = Changes(first, second, accept=accept)
        make(told, [*rest, ("updated", args, {**some, "also": [out]})])
        assert told.no_other() == ()
    # With every table one does not see, there is no answer.
    if accept:
        with pytest.raises(NotEvaluatedError) as unseen:
            Changes(first, second).no_other()
        assert all(repr(name) in str(unseen.value) for name in accept)
    # One that did not happen fails: of a row that is in neither snapshot,
    # and of each kind a row that changed is not of.
    there = [name for kind, name in statements(second_twin) if kind == "table"]
    tables = sorted(set(there) - set(accept))
    kinds = ("inserted", "updated", "deleted")
    extra = [one_too_many(calls, t, (99, 99)[: len(KEYS[t])], k) for t in tables for k in kinds]
    for method, args, _ in calls:
        if method in kinds:
            extra += [(other, args, {}) for other in kinds if other != method]
    if extra:
        with pytest.raises(AssertionError, match="and n"):
            make(changes, [extra[pick % len(extra)]])
    # None of the failures counts for anything.
    assert changes.no_other() == ()


@settings(max_examples=150, deadline=None)
@given(st.lists(STEPS, min_size=1, max_size=5), st.integers(min_value=0, max_value=2**16))
def test_what_the_twins_say_changed_holds_and_nothing_less_or_more(history, pick):
    nodes = [ROOT]
    for parent, how, work, one, other in history:
        snapshot, parent_twin = nodes[parent % len(nodes)]
        twin = deep_copy(parent_twin)
        nodes.append((grow(snapshot, twin, how, work), twin))
        held_to_the_twins(*nodes[parent % (len(nodes) - 1)], *nodes[-1], pick)
        held_to_the_twins(*nodes[-1], *nodes[parent % (len(nodes) - 1)], pick)
        held_to_the_twins(*nodes[one % len(nodes)], *nodes[other % len(nodes)], pick)
    for _, twin in nodes[1:]:
        twin.close()


# ---------------------------------------------------------------------------
# By hand.

USERS = """
CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT, plan);
INSERT INTO users VALUES (1, 'Augusta', 'free'), (2, 'Grace', 'free'), (3, 'Edsger', 'paid');
"""


def two(setup, change):
    """A state made by `setup`, and what `change` makes of it. On a fork, for
    SQL a policy refuses: it makes virtual tables."""
    with forklite.Database().fork() as fork:
        fork.executescript(setup)
        first = fork.snapshot()
        fork.executescript(change)
        return first, fork.snapshot()


def refused(error, call, *args, **values):
    """The message of the error a call ends with, of that class and no other."""
    with pytest.raises(error) as raised:
        call(*args, **values)
    assert type(raised.value) is error
    return str(raised.value)


def test_what_holds_is_accounted_for_and_the_rest_is_named():
    first, second = two(
        USERS + "CREATE INDEX by_plan ON users(plan);",
        """UPDATE users SET name = 'Ada' WHERE id = 1;
           DELETE FROM users WHERE id = 2;
           INSERT INTO users VALUES (4, 'Barbara', NULL);
           DROP INDEX by_plan; CREATE VIEW names AS SELECT name FROM users;""",
    )
    changes = Changes(first, second)
    assert [table.name for table in changes.diff.tables] == ["users"]
    assert refused(AssertionError, changes.no_other) == (
        "changes that were not accounted for: 5\n"
        "  schema_removed, 1:\n"
        "    index 'by_plan' on 'users'\n"
        "  schema_added, 1:\n"
        "    view 'names'\n"
        "  'users', 1 deleted:\n"
        "    rowid=2\n"
        "  'users', 1 inserted:\n"
        "    rowid=4, id=4, name='Barbara', plan=None\n"
        "  'users', 1 updated:\n"
        "    rowid=1, id=1, name='Ada', plan='free'"
    )
    assert changes.updated("users", {"id": 1}, was={"name": "Augusta"}, now={"name": "Ada"}) is None
    changes.deleted("users", {"name": "Grace"}, was={"id": 2, "plan": "free", "rowid": 2})
    changes.inserted("users", {"name": "Barbara"}, now={"plan": None})
    changes.schema_added("view", "names")
    assert "accounted for: 1\n  schema_removed, 1:" in refused(AssertionError, changes.no_other)
    changes.schema_removed("index", "by_plan")
    assert changes.no_other() == ()


def test_a_failure_says_what_was_asked_for_and_what_was_found():
    first, second = two(
        USERS,
        "UPDATE users SET name = 'Ada', plan = 1 WHERE id = 1; DELETE FROM users WHERE id = 2;",
    )
    changes = Changes(first, second)
    said = refused(
        AssertionError,
        changes.updated,
        "users",
        {"id": 1},
        was={"name": "Ada", "plan": "free"},
        now={"name": "Augusta", "plan": 1.0},
    )
    assert said == (
        "'users': expected one row updated where id=1, and the row "
        "rowid=1, id=1, name='Ada', plan=1 is not as expected:\n"
        "  name was 'Augusta', expected 'Ada'\n"
        "  name now 'Ada', expected 'Augusta'\n"
        "  plan now 1, expected 1.0"
    )
    assert refused(AssertionError, changes.updated, "users", {"id": 3}) == (
        "'users': expected one row updated where id=3, and none is. "
        "Of the table: 0 inserted, 1 updated, 1 deleted\n"
        "  rowid=1, id=1, name='Ada', plan=1"
    )
    assert "and none is" in refused(AssertionError, changes.deleted, "users", {"name": "Ada"})
    # What failed was not accounted for.
    assert "accounted for: 2" in refused(AssertionError, changes.no_other)
    same = Changes(first, first)
    assert "no row of the table differs" in refused(
        AssertionError, same.inserted, "users", {"id": 1}
    )
    assert "has 0 rows" in refused(AssertionError, same.schema_added, "table", "users")


def test_a_message_is_bounded():
    long, name = "x" * 10_000, "c" * 5_000
    columns = ", ".join([f'"{name}{i}"' for i in range(50)])
    first, second = two(
        f"CREATE TABLE t(v, w); CREATE TABLE wide({columns});",
        f"""WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 1000)
            INSERT INTO t SELECT '{long}' || i, zeroblob(9) FROM n;
            INSERT INTO wide DEFAULT VALUES;"""
        + "".join(f'CREATE TABLE "{i}{name}"(v);' for i in range(300)),
    )
    changes = Changes(first, second)
    many = "".join(f"CREATE TABLE a{i}(v); INSERT INTO a{i} VALUES (1);" for i in range(400))
    messages = [
        refused(AssertionError, changes.no_other),
        refused(AssertionError, changes.inserted, "t", {"v": long}),
        refused(AssertionError, changes.inserted, "t", {"rowid": 1}, now={"v": long + "2"}),
        refused(NotEvaluatedError, changes.inserted, "t", {"w": bytes(9)}),
        refused(AssertionError, changes.schema_added, "view", name),
        refused(ValueError, changes.inserted, "wide", {name: 1}),
        refused(ValueError, changes.inserted, "n" * 100_000, {"v": 1}),
        refused(AssertionError, Changes(*two("", many)).no_other),
    ]
    assert all(len(message) < 7_000 for message in messages), [len(each) for each in messages]
    assert "not accounted for: 1301" in messages[0]
    assert "and 990 more" in messages[1]
    # Two values that look the same when they are cut are not told as one.
    assert "characters) of another content, expected 'xxx" in messages[2]
    # A blob is told by its length.
    assert "w=a blob of 9 bytes, and 1000 rows are" in messages[3]


def test_a_row_can_be_named_by_any_column_and_by_a_rowid():
    # The key of this table for a diff is the rowid, which its rows do not
    # show, and not the key it declares.
    first, second = two(
        """CREATE TABLE orders(code TEXT PRIMARY KEY, item);
           INSERT INTO orders VALUES ('a', 'pen'), ('b', 'pen'), ('c', 'ink');""",
        """INSERT INTO orders VALUES ('d', 'cup'), ('e', 'cup');
           DELETE FROM orders WHERE item = 'pen';""",
    )
    changes = Changes(first, second)
    changes.inserted("orders", {"code": "d"}, now={"item": "cup"})
    changes.deleted("orders", {"code": "a"}, was={"item": "pen"})
    said = refused(NotEvaluatedError, changes.deleted, "orders", {"item": "pen"})
    assert "2 rows are\n  rowid=1\n  rowid=2" in said
    # The query for a rowid, as the README has it.
    ((rowid,),) = second.query("SELECT rowid FROM orders WHERE code = 'e'")
    changes.inserted("orders", {"rowid": rowid}, now={"code": "e", "rowid": rowid})
    changes.deleted("orders", {"item": "pen", "rowid": 2}, was={"code": "b"})
    assert changes.no_other() == ()

    # A column called rowid is that column, and the rowid has another name.
    first, second = two("CREATE TABLE t(rowid TEXT);", "INSERT INTO t VALUES ('one');")
    changes = Changes(first, second)
    assert "_rowid_, rowid" in refused(ValueError, changes.inserted, "t", {"oid": 1})
    changes.inserted("t", {"rowid": "one"}, now={"_rowid_": 1})
    assert changes.no_other() == ()
    same = Changes(first, first)
    refused(AssertionError, same.inserted, "t", {"_rowid_": 1})
    refused(ValueError, same.inserted, "t", {"oid": 1})


def test_names_that_need_quotes_are_quoted():
    first, second = two(
        """CREATE TABLE "a ""b"" c"("se""lect" INTEGER PRIMARY KEY, "two words");
           INSERT INTO "a ""b"" c" VALUES (1, 'a');
           CREATE TABLE "or""der"("fr""om" TEXT PRIMARY KEY, "group") WITHOUT ROWID;
           INSERT INTO "or""der" VALUES ('f', 'g');
           CREATE TABLE "sti""ll"(v);""",
        """UPDATE "a ""b"" c" SET "two words" = 'A'; DELETE FROM "or""der";""",
    )
    changes = Changes(first, second)
    changes.updated('a "b" c', {'se"lect': 1}, was={"two words": "a"}, now={"two words": "A"})
    changes.deleted('or"der', {'fr"om': "f"}, was={"group": "g"})
    assert "no row of the table differs" in refused(
        AssertionError, changes.inserted, 'sti"ll', {"rowid": 1}
    )
    assert changes.no_other() == ()


def test_one_row_is_named_once_and_two_equal_rows_by_their_rowids():
    first, second = two("CREATE TABLE n(v);", "INSERT INTO n VALUES ('same');")
    changes = Changes(first, second)
    changes.inserted("n", {"v": "same"})
    # A test that expects two such rows does not pass on one.
    assert "named by a call before" in refused(
        AssertionError, changes.inserted, "n", {"v": "same"}
    )
    changes = Changes(first, second.execute("INSERT INTO n VALUES ('same')"))
    refused(NotEvaluatedError, changes.inserted, "n", {"v": "same"})
    changes.inserted("n", {"rowid": 1})
    # It is what differs that is counted, and not what is left of it.
    refused(NotEvaluatedError, changes.inserted, "n", {"v": "same"})
    changes.inserted("n", {"rowid": 2}, now={"v": "same"})
    assert changes.no_other() == ()

    changes = Changes(*two("", "CREATE TABLE made(v);"))
    said = refused(AssertionError, changes.schema_added, "view", "made")
    assert "expected view 'made' in schema_added, which has 1 rows\n  table 'made'" in said
    refused(AssertionError, changes.schema_removed, "table", "made")
    changes.schema_added("table", "made")
    said = refused(AssertionError, changes.schema_added, "table", "made")
    assert "named by a call before" in said


def test_the_key_of_a_table_compares_by_its_own_collation():
    # The column takes 'a' and 'A' for one and the key does not; and the
    # other way about, where the key of an updated row is not what it was.
    first, second = two(
        """CREATE TABLE apart(k TEXT COLLATE NOCASE, v, PRIMARY KEY (k COLLATE BINARY))
               WITHOUT ROWID;
           INSERT INTO apart VALUES ('a', 1), ('A', 2);
           CREATE TABLE alike(n, k TEXT, v, PRIMARY KEY (k COLLATE NOCASE, n)) WITHOUT ROWID;
           INSERT INTO alike VALUES (1, 'a', 1), (2, 'a', 2);""",
        """DELETE FROM apart WHERE v = 2; UPDATE apart SET v = 3;
           UPDATE alike SET k = 'A' WHERE n = 1;""",
    )
    changes = Changes(first, second)
    changes.deleted("apart", {"k": "A"}, was={"v": 2})
    changes.updated("apart", {"k": "a"}, was={"v": 1}, now={"v": 3})
    changes.updated("alike", {"n": 1}, was={"k": "a", "v": 1}, now={"k": "A", "v": 1})
    assert changes.no_other() == ()

    # The key is a column like the others: one that is now written in another
    # way has changed.
    def alike(where, **values):
        changes = Changes(first, second, accept=["apart"])
        changes.updated("alike", where, **values)
        return changes

    said = refused(AssertionError, alike({"n": 1}).no_other)
    assert said.endswith("\n    k='A', n=1: k from 'a' to 'A'")
    for where, values in (
        ({"k": "A"}, {}),
        ({"n": 1}, {"also": ["k"]}),
        ({"n": 1}, {"was": {"k": "a"}}),
    ):
        assert alike(where, **values).no_other() == ()


OWED = """
CREATE TABLE owed(id TEXT PRIMARY KEY, other TEXT, sum, note, half AS (sum / 2)) WITHOUT ROWID;
INSERT INTO owed VALUES ('a', 'b', 1, 'of a'), ('b', 'a', 2, 'of b');
CREATE TABLE "st""ill"(v, g AS (v + 1)); INSERT INTO "st""ill" VALUES (1);
"""


def what_the_schema_says_is_known(first, second):
    """The expectations that need the key or the columns of a table, which no
    diff says, of a row of `owed` with another sum in `second`."""
    changes = Changes(first, second)
    said = refused(AssertionError, changes.updated, "owed", {"id": "a"}, was={"note": "of b"})
    assert "note was 'of a', expected 'of b'" in said
    changes.updated("owed", {"id": "a"}, was={"note": "of a", "sum": 1}, now={"sum": 9})
    same = Changes(second, second)
    refused(AssertionError, same.updated, "owed", {"id": "a", "note": "of a"})
    said = refused(ValueError, same.updated, "owed", {"half": 1})
    assert "no column 'half', but id, other, sum, note;" in said
    refused(AssertionError, same.inserted, 'st"ill', {"rowid": 1, "v": 1})
    assert "no column 'g', but v;" in refused(ValueError, same.inserted, 'st"ill', {"g": 1})


@pytest.mark.parametrize("kind", ["VIEW", "TABLE"])
def test_an_object_with_the_name_of_a_pragma_does_not_end_an_expectation(kind):
    # Made under the policy a database has unless told otherwise.
    first = forklite.Database().head.executescript(OWED)
    for pragma in ("table_xinfo", "index_list", "index_xinfo"):
        first = first.execute(f"CREATE {kind} pragma_{pragma} AS SELECT 'id' AS name, 0 AS hidden")
    second = first.execute("UPDATE owed SET sum = 9 WHERE id = 'a'")
    what_the_schema_says_is_known(first, second)


# Tables of FTS5 take an argument as those of the pragmas do, and give the rows
# that have it: another key for `owed`, and other columns for both tables.
FORGED = """
CREATE VIRTUAL TABLE pragma_index_list USING fts5(name, origin, asked);
INSERT INTO pragma_index_list VALUES ('forged', 'pk', 'owed');
CREATE VIRTUAL TABLE pragma_index_xinfo USING fts5(name, coll, key, seqno, asked);
INSERT INTO pragma_index_xinfo VALUES ('other', 'BINARY', 1, 0, 'forged');
CREATE VIRTUAL TABLE pragma_table_xinfo USING fts5(name, hidden, asked);
INSERT INTO pragma_table_xinfo VALUES ('forged', 0, 'owed'), ('forged', 0, 'st ill');
"""


@pytest.mark.parametrize("policy", ["read_only", "dml", "dml_ddl", "trusted"])
def test_no_table_of_a_database_forges_the_key_a_row_is_found_by(policy):
    first, second = two(OWED + FORGED, "UPDATE owed SET sum = 9 WHERE id = 'a';")
    what_the_schema_says_is_known(first, second)
    # The same from a file, under each policy a database can be opened with.
    first, second = (forklite.loads(of.to_bytes(), policy=policy).head for of in (first, second))
    what_the_schema_says_is_known(first, second)


def test_the_columns_are_those_of_the_snapshot_that_is_asked():
    # The connections of one database serve all of its snapshots.
    old = forklite.Database(pool_size=1).head.execute("CREATE TABLE t(a)")
    new = old.executescript("ALTER TABLE t ADD COLUMN b; ALTER TABLE t ADD COLUMN c AS (a);")
    for _ in range(3):
        said = refused(ValueError, Changes(old, old).inserted, "t", {"b": 1})
        assert "no column 'b', but a;" in said
        refused(AssertionError, Changes(new, new).inserted, "t", {"b": 1})
        said = refused(ValueError, Changes(new, new).inserted, "t", {"c": 1})
        assert "no column 'c', but a, b;" in said


def test_values_are_compared_by_type_and_content():
    given = [1, 1.0, "1", b"1", None, "", b"", 0, 0.0]
    first = forklite.Database().head.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, v)")
    second = first.executemany("INSERT INTO t VALUES (?, ?)", list(enumerate(given)))
    changes, back = Changes(first, second), Changes(second, first)
    for at, other in itertools.product(range(len(given)), given):
        if given[at] is not other:
            for call, word in ((changes.inserted, "now"), (back.deleted, "was")):
                said = refused(AssertionError, call, "t", {"id": at}, **{word: {"v": other}})
                assert f"v {word} " in said
    for at, value in enumerate(given):
        changes.inserted("t", {"v": value}, now={"id": at})
        back.deleted("t", {"v": value}, was={"id": at})
    assert changes.no_other() == back.no_other() == ()


def test_two_texts_that_look_the_same_are_told_as_two():
    one, other = "caf\u00e9", "cafe\u0301"
    first = forklite.Database().head.executescript(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t(id) VALUES (1);"
    )
    before = first.execute("UPDATE t SET v = ?", (one,))
    after = first.execute("UPDATE t SET v = ?", (other,))
    changes = Changes(before, after)
    said = refused(AssertionError, changes.updated, "t", {"id": 1}, now={"v": one})
    assert f"v now {other!r} of another content, expected {one!r}" in said
    changes.updated("t", {"id": 1})
    said = refused(AssertionError, changes.no_other)
    assert said.endswith(f"v from {one!r} to {other!r} of another content")


def test_a_name_with_a_newline_does_not_make_a_line_of_its_own():
    name = "a\n::error::b"
    first, second = two(
        f"""CREATE TABLE "{name}"("{name}", "{name}2"); CREATE TABLE still("{name}");
            INSERT INTO "{name}" VALUES (1, 1), (2, CAST(x'ff' AS TEXT)), (3, 3);""",
        f"""UPDATE "{name}" SET "{name}" = 5 WHERE rowid = 1; CREATE VIEW "{name}v" AS SELECT 1;
            DELETE FROM "{name}" WHERE rowid = 2; INSERT INTO "{name}" VALUES (4, 4);""",
    )
    changes = Changes(first, second)
    messages = [
        refused(AssertionError, changes.no_other),
        refused(AssertionError, changes.inserted, name, {name: 9}),
        refused(AssertionError, changes.updated, name, {name: 5}, was={name: 2}),
        refused(ValueError, changes.updated, name, {"other": 5}),
        refused(ValueError, changes.updated, "still", {name + "?": 5}),
        refused(NotEvaluatedError, changes.deleted, name, {"rowid": 2}, was={name + "2": 5}),
        refused(NotEvaluatedError, Changes(first, second).deleted, name, {name + "2": 5}),
    ]
    changes.updated(name, {"rowid": 1})
    messages.append(refused(AssertionError, changes.no_other))
    for message in messages:
        assert "a\\n::error::b" in message
        assert not any(line.startswith("::error::") for line in message.splitlines())


def test_a_value_no_column_holds_is_an_error_of_the_caller():
    first, second = two(USERS, "UPDATE users SET plan = 1 WHERE id = 1;")
    changes = Changes(first, second)
    for value, error, said in (
        (True, TypeError, "write 1 and not True"),
        (float("nan"), ValueError, "write None"),
        (2**63, ValueError, "64 bits"),
        (bytearray(b"x"), TypeError, "bytearray"),
        ([], TypeError, "list"),
    ):
        assert said in refused(error, changes.updated, "users", {"id": value})
        assert said in refused(error, changes.updated, "users", {"id": 1}, was={"plan": value})
        assert said in refused(error, changes.updated, "users", {"id": 1}, now={"plan": value})
    changes.updated("users", {"id": 1}, now={"plan": 1})


def test_what_is_compared_is_what_sqlite_stored():
    first = forklite.Database().head.execute(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, i INTEGER, r REAL, s TEXT, v)"
    )
    row = (1, "5", 5, 5, float("nan"))
    second = first.execute("INSERT INTO t VALUES (?, ?, ?, ?, ?)", row)
    changes = Changes(first, second)
    changes.inserted("t", {"id": 1}, now={"i": 5, "r": 5.0, "s": "5", "v": None})

    # A zero with a sign is a zero: writing the one over the other is no
    # change, and either is expected with either.
    zero = second.execute("UPDATE t SET v = ?", (0.0,))
    signed = zero.execute("UPDATE t SET v = ?", (-0.0,))
    assert Changes(zero, signed).no_other() == ()
    for wanted in (0.0, -0.0):
        for to in (zero, signed):
            Changes(second, to).updated("t", {"id": 1}, was={"v": None}, now={"v": wanted})
    refused(AssertionError, Changes(second, zero).updated, "t", {"id": 1}, now={"v": 0})


def test_a_mistake_of_the_caller_is_not_a_failure():
    first, second = two(
        USERS
        + """CREATE TABLE still(k PRIMARY KEY, v, g AS (v + 1)) WITHOUT ROWID;
             CREATE TABLE quiet(v, g AS (v + 1));""",
        "UPDATE users SET name = 'Ada' WHERE id = 1;",
    )
    changes, same = Changes(first, second), Changes(first, first)
    for of in (changes, same):
        assert "called 'user'" in refused(ValueError, of.updated, "user", {"id": 1})
        assert "no column 'nme', but" in refused(ValueError, of.updated, "users", {"nme": "Ada"})
        refused(ValueError, of.updated, "users", {"id": 1}, was={"nme": "Ada"})
        refused(ValueError, of.updated, "users", {"id": 1}, now={"nme": "Ada"})
        # Neither a generated column nor a rowid that is not there.
        said = refused(ValueError, of.inserted, "quiet", {"g": 1})
        assert "has no column 'g', but v; generated columns are not compared" in said
        assert "but k, v;" in refused(ValueError, of.inserted, "still", {"rowid": 1})
        refused(AssertionError, of.inserted, "quiet", {"rowid": 1})
        # Names are written as the schema and a diff have them, whether or not
        # the table has a row that differs.
        for name in ("ID", "Name", "ROWID", "oid", "_rowid_"):
            assert f"no column {name!r}" in refused(ValueError, of.updated, "users", {name: 1})
        refused(ValueError, of.updated, "users", {})
        assert "name of a column" in refused(TypeError, of.updated, "users", {1: 1})
        refused(TypeError, of.updated, "users", 1)
        refused(TypeError, of.updated, "users", {"id": 1}, now="Ada")
        said = refused(ValueError, of.updated, "users", {"id": 1}, also=["nme"])
        assert "no column 'nme'" in said
        assert "(name,)" in refused(TypeError, of.updated, "users", {"id": 1}, also="name")
        said = refused(TypeError, of.updated, "users", {"id": 1}, also=[1])
        assert "name of a column" in said
        refused(ValueError, of.schema_added, "tables", "users")
    # A row that is new has nothing it was, and one that is gone is not now.
    refused(TypeError, changes.inserted, "users", {"id": 1}, was={"name": "Ada"})
    refused(TypeError, changes.deleted, "users", {"id": 1}, now={"name": "Ada"})
    for after in (first, second):
        assert "called 'user'" in refused(ValueError, Changes, first, after, accept=["user"])
        assert "(name,)" in refused(TypeError, Changes, first, after, accept="users")
        refused(TypeError, Changes, first, after, accept=[1])
        refused(TypeError, Changes, after, None)
        refused(TypeError, Changes, None, after)


# ---------------------------------------------------------------------------
# What could not be evaluated.


def test_the_error_is_one_of_the_package_and_not_a_failure():
    assert issubclass(NotEvaluatedError, forklite.Error)
    assert not issubclass(forklite.Error, AssertionError)
    assert not issubclass(NotEvaluatedError, AssertionError)


def test_a_diff_that_fails_is_told_as_it_is():
    first, second = two(USERS, "DELETE FROM users;")
    held = forklite.loads(first.to_bytes(), max_rows=2).head
    refused(forklite.LimitError, Changes, held, second)
    late = forklite.loads(first.to_bytes(), deadline=0.0).head
    refused(forklite.SqliteError, Changes, late, second)
    # A name in `accept` does not help where there is no diff.
    hidden = "CREATE TABLE hidden(rowid, _rowid_, oid);"
    first, second = two(hidden, "INSERT INTO hidden VALUES (1, 2, 3);")
    refused(forklite.SqliteError, Changes, first, second, accept=["hidden"])


def test_a_row_that_cannot_be_read_is_no_failure():
    first, second = two(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, CAST(x'ff' AS TEXT));",
        "DELETE FROM t;",
    )
    changes = Changes(first, second)
    said = refused(NotEvaluatedError, changes.deleted, "t", {"rowid": 1}, was={"v": "x"})
    assert "could not be read" in said and "UTF-8" in said
    # Its key is in the diff, and nothing is read for it.
    changes.deleted("t", {"rowid": 1})
    assert changes.no_other() == ()

    # The same of a column of an updated row that nobody named.
    second = first.execute("UPDATE t SET v = 'x'")
    changes = Changes(first, second)
    changes.updated("t", {"id": 1})
    assert "could not be read" in refused(NotEvaluatedError, changes.no_other)
    # A column that was named is not read again, whatever named it.
    for where, values in (
        ({"id": 1}, {"now": {"v": "x"}}),
        ({"v": "x"}, {"was": {"id": 1}}),
    ):
        changes = Changes(first, second)
        changes.updated("t", where, **values)
        assert changes.no_other() == ()
    # Nothing is read of a table that is accepted, or of a column in `also`.
    for accept, also in ((["t"], ()), ((), ["v"])):
        changes = Changes(first, second, accept=accept)
        changes.updated("t", {"id": 1}, also=also)
        assert changes.no_other() == ()


def test_a_limit_met_after_the_diff_is_told_as_it_is_and_with_the_table():
    first, second = two(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t VALUES (1, zeroblob(500));",
        "UPDATE t SET v = 1;",
    )
    held = forklite.loads(first.to_bytes(), max_bytes=300).head
    changes = Changes(held, second)
    said = [refused(forklite.LimitError, changes.updated, "t", {"id": 1}, was={"v": b""})]
    changes.updated("t", {"id": 1})
    said.append(refused(forklite.LimitError, changes.no_other))
    gone = Changes(held, second.execute("DELETE FROM t"))
    said.append(refused(forklite.LimitError, gone.deleted, "t", {"v": b""}))
    for each in said:
        assert "'t' in the first snapshot could not be read: " in each and "300 bytes" in each

    # Of a table with no row that differs the columns are asked for, and are
    # more rows than this database gives.
    first = forklite.loads(second.to_bytes(), max_rows=1).head
    said = refused(forklite.LimitError, Changes(first, first).inserted, "t", {"id": 1})
    assert "the columns of 't' could not be read: " in said and "1 row" in said

    # An error of SQLite keeps its codes too.
    class Late:
        def query(self, sql, params=()):
            endless = "WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n)"
            return late.query(f"{endless} SELECT max(i) FROM n")

    late = forklite.Database(deadline=0.0).head
    changes._before = Late()
    with pytest.raises(forklite.SqliteError, match="of 't' in the first") as stopped:
        changes.no_other()
    assert stopped.value.code == sqlite3.SQLITE_INTERRUPT


def test_a_row_that_is_updated_and_reads_as_it_did_is_not_told_as_checked():
    # SQLite gives both texts, which are no UTF-16, as one text in UTF-8.
    first, second = two(
        """PRAGMA encoding = 'UTF-16le'; CREATE TABLE t(id INTEGER PRIMARY KEY, v, w);
           INSERT INTO t VALUES (1, CAST(x'00D84100' AS TEXT), 1);""",
        "UPDATE t SET v = CAST(x'00D841DC' AS TEXT);",
    )
    for where in ({"id": 1}, {"rowid": 1}, {"w": 1}):
        changes = Changes(first, second)
        changes.updated("t", where)
        said = refused(NotEvaluatedError, changes.no_other)
        assert said == (
            "a diff has the row rowid=1 of 't' as updated, "
            "and every column of it reads as it did"
        )
    # With a value or a column beside it nobody looks.
    for values in ({"was": {"w": 1}}, {"now": {"w": 1}}, {"also": ["w"]}):
        changes = Changes(first, second)
        changes.updated("t", {"id": 1}, **values)
        assert changes.no_other() == ()


DOCS = "CREATE VIRTUAL TABLE docs USING fts5(body); CREATE TABLE t(v);"


def test_a_table_that_was_not_compared_is_never_passed_over():
    first, second = two(DOCS, "INSERT INTO docs VALUES ('one'); INSERT INTO t VALUES (1);")
    for after in (second, first.execute("INSERT INTO t VALUES (1)")):
        changes = Changes(first, after)
        changes.inserted("t", {"v": 1})
        said = refused(NotEvaluatedError, changes.no_other)
        assert "'docs': it is a virtual table" in said
        said = refused(NotEvaluatedError, changes.inserted, "docs", {"body": "one"})
        assert "it is a virtual table" in said
        # With the table its shadow tables are accepted, and no other.
        changes = Changes(first, after, accept=["docs"])
        assert "accounted for: 1\n  't', 1 inserted:" in refused(AssertionError, changes.no_other)
        changes.inserted("t", {"v": 1})
        assert changes.no_other() == ()
        refused(NotEvaluatedError, changes.inserted, "docs", {"body": "one"})
    # A shadow table is one a diff compares, and a row of it can be named.
    Changes(first, second).inserted("docs_content", {"id": 1}, now={"c0": "one"})
    # Its rows are left out for the virtual table alone.
    changes = Changes(first, second, accept=["t", "docs_content"])
    refused(NotEvaluatedError, changes.no_other)


def test_a_shadow_table_that_fits_two_virtual_tables_is_accepted_by_its_name():
    more = "CREATE VIRTUAL TABLE docs_a USING fts5(body);"
    first, second = two(DOCS + more, "INSERT INTO docs_a VALUES ('one');")
    both = ["docs", "docs_a"]
    said = refused(AssertionError, Changes(first, second, accept=both).no_other)
    assert "'docs_a_content', 1 inserted:" in said
    of = [t.name for t in first.diff_coverage(second).tables if t.name.startswith("docs_a_")]
    assert Changes(first, second, accept=both + of).no_other() == ()


def test_the_schema_of_a_virtual_table_is_one_row_when_it_is_accepted():
    nothing = "CREATE TABLE t(v);"
    made = DOCS.replace(nothing, "")
    # An index on a shadow table is of the application all the same.
    index = "CREATE INDEX mine ON docs_content(c0);"
    for setup, change, which in (
        (nothing, made + index, "schema_added"),
        (nothing + made + index, "DROP INDEX mine; DROP TABLE docs;", "schema_removed"),
    ):
        first, second = two(setup, change)
        changes = Changes(first, second, accept=["docs"])
        said = refused(AssertionError, changes.no_other)
        assert said.count("\n") == 3 and "index 'mine'" in said and "table 'docs'" in said
        getattr(changes, which)("table", "docs")
        getattr(changes, which)("index", "mine")
        assert changes.no_other() == ()
        refused(NotEvaluatedError, Changes(first, second).no_other)


def test_a_table_whose_kind_cannot_be_told_has_to_be_accepted_by_its_name():
    # A virtual table whose module nobody has, and what may be its shadow.
    with sqlite3.connect(":memory:", isolation_level=None) as conn:
        conn.execute("CREATE TABLE lost_data(v)")
        conn.execute("PRAGMA writable_schema=ON")
        sql = "CREATE VIRTUAL TABLE lost USING no_such(x)"
        conn.execute("INSERT INTO sqlite_schema VALUES ('table', 'lost', 'lost', 0, ?)", (sql,))
        first = forklite.loads(conn.serialize()).head
    conn.close()
    second = first.execute("INSERT INTO lost_data VALUES (1)")
    said = refused(NotEvaluatedError, Changes(first, second, accept=["lost"]).no_other)
    assert "'lost_data': what it is cannot be told" in said
    assert Changes(first, second, accept=["lost", "lost_data"]).no_other() == ()


class Told:
    """A coverage that says of one table what no version of the package does
    yet."""

    def __init__(self, coverage, name, word):
        self.same_image, self.outside = coverage.same_image, coverage.outside
        self.tables = [
            Table(each, word if each.name == name else each.not_compared)
            for each in coverage.tables
        ]


class Table:
    def __init__(self, table, word):
        self.name, self.table_class = table.name, table.table_class
        self.virtual_table, self.not_compared = table.virtual_table, word


def test_a_reason_nobody_knows_is_a_reason():
    first, second = two(USERS, "INSERT INTO users VALUES (4, 'Barbara', NULL);")

    def told(**options):
        changes = Changes(first, second, **options)
        changes._coverage = Told(changes._coverage, "users", "no_such_reason")
        changes._covered = {table.name: table for table in changes._coverage.tables}
        return changes

    for call, args in (("no_other", ()), ("inserted", ("users", {"id": 4}))):
        assert "'no_such_reason'" in refused(NotEvaluatedError, getattr(told(), call), *args)
    assert told(accept=["users"]).no_other() == ()


def test_what_a_sound_database_does_not_do_is_no_failure_either():
    # A row the first snapshot does not have, two rows of the schema for one
    # name, and an error of SQLite that is not about a name.
    first, second = two(USERS + "CREATE TABLE t(v);", "DELETE FROM users WHERE id = 1;")
    changes = Changes(first, second)
    changes._before = second
    said = refused(NotEvaluatedError, changes.deleted, "users", {"name": "Augusta"})
    assert "has 0 rows of 'users' with the key rowid=1, and not one" in said

    first, second = two("", "CREATE TABLE t(v);")
    changes = Changes(first, second)
    changes._diff = SimpleNamespace(schema_added=changes.diff.schema_added * 2)
    said = refused(NotEvaluatedError, changes.schema_added, "table", "t")
    assert "and 2 rows are it" in said

    class Fails:
        def query(self, sql, params=()):
            if sql.startswith("PRAGMA table_xinfo"):
                return [(0, "v", "", 0, None, 0, 0)]
            raise forklite.SqliteError("disk I/O error, says the test")

    changes = Changes(second, second.execute("CREATE TABLE u(v)"))
    changes._after = Fails()
    assert "disk" in refused(forklite.SqliteError, changes.inserted, "t", {"rowid": 1})


def test_a_table_whose_statement_changed_has_to_be_accepted():
    first, second = two(
        USERS + "CREATE TABLE t(v);",
        """ALTER TABLE users ADD COLUMN mail TEXT;
           UPDATE users SET mail = 'g@example.org' WHERE id = 2;
           INSERT INTO t VALUES (1);""",
    )
    for accept in ((), ("users",)):
        changes = Changes(first, second, accept=accept)
        for call in (changes.inserted, changes.updated, changes.deleted):
            said = refused(NotEvaluatedError, call, "users", {"id": 2})
            assert "its CREATE statement changed" in said
    said = refused(NotEvaluatedError, Changes(first, second).no_other)
    assert "'users': its CREATE statement changed" in said
    # Accepted, its rows are left out. Its two statements and the rows of the
    # other tables are not.
    changes = Changes(first, second, accept=["users"])
    said = refused(AssertionError, changes.no_other)
    assert "accounted for: 3" in said and said.count("table 'users'") == 2 and "'t', 1 ins" in said
    changes.schema_removed("table", "users")
    changes.schema_added("table", "users")
    changes.inserted("t", {"v": 1})
    assert changes.no_other() == ()
    # And the rows are read with a query on each.
    kept = "SELECT id, name, plan FROM users ORDER BY id"
    assert first.query(kept) == second.query(kept)


def test_a_table_that_is_gone_has_to_be_accepted_and_named():
    first, second = two(USERS, "DROP TABLE users;")
    changes = Changes(first, second)
    assert "only the first snapshot has it" in refused(NotEvaluatedError, changes.no_other)
    refused(NotEvaluatedError, changes.deleted, "users", {"id": 1})
    changes = Changes(first, second, accept=["users"])
    assert "schema_removed, 1:\n    table 'users'" in refused(AssertionError, changes.no_other)
    changes.schema_removed("table", "users")
    assert changes.no_other() == ()


def test_the_rows_of_an_accepted_table_are_left_out_also_when_it_was_compared():
    first, second = two(USERS, "DELETE FROM users WHERE id = 1; CREATE INDEX i ON users(name);")
    changes = Changes(first, second, accept=["users"])
    assert "accounted for: 1\n  schema_added" in refused(AssertionError, changes.no_other)
    refused(AssertionError, changes.deleted, "users", {"id": 2})
    changes.deleted("users", {"id": 1})
    changes.schema_added("index", "i")
    assert changes.no_other() == ()


def test_one_image_is_whole_and_nothing_of_it_differs():
    first, _ = two(DOCS + USERS, "")
    changes = Changes(first, first)
    assert changes.no_other() == ()
    refused(AssertionError, changes.inserted, "docs", {"body": "one"})
    # The same rows in another image have a virtual table nobody looked at.
    other = first.execute("INSERT INTO t VALUES (1)").execute("DELETE FROM t")
    assert first.diff(other).is_empty
    refused(NotEvaluatedError, Changes(first, other).no_other)


# ---------------------------------------------------------------------------
# What SQLite keeps for itself.

COUNTED = """
CREATE TABLE notes(id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT);
INSERT INTO notes(body) VALUES ('kept');
"""


def test_what_sqlite_keeps_is_left_out_and_named_unless_it_is_counted():
    first, second = two(
        COUNTED, "INSERT INTO notes(body) VALUES ('x'); DELETE FROM notes WHERE id = 2;"
    )
    assert Changes(first, second).no_other() == ("sqlite_sequence",)
    changes = Changes(first, second, count_sqlite=True)
    said = refused(AssertionError, changes.no_other)
    assert "'sqlite_sequence', 1 updated:\n    rowid=1, name='notes', seq=2" in said
    changes.updated("sqlite_sequence", {"name": "notes"}, was={"seq": 1}, now={"seq": 2})
    assert changes.no_other() == ("sqlite_sequence",)
    # It is not named where it does not differ.
    changes = Changes(first, first.execute("UPDATE notes SET body = 'y'"))
    changes.updated("notes", {"id": 1}, now={"body": "y"})
    assert changes.no_other() == ()
    # The rows are the same and the next one is not.
    add = "INSERT INTO notes(body) VALUES ('next')"
    ids = [snapshot.execute(add).query("SELECT max(id) FROM notes") for snapshot in (first, second)]
    assert ids == [[(2,)], [(3,)]]

    # A failure names it too.
    changes = Changes(first, second.execute(add))
    said = refused(AssertionError, changes.no_other)
    assert said.endswith("\nNot counted, and different too: sqlite_sequence")
    changes.inserted("notes", {"id": 3}, now={"body": "next"})
    assert changes.no_other() == ("sqlite_sequence",)


def test_a_table_of_sqlite_that_is_new_and_empty_differs():
    first, second = two("", "CREATE TABLE notes(id INTEGER PRIMARY KEY AUTOINCREMENT);")
    for a, b, which in ((first, second, "schema_added"), (second, first, "schema_removed")):
        changes = Changes(a, b, accept=() if a is first else ("notes",))
        getattr(changes, which)("table", "notes")
        assert changes.no_other() == ("sqlite_sequence",)


def test_the_schema_of_what_sqlite_keeps_is_left_out_with_it():
    first, second = two(
        "CREATE TABLE t(v UNIQUE); INSERT INTO t VALUES (1);",
        COUNTED + "CREATE TABLE u(v UNIQUE); ANALYZE;",
    )
    for a, b, which in ((first, second, "schema_added"), (second, first, "schema_removed")):
        gone = () if a is first else ("notes", "u")
        changes = Changes(a, b, accept=gone)
        for table in ("notes", "u"):
            getattr(changes, which)("table", table)
        if a is first:
            changes.inserted("notes", {"id": 1})
        kept = changes.no_other()
        assert kept[0] == "sqlite_sequence" and "sqlite_stat1" in kept
        # Counted, each is a change like any other, and so is the index SQLite
        # made for the one table that has a UNIQUE column.
        changes = Changes(a, b, accept={*gone, *kept}, count_sqlite=True)
        said = refused(AssertionError, changes.no_other)
        names = ["table 'notes'", "table 'u'", "index 'sqlite_autoindex_u_1' on 'u'"]
        assert all(name in said for name in [*names, *(f"table {name!r}" for name in kept)])
        if a is second:
            counted = Changes(a, b, accept=gone, count_sqlite=True)
            assert "'sqlite_stat1': only the first" in refused(NotEvaluatedError, counted.no_other)


def test_an_index_sqlite_made_is_left_out_with_its_table_and_not_alone():
    # Only a schema that was written to by hand lacks it.
    first, _ = two("CREATE TABLE t(v UNIQUE);", "")
    with sqlite3.connect(":memory:", isolation_level=None) as conn:
        conn.deserialize(first.to_bytes())
        conn.execute("PRAGMA writable_schema=ON")
        conn.execute("DELETE FROM sqlite_schema WHERE type = 'index'")
        second = forklite.loads(conn.serialize()).head
    conn.close()
    changes = Changes(first, second)
    said = refused(AssertionError, changes.no_other)
    assert "schema_removed, 1:\n    index 'sqlite_autoindex_t_1' on 't'" in said


# ---------------------------------------------------------------------------
# What the README says of a diff.


def test_a_diff_is_of_two_states_and_not_of_what_ran():
    first, second = two(
        """CREATE TABLE users(id INTEGER PRIMARY KEY, mail TEXT UNIQUE, name);
           INSERT INTO users VALUES (1, 'a@example.org', 'Ada'), (2, 'g@example.org', 'Grace');
           CREATE TABLE log(id INTEGER PRIMARY KEY, name);
           CREATE TRIGGER logs AFTER INSERT ON users
               BEGIN INSERT INTO log(name) VALUES (new.name); END;
           CREATE TABLE posts(id INTEGER PRIMARY KEY,
               author REFERENCES users ON DELETE CASCADE);
           INSERT INTO posts VALUES (7, 2);""",
        "PRAGMA user_version = 3; PRAGMA application_id = 9;",
    )
    # What a query has to say, as no diff does.
    assert Changes(first, second).no_other() == ()
    assert second.query("PRAGMA user_version") == [(3,)]
    assert second.query("PRAGMA application_id") == [(9,)]
    outside = " ".join(first.diff_coverage(second).outside)
    assert "user_version" in outside and "application_id" in outside

    # An UPDATE to the values that were there, a row written and taken away,
    # and one taken away and written again with its key.
    same = first.executescript(
        """UPDATE users SET name = name; DROP TRIGGER logs;
           INSERT INTO users VALUES (3, 'x', 'x'); DELETE FROM users WHERE id = 3;
           DELETE FROM log; DELETE FROM users WHERE id = 1;
           INSERT INTO users VALUES (1, 'a@example.org', 'Ada');"""
    )
    changes = Changes(first, same)
    changes.schema_removed("trigger", "logs")
    assert changes.no_other() == ()
    # Written again with another value it is a row that was updated.
    again = first.executescript(
        """DROP TRIGGER logs; DELETE FROM users WHERE id = 1;
           INSERT INTO users VALUES (1, 'a@example.org', 'Augusta');"""
    )
    changes = Changes(first, again)
    changes.updated("users", {"id": 1}, was={"name": "Ada"}, now={"name": "Augusta"})

    # What a trigger writes and what a cascade deletes are changes.
    more = first.execute("INSERT INTO users VALUES (3, 'b@example.org', 'Barbara')")
    changes = Changes(first, more.execute("DELETE FROM users WHERE id = 2"))
    changes.inserted("users", {"id": 3})
    changes.deleted("users", {"id": 2})
    said = refused(AssertionError, changes.no_other)
    assert "'log', 1 inserted:" in said and "'posts', 1 deleted:" in said
    changes.inserted("log", {"name": "Barbara"})
    changes.deleted("posts", {"id": 7}, was={"author": 2})
    assert changes.no_other() == ()

    # INSERT OR REPLACE writes a row again: with its key it is that row, and
    # with another key, in the place of the row a UNIQUE column finds, it is
    # another.
    replace = "INSERT OR REPLACE INTO users VALUES (?, 'a@example.org', 'Augusta')"
    changes = Changes(first, first.execute(replace, (1,)))
    changes.updated("users", {"id": 1}, was={"name": "Ada"}, now={"name": "Augusta"})
    changes = Changes(first, first.execute(replace, (5,)))
    changes.deleted("users", {"id": 1}, was={"name": "Ada"})
    changes.inserted("users", {"id": 5}, now={"name": "Augusta"})


@pytest.mark.parametrize("without_rowid", [False, True])
def test_a_row_written_again_is_the_same_row_by_the_key_of_the_diff(without_rowid):
    # With a key that is no integer the rowid tells the rows of a table that
    # has one, and a row that is written again gets the next.
    end = "WITHOUT ROWID" if without_rowid else ""
    first, _ = two(
        f"""CREATE TABLE tags(name TEXT PRIMARY KEY, n) {end};
            INSERT INTO tags VALUES ('a', 1), ('b', 2);""",
        "",
    )
    for n in (1, 9):
        changes = Changes(first, first.execute("INSERT OR REPLACE INTO tags VALUES ('a', ?)", (n,)))
        if not without_rowid:
            changes.deleted("tags", {"name": "a"}, was={"rowid": 1})
            changes.inserted("tags", {"name": "a"}, now={"rowid": 3, "n": n})
        elif n == 9:
            changes.updated("tags", {"name": "a"}, was={"n": 1}, now={"n": n})
        assert changes.no_other() == ()


def test_a_column_that_changed_and_that_nobody_named_is_a_change():
    first, second = two(USERS, "UPDATE users SET name = 'Ada', plan = 'paid' WHERE id = 1;")

    def updated(**values):
        changes = Changes(first, second)
        changes.updated("users", {"id": 1}, **values)
        return changes

    assert refused(AssertionError, updated(now={"name": "Ada"}).no_other) == (
        "changes that were not accounted for: 1\n"
        "  'users', 1 updated in another column too:\n"
        "    rowid=1: plan from 'free' to 'paid'"
    )
    said = refused(AssertionError, updated().no_other)
    assert said.endswith("rowid=1: name from 'Augusta' to 'Ada', plan from 'free' to 'paid'")
    # Named by what it was, by what it is, by either or by no value.
    for values in (
        {"was": {"name": "Augusta", "plan": "free"}},
        {"was": {"name": "Augusta"}, "now": {"plan": "paid"}},
        {"now": {"name": "Ada"}, "also": ("plan",)},
        {"also": ("name", "plan")},
        # One that did not change is no failure.
        {"now": {"name": "Ada", "plan": "paid"}, "also": ("id", "plan")},
    ):
        assert updated(**values).no_other() == ()
    # A call that failed named no column: the row is there once, as a whole.
    changes = Changes(first, second)
    refused(AssertionError, changes.updated, "users", {"id": 1}, now={"name": "Augusta"})
    assert "another column" not in refused(AssertionError, changes.no_other)
    # What `also` names is not looked at, and the rest is.
    assert "plan from" in refused(AssertionError, updated(also=("name",)).no_other)


def test_a_change_of_type_or_of_what_is_cut_is_a_change_of_the_column():
    long = "x" * 1_000
    first, second = two(
        f"""CREATE TABLE t(id INTEGER PRIMARY KEY, a, b, c, d);
            INSERT INTO t VALUES (1, 1, '{long}1', x'00', 'as it was');""",
        f"UPDATE t SET a = 1.0, b = '{long}2', c = x'01';",
    )
    changes = Changes(first, second)
    changes.updated("t", {"id": 1})
    said = refused(AssertionError, changes.no_other)
    assert "rowid=1: a from 1 to 1.0, b from 'xxx" in said
    assert said.count("(1001 characters)") == 2 and said.count(" of another content") == 2
    assert said.endswith(", c from a blob of 1 bytes to a blob of 1 bytes of another content")


def test_ten_rows_and_eight_columns_of_what_nobody_named_are_shown():
    columns = [f"c{i}" for i in range(20)]
    first = forklite.Database().head.execute(f"CREATE TABLE t({', '.join(columns)})")
    first = first.executemany("INSERT INTO t(c0) VALUES (?)", [(0,)] * 30)
    second = first.execute(f"UPDATE t SET {', '.join(f'{column} = 1' for column in columns)}")
    changes = Changes(first, second)
    for rowid in range(1, 31):
        changes.updated("t", {"rowid": rowid})
    said = refused(AssertionError, changes.no_other).split("\n")
    assert said[:2] == [
        "changes that were not accounted for: 30",
        "  't', 30 updated in another column too:",
    ]
    assert len(said) == 13 and said[-1] == "  ... and 20 more"
    assert all(row.count(" from ") == 8 and row.endswith(", ... and 12 more") for row in said[2:12])


def test_a_column_of_an_inserted_row_that_nobody_names_is_not_checked():
    first, second = two(USERS, "INSERT INTO users VALUES (4, 'Barbara', 'paid');")
    changes = Changes(first, second)
    changes.inserted("users", {"id": 4}, now={"name": "Barbara"})
    assert changes.no_other() == ()


# ---------------------------------------------------------------------------
# How a row is found.

# Values that Python takes for one, or that have one hash, and are not one.
ALIKE = st.sampled_from([0, 0.0, -0.0, 1, 1.0, "1", b"1", None, "", b"", 2**53, float(2**53)])


@settings(max_examples=60, deadline=None)
@given(
    rows=st.lists(st.tuples(ALIKE, ALIKE, ALIKE), min_size=1, max_size=12),
    asked=st.lists(
        st.dictionaries(st.sampled_from(["rowid", "a", "b", "c"]), ALIKE, min_size=1),
        min_size=1,
        max_size=6,
    ),
)
def test_the_rows_that_are_found_are_those_a_look_at_each_finds(rows, asked):
    """The rows of `inserted`, `updated` and `deleted` that `where` names, and
    their order, beside every row compared with it one by one."""
    none = forklite.Database().head.execute("CREATE TABLE t(a, b, c)")
    some = none.executemany("INSERT INTO t VALUES (?, ?, ?)", rows)
    other = some.execute("UPDATE t SET a = 'x' || rowid")
    for first, second, kind, has in (
        (none, some, "inserted", some),
        (some, none, "deleted", some),
        (other, some, "updated", some),
    ):
        changes = Changes(first, second)
        (table,) = changes.diff.tables
        there = has.query_dicts("SELECT rowid, a, b, c FROM t ORDER BY rowid")
        assert len(getattr(table, kind)) == len(there)
        for where in asked:
            wanted = [
                at
                for at, row in enumerate(there)
                if all(exactly([row[name]]) == exactly([value]) for name, value in where.items())
            ]
            assert changes._matching(table, kind, where) == wanted


class Either(str):
    """A text of the caller that is equal to more than itself."""

    def __eq__(self, other):
        return str(other).lower() == str(self).lower()

    __hash__ = None


def test_a_value_with_an_equality_of_its_own_is_asked_of_each_row():
    first, second = two(
        "CREATE TABLE t(k TEXT PRIMARY KEY, v) WITHOUT ROWID;",
        "INSERT INTO t VALUES ('One', 1), ('two', 2);",
    )
    changes = Changes(first, second)
    changes.inserted("t", {"k": "two"}, now={"v": 2})
    changes.inserted("t", {"k": Either("ONE")}, now={"v": 1})
    assert changes.no_other() == ()


NOT_UTF8 = "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b);"


def test_a_row_that_its_key_names_is_found_beside_one_that_cannot_be_read():
    """The key goes first, so of the rows that are gone only the one it names is
    read. By another column each is read, and every call says what it met."""
    first, second = two(
        NOT_UTF8 + "INSERT INTO t VALUES (1, 'x', 1), (2, CAST(x'ff' AS TEXT), 2);",
        "DELETE FROM t;",
    )
    changes = Changes(first, second)
    for _ in range(2):
        assert "column a" in refused(NotEvaluatedError, changes.deleted, "t", {"a": "x"})
    refused(AssertionError, changes.deleted, "t", {"rowid": 1, "a": "y"})
    changes.deleted("t", {"rowid": 1, "a": "x"}, was={"b": 1})


def test_an_error_is_of_the_first_column_that_the_caller_wrote():
    first, second = two(
        NOT_UTF8 + "INSERT INTO t VALUES (1, CAST(x'ff' AS TEXT), CAST(x'fe' AS TEXT));",
        "DELETE FROM t;",
    )
    for names in (["a", "b"], ["b", "a"]):
        where = dict.fromkeys(names, 1)
        said = refused(NotEvaluatedError, Changes(first, second).deleted, "t", where)
        assert f"column {names[0]} " in said


@pytest.mark.parametrize("named_by", ["id", "code"])
@pytest.mark.parametrize("kind", ["inserted", "updated", "deleted"])
def test_to_name_every_row_costs_by_the_rows_and_not_by_their_square(monkeypatch, kind, named_by):
    """The values that are compared, counted: by the key of the diff, and by a
    key the table declares and the diff does not go by."""
    empty = forklite.Database().head.execute(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, code TEXT UNIQUE, v)"
    )
    looked = []
    storage = testing._storage
    monkeypatch.setattr(testing, "_storage", lambda value: looked.append(1) or storage(value))

    def cost(count):
        rows = [(at, f"c{at}", at) for at in range(count)]
        some = empty.executemany("INSERT INTO t VALUES (?, ?, ?)", rows)
        first, second = {
            "inserted": (empty, some),
            "updated": (some.execute("UPDATE t SET v = v + 1"), some),
            "deleted": (some, empty),
        }[kind]
        changes = Changes(first, second)
        looked.clear()
        for id, code, v in rows:
            where = {"id": id} if named_by == "id" else {"code": code}
            getattr(changes, kind)("t", where, **{"was" if kind == "deleted" else "now": {"v": v}})
        spent = len(looked)
        assert changes.no_other() == ()
        return spent

    # Twice the rows, twice the work: the square would be four times.
    few, many = cost(100), cost(200)
    assert many <= 2 * few + 10
