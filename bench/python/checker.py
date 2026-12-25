"""Holds every way to the same two things, before anything is timed.

Each test found the base, by a dump of the schema and of every row; and it
answered and left behind what the same statements answer and leave on a
fresh copy of the file, run there with nothing but Python's sqlite3. What a
test committed is looked at after a rollback, so that a way that forgets to
commit is seen to.

`test_checker.py` plants ways that do these things wrong.
"""

import hashlib
import random
import shutil
import sqlite3
from pathlib import Path

import forklite

import ways

EACH = 3  # tests of each kind on each way, one after the other


def dump(rows):
    """A digest of the schema and one of each table. `rows` runs a query."""
    schema = rows("SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name")
    of = {"the schema": schema}
    for kind, name, _, _ in schema:
        if kind == "table":
            of[name] = rows(f"SELECT * FROM {name} ORDER BY id")
    return {name: hashlib.sha256(repr(list(r)).encode()).hexdigest() for name, r in of.items()}


def glance(rows, base):
    """What is asked at the end of each timed cell, where a dump would take
    too long: the schema, how many rows each table has, and the sums of the
    two columns the tests write."""
    seen = [rows("SELECT name, sql FROM sqlite_schema ORDER BY type, name")]
    for table in range(base.shape.tables):
        seen.append(rows(f"SELECT count(*), sum(n), sum(parent) FROM t{table}"))
    return seen


def differing(one, other):
    names = [name for name in {**one, **other} if one.get(name) != other.get(name)]
    return ", ".join(names[:3]) + (" and more" if len(names) > 3 else "")


def glance_at(base):
    """What `glance` should see, from the file itself."""
    conn = sqlite3.connect(base.path)
    seen = glance(lambda sql: conn.execute(sql).fetchall(), base)
    conn.close()
    return seen


def twin(base, test, job, directory, look=dump):
    """What `test` should answer, and the dump it should leave."""
    path = Path(directory) / "twin.db"
    shutil.copyfile(base.path, path)
    conn = sqlite3.connect(path, isolation_level=None)
    conn.execute("PRAGMA foreign_keys = ON")
    conn.execute("PRAGMA synchronous = OFF")
    for sql, params in test.writes(job):
        conn.execute(sql, params)
    asked = test.answer(job)
    answer = conn.execute(*asked).fetchall() if asked else None
    left = look(lambda sql: conn.execute(sql).fetchall())
    conn.close()
    path.unlink()
    return answer, left


def refuses_an_orphan(db):
    try:
        db.write("UPDATE t0 SET parent = 0 WHERE id = 1")
    except sqlite3.IntegrityError:
        return True
    except forklite.SqliteError as error:
        return error.code == sqlite3.SQLITE_CONSTRAINT
    return False


def check_one(way_class, name, base, directory, expected):
    """What is wrong with one test on one way, as a list of sentences."""
    wrong = []
    at_first = expected["base"]
    way = way_class(base, name, directory)
    try:
        for number, (job, (answer, left)) in enumerate(expected[name], start=1):
            say = f"{way.name}: {name}, test {number}"
            db = way.open()
            found = dump(db.rows)
            if found != at_first:
                wrong.append(f"{say} did not find the base: {differing(found, at_first)}")
            if ways.TESTS[name].run(db, job) != answer:
                wrong.append(f"{say} read other rows than its twin")
            if ways.TESTS[name].commits:
                db.drop_open()
            after = dump(db.rows)
            if after != left:
                wrong.append(f"{say} left other rows than its twin: {differing(after, left)}")
            way.close(db)
        db = way.open()
        found = dump(db.rows)
        if found != at_first:
            wrong.append(f"{way.name}: {name}, the last test left {differing(found, at_first)}")
        if not refuses_an_orphan(db):
            wrong.append(f"{way.name}: {name}, foreign keys are not enforced")
        way.close(db)
    finally:
        way.end()
    return wrong


def check(way_classes, base, directory, seed):
    """Runs the tests on every way. Returns what was held, for the record,
    and what was wrong."""
    expected = {}
    conn = sqlite3.connect(base.path)
    expected["base"] = dump(lambda sql: conn.execute(sql).fetchall())
    conn.close()
    for name, test in ways.TESTS.items():
        made = ways.jobs(base, EACH, f"check {seed} {name}")
        expected[name] = [(job, twin(base, test, job, directory)) for job in made]

    held, wrong = [], []
    for way_class in way_classes:
        names = [name for name in ways.TESTS if name not in way_class.cannot]
        random.Random(f"{seed} {way_class.name}").shuffle(names)
        found = [w for name in names for w in check_one(way_class, name, base, directory, expected)]
        wrong += found
        state = "WRONG" if found else "held"
        held.append(f"{way_class.name}: {state}, {EACH} tests each of {', '.join(sorted(names))}")
        for name, why in way_class.cannot.items():
            held.append(f"{way_class.name}: cannot run {name}: {why}")
    return held, wrong
