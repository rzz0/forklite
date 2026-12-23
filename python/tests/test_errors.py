"""Which SQLite error it was: the two codes of a `SqliteError`.

A program that runs SQL it did not write has to tell a statement its policy
refused from one that ran out of time, one that is over its quota and one
that is simply wrong, and the message is no way to do it. The codes are held
to the standard `sqlite3` module: the same statement on a database with the
same contents fails there with the same extended code, which that module
gives as `sqlite_errorcode`, and the code is its low eight bits.
"""

import sqlite3

import pytest

import forklite

SCHEMA = """
CREATE TABLE users(
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    age INTEGER CHECK (age >= 0)
);
CREATE TABLE pairs(a, b, PRIMARY KEY (a, b)) WITHOUT ROWID;
CREATE TRIGGER no_bob BEFORE INSERT ON users WHEN new.name = 'Bob'
BEGIN SELECT RAISE(ABORT, 'no Bob'); END;
INSERT INTO users VALUES (1, 'Ada', 36), (2, 'Grace', 45);
INSERT INTO pairs VALUES (1, 1);
"""

# A statement that fails, the name of the extended code it fails with, and
# whether it returns nothing when it does not fail (so that `execute` may be
# asked as well as `query`). The names are those of the `sqlite3` module.
FAILING = [
    ("SELEKT 1", "SQLITE_ERROR"),
    ("SELECT * FROM missing", "SQLITE_ERROR"),
    ("SELECT nothing FROM users", "SQLITE_ERROR"),
    ("SELECT abs(-9223372036854775807 - 1)", "SQLITE_ERROR"),
    ("SELECT json_extract('{', '$.a')", "SQLITE_ERROR"),
    ("INSERT INTO users VALUES (3, 'Ada', 1)", "SQLITE_CONSTRAINT_UNIQUE"),
    ("INSERT INTO users VALUES (1, 'Alan', 1)", "SQLITE_CONSTRAINT_PRIMARYKEY"),
    ("INSERT INTO pairs VALUES (1, 1)", "SQLITE_CONSTRAINT_PRIMARYKEY"),
    ("INSERT INTO users VALUES (3, NULL, 1)", "SQLITE_CONSTRAINT_NOTNULL"),
    ("INSERT INTO users VALUES (3, 'Alan', -1)", "SQLITE_CONSTRAINT_CHECK"),
    ("UPDATE users SET age = -1", "SQLITE_CONSTRAINT_CHECK"),
    ("INSERT INTO users VALUES (3, 'Bob', 1)", "SQLITE_CONSTRAINT_TRIGGER"),
    ("INSERT INTO users VALUES ('three', 'Alan', 1)", "SQLITE_MISMATCH"),
    ("SELECT zeroblob(2000000000)", "SQLITE_TOOBIG"),
]


def image():
    stock = sqlite3.connect(":memory:")
    stock.executescript(SCHEMA)
    data = stock.serialize()
    stock.close()
    return data


def twin():
    stock = sqlite3.connect(":memory:", isolation_level=None)
    stock.executescript(SCHEMA)
    return stock


def ways(db):
    """Every method that runs one statement, on each object that has it."""
    base = db.head
    tx = base.begin()
    fork = base.fork()
    out = []
    for thing in (base, tx, fork):
        name = type(thing).__name__
        out += [
            (f"{name}.query", thing.query),
            (f"{name}.query_dicts", thing.query_dicts),
            (f"{name}.execute", thing.execute),
            (f"{name}.executemany", lambda sql, run=thing.executemany: run(sql, [()])),
            (f"{name}.executescript", thing.executescript),
        ]
    return out, tx, fork


@pytest.mark.parametrize("policy", ["dml_ddl", "trusted"])
def test_a_failing_statement_has_the_codes_the_standard_module_gives_it(policy):
    db = forklite.loads(image(), policy=policy)
    stock = twin()
    methods, tx, fork = ways(db)
    seen = set()
    for sql, name in FAILING:
        with pytest.raises(sqlite3.Error) as theirs:
            stock.execute(sql)
        # The table above is held to the twin, and the twin to the names of
        # the module.
        assert theirs.value.sqlite_errorname == name, sql
        extended = theirs.value.sqlite_errorcode
        assert extended == getattr(sqlite3, name), sql
        for where, run in methods:
            with pytest.raises(forklite.SqliteError) as ours:
                run(sql)
            assert ours.value.extended_code == extended, (where, sql)
            assert ours.value.code == extended & 0xFF, (where, sql)
            assert type(ours.value.code) is type(ours.value.extended_code) is int
        seen.add(extended)
    # The table tells codes apart: it is not one code many times.
    assert len(seen) >= 8
    assert any(code > 0xFF for code in seen)
    tx.rollback()
    fork.close()
    stock.close()


REFUSED = [
    ("PRAGMA cache_size = 10", "read_only"),
    ("ATTACH 'elsewhere.db' AS other", "read_only"),
    ("PRAGMA journal_mode = WAL", "read_only"),
    ("CREATE TEMP TABLE scratch(a)", "read_only"),
    ("DELETE FROM users", "read_only"),
    ("DROP TABLE users", "dml"),
    ("CREATE TABLE notes(body)", "dml"),
    ("COMMIT", "dml_ddl"),
]


def test_what_a_policy_refuses_fails_with_the_code_of_the_authorizer():
    for sql, policy in REFUSED:
        base = forklite.loads(image(), policy=policy).head
        with base.begin() as tx:
            for run in (
                base.query,
                base.query_dicts,
                base.execute,
                base.executescript,
                tx.query,
                tx.execute,
                tx.executescript,
            ):
                with pytest.raises(forklite.SqliteError) as refused:
                    run(sql)
                assert refused.value.code == sqlite3.SQLITE_AUTH, (policy, sql)
                assert refused.value.extended_code == sqlite3.SQLITE_AUTH, (policy, sql)
            tx.rollback()


def test_a_function_a_policy_refuses_fails_as_sqlite_fails_it_with_the_plain_code():
    # SQLite reports a function its authorizer denied as a mistake in the
    # SQL: `SQLITE_ERROR`, and a message that names the function. It is the
    # one refusal of a policy that the code alone does not tell from a typing
    # error. The standard module shows the same with an authorizer of its own.
    stock = twin()

    def no_function(action, *_):
        return sqlite3.SQLITE_DENY if action == sqlite3.SQLITE_FUNCTION else sqlite3.SQLITE_OK

    stock.set_authorizer(no_function)
    with pytest.raises(sqlite3.Error, match="not authorized to use function: upper") as theirs:
        stock.execute("SELECT upper(name) FROM users")
    assert theirs.value.sqlite_errorcode == sqlite3.SQLITE_ERROR
    stock.close()
    for policy in ("read_only", "dml", "dml_ddl"):
        base = forklite.loads(image(), policy=policy).head
        with base.begin() as tx:
            for run in (base.query, base.execute, base.executescript, tx.query, tx.execute):
                with pytest.raises(forklite.SqliteError, match="not authorized to use fun") as ours:
                    run("SELECT load_extension('nothing')")
                assert "load_extension" in str(ours.value)
                assert ours.value.code == ours.value.extended_code == sqlite3.SQLITE_ERROR
            tx.rollback()


def test_an_error_sqlite_did_not_report_has_no_code():
    base = forklite.loads(image()).head
    # The text is refused by the package, which runs one statement a call.
    with pytest.raises(forklite.SqliteError, match="Multiple statements") as many:
        base.query("SELECT 1; SELECT 2")
    assert (many.value.code, many.value.extended_code) == (None, None)
    # And so has an error made by hand, and the class itself.
    made = forklite.SqliteError("by hand")
    assert (made.code, made.extended_code) == (None, None)
    assert (forklite.SqliteError.code, forklite.SqliteError.extended_code) == (None, None)


def test_the_codes_are_of_one_error_and_of_no_other():
    base = forklite.loads(image()).head
    with pytest.raises(forklite.SqliteError) as first:
        base.execute("INSERT INTO users VALUES (3, 'Ada', 1)")
    with pytest.raises(forklite.SqliteError) as second:
        base.query("SELECT * FROM missing")
    with pytest.raises(forklite.SqliteError) as third:
        base.query("SELECT 1; SELECT 2")
    assert first.value.extended_code == sqlite3.SQLITE_CONSTRAINT_UNIQUE
    assert first.value.code == sqlite3.SQLITE_CONSTRAINT
    assert second.value.extended_code == second.value.code == sqlite3.SQLITE_ERROR
    assert third.value.code is None
    # The message is what it was before the codes came.
    assert str(first.value) == "UNIQUE constraint failed: users.name"
    assert first.value.args == ("UNIQUE constraint failed: users.name",)


def test_the_other_errors_of_the_package_have_no_code():
    db = forklite.loads(image(), max_rows=1)
    with pytest.raises(forklite.LimitError) as limit:
        db.head.query("SELECT id FROM users")
    with pytest.raises(forklite.InvalidImageError) as image_error:
        forklite.loads(b"not a database")
    for error in (limit.value, image_error.value):
        assert not hasattr(error, "code") and not hasattr(error, "extended_code")
