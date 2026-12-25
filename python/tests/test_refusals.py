"""What the error of a refused statement says, and when it says nothing.

SQLite says `not authorized`, and not that a policy did it, which one, or what
the way out is. The package adds that after the words of SQLite, and changes
neither the class nor the codes. Half of what is held here is where nothing may
be added: SQLite has the same code and the same words for a savepoint that a
quota refuses, and other errors can begin with a name that somebody gave a table.
"""

import sqlite3

import pytest

import forklite
from forklite.env import Environment

AUTH, ERROR = sqlite3.SQLITE_AUTH, sqlite3.SQLITE_ERROR
POLICIES = ["read_only", "dml", "dml_ddl"]
FORK = "a Fork (Snapshot.fork) has none"
WIDER = "a wider policy= may, and "
PLAIN = "not authorized"
FUNCTION = "not authorized to use function: "
# An ordinary error can begin with the name of a table, and this is one.
LIKE_A_REFUSAL = FUNCTION + "x"

SCHEMA = f"""
CREATE TABLE t(id INTEGER PRIMARY KEY, v);
INSERT INTO t VALUES (1, 'a'), (2, 'b');
CREATE VIEW calls AS SELECT total_changes() FROM t;
CREATE TABLE checked(a CHECK (total_changes() >= 0));
CREATE TABLE kept(a, b AS (fts5_source_id()) STORED);
CREATE VIRTUAL TABLE pages USING dbstat;
CREATE VIRTUAL TABLE words USING fts4(word);
INSERT INTO words VALUES ('one');
CREATE VIRTUAL TABLE boxes USING rtree(id, low, high);
CREATE VIRTUAL TABLE "{LIKE_A_REFUSAL}" USING fts5(body, content='', columnsize=0);
CREATE TRIGGER says BEFORE DELETE ON t WHEN old.id = 1
BEGIN SELECT RAISE(ABORT, 'not authorized'); END;
CREATE TRIGGER says_more BEFORE DELETE ON t WHEN old.id = 2
BEGIN SELECT RAISE(ABORT, '{LIKE_A_REFUSAL}'); END;
"""


def made():
    """On a fork: the policies refuse some of the schema."""
    with forklite.Database().fork() as fork:
        fork.executescript(SCHEMA)
        return fork.snapshot().to_bytes()


IMAGE = made()

# A statement, the last policy that refuses it, and the words and the code it
# fails with in SQLite.
REFUSED = [
    ("PRAGMA journal_mode = WAL", "dml_ddl", PLAIN, AUTH),
    ("PRAGMA integrity_check", "dml_ddl", PLAIN, AUTH),
    ("SELECT * FROM pragma_journal_mode", "dml_ddl", PLAIN, AUTH),
    ("ATTACH ':memory:' AS other", "dml_ddl", PLAIN, AUTH),
    ("CREATE TEMP TABLE scratch(a)", "dml_ddl", PLAIN, AUTH),
    ("CREATE VIRTUAL TABLE made USING fts5(body)", "dml_ddl", PLAIN, AUTH),
    ("COMMIT", "dml_ddl", PLAIN, AUTH),
    ("ROLLBACK", "dml_ddl", PLAIN, AUTH),
    ("DROP TABLE t", "dml", PLAIN, AUTH),
    ("CREATE TABLE made(a)", "dml", PLAIN, AUTH),
    ("INSERT INTO t(v) VALUES ('c')", "read_only", PLAIN, AUTH),
    ("SAVEPOINT s", "read_only", PLAIN, AUTH),
    # Its module compiles a write to read it.
    ("SELECT * FROM boxes", "read_only", PLAIN, AUTH),
    # A function has the code of a typing error.
    ("SELECT load_extension('nothing')", "dml_ddl", FUNCTION + "load_extension", ERROR),
    ('SELECT "Total_Changes"()', "dml_ddl", FUNCTION + "Total_Changes", ERROR),
    ("SELECT * FROM calls", "dml_ddl", FUNCTION + "total_changes", ERROR),
    ("SELECT b FROM kept", "dml_ddl", FUNCTION + "fts5_source_id", ERROR),
]


# With a quota the error of these is not explained: it may be the quota's.
MAYBE_THE_QUOTAS = ("ROLLBACK", "SAVEPOINT s")


def under(policy):
    return POLICIES[: POLICIES.index(policy) + 1]


def said(words, policy):
    wider = "" if policy == "dml_ddl" else WIDER
    return f'{words}: the policy of the database, "{policy}", does not allow it; {wider}{FORK}'


def ways(thing):
    """Every method of a snapshot, a transaction or a fork that runs SQL."""
    yield thing.query
    yield thing.query_dicts
    yield thing.execute
    yield lambda sql: thing.executemany(sql, [()])
    yield thing.executescript
    if not isinstance(thing, forklite.Fork):
        yield thing.query_preview


def error(run, sql):
    with pytest.raises(forklite.SqliteError) as raised:
        run(sql)
    assert type(raised.value) is forklite.SqliteError
    return str(raised.value), raised.value.code, raised.value.extended_code


@pytest.mark.parametrize("quota", [None, 4096])
@pytest.mark.parametrize("policy", POLICIES)
def test_a_refusal_names_the_policy_and_the_way_out(policy, quota):
    db = forklite.loads(IMAGE, policy=policy, quota_pages=quota)
    ran = 0
    for sql, last, words, code in REFUSED:
        if policy not in under(last) or (quota and sql in MAYBE_THE_QUOTAS):
            continue
        wanted = (said(words, policy), code, code)
        for run in ways(db.head):
            assert error(run, sql) == wanted, sql
        with db.head.begin() as tx:
            for run in ways(tx):
                assert error(run, sql) == wanted, sql
        ran += 1
    assert ran >= 11


@pytest.mark.parametrize("policy", POLICIES)
def test_what_an_episode_raises_and_keeps_names_the_policy(policy):
    env = Environment.loads(IMAGE, policy=policy)
    for sql, last, words, code in REFUSED:
        # An environment has a quota unless it is told not to.
        if policy not in under(last) or sql in MAYBE_THE_QUOTAS:
            continue
        wanted = said(words, policy)
        episode = env.episode()
        record = episode.record()
        for run in (episode.sql, episode.sql_preview):
            assert error(run, sql) == (wanted, code, code), sql
        assert [(e.ended, e.message, e.code) for e in record.events] == [
            ("refused", wanted, code)
        ] * 2
        assert episode.stats()["refused"] == 2
        (outcome,) = env.map(lambda episode, sql: episode.sql(sql), [sql])
        assert outcome.error_message == wanted
        assert outcome.error_text.endswith(f"SqliteError: {wanted}\n")


def test_the_way_out_is_one():
    db = forklite.loads(IMAGE)
    for sql, _last, _words, _code in REFUSED:
        with db.head.fork() as fork:
            if "load_extension" in sql:
                # SQLite has the loading off, and nobody's policy did that.
                assert error(fork.query, sql) == (PLAIN, ERROR, ERROR)
            else:
                if sql in ("COMMIT", "ROLLBACK"):
                    fork.execute("BEGIN")
                fork.query(sql)


@pytest.mark.parametrize("policy", POLICIES)
def test_what_a_schema_uses_is_refused_in_the_words_there_were_and_by_name(policy):
    head = forklite.loads(IMAGE, policy=policy).head
    refused = [("SELECT name FROM pages", "module: dbstat")]
    if policy != "read_only":
        refused.append(("INSERT INTO checked VALUES (1)", "function: total_changes"))
    for sql, what in refused:
        for run in ways(head):
            text, code, extended = error(run, sql)
            assert text.startswith(f"not authorized to use {what}: ")
            assert text.endswith(
                "the policy of the database refuses it; a fork has no policy; "
                f'the policy of this database is "{policy}"'
            )
            assert code == extended == AUTH


def test_a_refusal_in_other_words_is_one_too():
    # `VACUUM` is refused at the `ATTACH` it runs, outside of a transaction.
    for policy in POLICIES:
        head = forklite.loads(IMAGE, policy=policy).head
        wanted = (said("authorization denied", policy), AUTH, AUTH)
        assert error(head.query, "VACUUM") == wanted
        text, code, _ = error(head.execute, "VACUUM")
        assert (text, code) == ("cannot VACUUM from within a transaction", ERROR)


def test_the_sql_is_not_in_the_message():
    # `rusqlite` puts it in the message of an error of the text.
    head = forklite.Database().head
    sql = "SELECT 'a secret', load_extension('nothing')"
    for run in ways(head):
        assert "secret" not in error(run, sql)[0]
    # The message of any other error is what it was.
    assert "SELECT missing" in error(head.query, "SELECT missing")[0]


def test_the_policy_named_is_that_of_the_database_the_snapshot_is_of():
    strict = forklite.loads(IMAGE, policy="read_only")
    loose = forklite.loads(IMAGE, policy="dml")
    strict.promote(loose.head)
    with loose.fork() as fork:
        for snapshot, policy in (
            (strict.head, "read_only"),
            (loose.head, "dml"),
            (fork.snapshot(), "dml"),
            (loose.head.execute("INSERT INTO t(v) VALUES ('c')"), "dml"),
        ):
            assert error(snapshot.query, "DROP TABLE t") == (said(PLAIN, policy), AUTH, AUTH)


# Text that sets, releases or goes back to a savepoint. A quota refuses it
# under every policy, so no policy is named.
SAVEPOINTS = [
    "SAVEPOINT s",
    "savepoint s",
    "RELEASE s",
    "Release Savepoint s",
    "ROLLBACK TO s",
    "ROLLBACK TRANSACTION TO SAVEPOINT s",
    "ROLLBACK TRANSACTION 'a;b' TO s",
    "ROLLBACK/**/TO s",
    "EXPLAIN SAVEPOINT s",
    "EXPLAIN QUERY PLAN SAVEPOINT s",
    "\ufeffSAVEPOINT s",
    " \t\n-- a comment; '\nSAVEPOINT s",
    "/* a ; ' \" [ comment */ SAVEPOINT s",
    "/**/SAVEPOINT s",
    ";;SAVEPOINT s",
]
# Scripts of a `SELECT` that no policy refuses and a savepoint. SQLite reads a
# parameter up to its closing parenthesis, and what is in there opens no text,
# no name and no comment.
AFTER_A_PARAMETER = [
    f"SELECT {parameter}; SAVEPOINT s"
    for parameter in (
        "$x(')",
        '$x(")',
        "@x([)",
        ":x(`)",
        "#x(')",
        "$x(/*)",
        "$x(--)",
        "$p::q('x)",
    )
]
# Statements a policy refuses, with one of the three words where it is no
# savepoint. That is not looked into: with a quota they are not explained.
WITH_A_WORD = [
    "ROLLBACK",
    "CREATE TEMP TABLE made(released)",
    "CREATE TEMP TABLE made AS SELECT 'a Rollback' AS a",
    'CREATE TEMP TABLE "savepoints"(a)',
    "CREATE TEMP TABLE made(a) /* release */",
    "CREATE TEMP TABLE made(a) -- SAVEPOINT s",
]
# And with none of them.
NO_SAVEPOINTS = [
    "COMMIT",
    "CREATE TEMP TABLE made(save, point, rolled, back)",
    "ATTACH ':memory:' AS other -- save point",
]


def first_step(thing):
    """The ways that take one statement and that take several."""
    return thing.query, thing.query_preview, thing.execute, thing.executescript


@pytest.mark.parametrize("policy", [*POLICIES, "trusted"])
def test_a_savepoint_that_a_quota_refuses_is_not_the_doing_of_a_policy(policy):
    bounded = forklite.loads(IMAGE, policy=policy, quota_pages=4096).head
    with bounded.begin() as tx:
        for sql in SAVEPOINTS:
            for thing in (bounded, tx):
                for run in first_step(thing):
                    if sql.startswith(";") and run != thing.executescript:
                        continue
                    assert error(run, sql) == (PLAIN, AUTH, AUTH), sql
    if policy == "trusted":
        return
    plain = forklite.loads(IMAGE, policy=policy).head
    for sql in WITH_A_WORD:
        for run, unbounded in zip(first_step(bounded), first_step(plain), strict=True):
            assert error(run, sql) == (PLAIN, AUTH, AUTH), sql
            assert error(unbounded, sql) == (said(PLAIN, policy), AUTH, AUTH), sql
    for sql in NO_SAVEPOINTS:
        for run in first_step(bounded):
            assert error(run, sql) == (said(PLAIN, policy), AUTH, AUTH), sql


@pytest.mark.parametrize("policy", ["dml", "dml_ddl"])
def test_a_savepoint_after_a_parameter_of_any_form_is_found(policy):
    bounded = forklite.loads(IMAGE, policy=policy, quota_pages=4096).head
    plain = forklite.loads(IMAGE, policy=policy).head
    for script in AFTER_A_PARAMETER:
        # Without the quota it runs, so it is the quota that refuses it.
        plain.executescript(script)
        assert error(bounded.executescript, script) == (PLAIN, AUTH, AUTH), script
        with bounded.begin() as tx:
            assert error(tx.executescript, script) == (PLAIN, AUTH, AUTH), script


def test_a_script_with_a_savepoint_does_not_say_which_statement_was_refused():
    script = "SELECT 1; ATTACH ':memory:' AS other; SAVEPOINT s"
    bounded = forklite.loads(IMAGE, quota_pages=4096).head
    assert error(bounded.executescript, script) == (PLAIN, AUTH, AUTH)
    # A function is not refused in the words of a savepoint.
    script = "SELECT load_extension('nothing'); SAVEPOINT s"
    wanted = said(FUNCTION + "load_extension", "dml_ddl")
    assert error(bounded.executescript, script)[0] == wanted
    # Without a quota nothing but the policy refuses a savepoint.
    plain = forklite.loads(IMAGE, policy="read_only").head
    for sql in SAVEPOINTS:
        assert error(plain.executescript, sql)[0] == said(PLAIN, "read_only"), sql


def test_nothing_is_said_of_a_policy_that_refuses_nothing():
    for quota in (None, 4096):
        db = forklite.loads(IMAGE, policy="trusted", quota_pages=quota)
        with db.fork() as fork, db.head.begin() as tx:
            for thing in (db.head, tx, fork):
                for run in ways(thing):
                    # The loading of extensions is off, whatever the policy.
                    sql = "SELECT load_extension('nothing')"
                    assert error(run, sql) == (PLAIN, ERROR, ERROR)
    # `optimize` of FTS4 sets a savepoint of its own, which the quota refuses
    # and no word of the statement tells.
    head = forklite.loads(IMAGE, policy="trusted", quota_pages=4096).head
    text, code, _ = error(head.query, "SELECT optimize(words) FROM words")
    assert code == AUTH and "policy" not in text


# An ordinary error with a name or a text of the caller's in it, and its code.
ORDINARY = [
    ("DELETE FROM t WHERE id = 1", sqlite3.SQLITE_CONSTRAINT_TRIGGER),
    ("DELETE FROM t WHERE id = 2", sqlite3.SQLITE_CONSTRAINT_TRIGGER),
    # Its message begins with the name of the table.
    (f'SELECT * FROM "{LIKE_A_REFUSAL}"', ERROR),
    (f'SELECT "{LIKE_A_REFUSAL}"()', ERROR),
    (f'SELECT * FROM "{LIKE_A_REFUSAL}2"', ERROR),
    (f'SELECT t."{LIKE_A_REFUSAL}" FROM t', ERROR),
    (f"SELECT json_extract('{{}}', '{LIKE_A_REFUSAL}')", ERROR),
    ('SELECT * FROM "not authorized"', ERROR),
    ("SELECT no_such_function()", ERROR),
    ("UPDATE sqlite_schema SET sql = 'not authorized'", ERROR),
]


@pytest.mark.parametrize("policy", ["dml", "dml_ddl"])
def test_an_ordinary_error_is_not_taken_for_a_refusal(policy):
    db = forklite.loads(IMAGE, policy=policy)
    trusted = forklite.loads(IMAGE, policy="trusted")
    texts = []
    for sql, code in ORDINARY:
        for run, reference in zip(ways(db.head), ways(trusted.head), strict=True):
            text, primary, extended = error(run, sql)
            assert (primary, extended) == (code & 0xFF, code), sql
            assert "policy" not in text, sql
            # It is, to the letter, what it is with no policy.
            assert error(reference, sql) == (text, primary, extended), sql
        texts.append(text)
    # Three of them do begin as a refusal does.
    assert texts[0] == PLAIN
    assert texts[1] == LIKE_A_REFUSAL
    assert texts[2] == f"{LIKE_A_REFUSAL}: table does not support scanning"


def test_an_ordinary_error_is_not_counted_as_a_refusal():
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    for sql, _code in ORDINARY:
        text = error(episode.sql, sql)[0]
        event = record.events[-1]
        assert (event.ended, event.message) == ("error", text), sql
    assert episode.stats()["refused"] == 0


def test_a_statement_with_parameters_is_told_too_and_its_message_is_not_kept():
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    with pytest.raises(forklite.SqliteError) as raised:
        episode.sql("SELECT load_extension(?)", ("nothing",))
    assert str(raised.value) == said(FUNCTION + "load_extension", "dml")
    assert (record.events[0].ended, record.events[0].message) == ("refused", None)
