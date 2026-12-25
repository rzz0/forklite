"""The ways to give each test its state, and the tests they are given.

A test is written once and runs on every way through the same few methods,
`rows`, `write`, `transaction` and `second`, each one call deep. A way says
in `cannot` which tests it cannot run and why.
"""

import mmap
import os
import random
import shutil
import sqlite3
from dataclasses import dataclass
from typing import Callable, NamedTuple

import forklite
from forklite.env import Environment

import bases

# --- the tests


class Job(NamedTuple):
    """What one test reads and writes, chosen before the clock starts."""

    page: str  # reads 100 rows
    span: tuple
    update: str  # writes 20 rows, their indexes and their foreign key
    change: tuple
    back: str  # reads those 20
    ids: tuple
    alter: str  # changes the schema
    fill: str
    back_new: str


def jobs(base, count, seed):
    """`count` jobs, each on a table and on rows of its own choice."""
    chance = random.Random(seed)
    texts = []
    marks = ", ".join("?" * 20)
    for t in range(base.shape.tables):
        texts.append(
            dict(
                page=f"SELECT id, parent, n, body FROM t{t} WHERE id BETWEEN ? AND ?",
                update=f"UPDATE t{t} SET n = n + ?, parent = ? WHERE id IN ({marks})",
                back=f"SELECT id, parent, n FROM t{t} WHERE id IN ({marks})",
                alter=f"ALTER TABLE t{t} ADD COLUMN extra INTEGER",
                fill=f"UPDATE t{t} SET extra = n + 1 WHERE id IN ({marks})",
                back_new=f"SELECT id, extra FROM t{t} WHERE id IN ({marks})",
            )
        )
    made = []
    for _ in range(count):
        first = chance.randint(1, base.rows - 99)
        ids = tuple(chance.sample(range(1, base.rows + 1), 20))
        change = (chance.randint(1, 1000), chance.randint(1, base.rows), *ids)
        text = chance.choice(texts)
        made.append(Job(span=(first, first + 99), change=change, ids=ids, **text))
    return made


def _read(db, job):
    return db.rows(job.page, job.span)


def _write(db, job):
    db.write(job.update, job.change)
    return db.rows(job.back, job.ids)


def _commit(db, job):
    db.transaction(job.update, job.change)
    return db.rows(job.back, job.ids)


def _twice(db, job):
    db.transaction(job.update, job.change)
    db.transaction(job.update, job.change)
    return db.rows(job.back, job.ids)


def _schema(db, job):
    db.write(job.alter)
    db.write(job.fill, job.ids)
    return db.rows(job.back_new, job.ids)


def _second(db, job):
    other = db.second()
    try:
        db.transaction(job.update, job.change)
        return other.rows(job.back, job.ids)
    finally:
        other.close()


@dataclass(frozen=True)
class Test:
    what: str
    run: Callable
    # The same work as bare statements and a query, for the checker.
    writes: Callable = lambda job: []
    answer: Callable = lambda job: None
    commits: bool = False


def _update(job):
    return (job.update, job.change)


def _back(job):
    return (job.back, job.ids)


TESTS = {
    "nothing": Test("no statement at all", lambda db, job: None),
    "read": Test("a read of 100 rows", _read, answer=lambda job: (job.page, job.span)),
    "write": Test(
        "a write of 20 rows that the test does not commit",
        _write,
        lambda job: [_update(job)],
        _back,
    ),
    "commit": Test(
        "a write of 20 rows in one transaction, committed",
        _commit,
        lambda job: [_update(job)],
        _back,
        commits=True,
    ),
    "twice": Test(
        "that write committed twice",
        _twice,
        lambda job: [_update(job)] * 2,
        _back,
        commits=True,
    ),
    "schema": Test(
        "a column added, and written in 20 rows",
        _schema,
        lambda job: [(job.alter, ()), (job.fill, job.ids)],
        lambda job: (job.back_new, job.ids),
    ),
    "second": Test(
        "a write committed, and read on a second connection opened before it",
        _second,
        lambda job: [_update(job)],
        _back,
        commits=True,
    ),
}

# --- what a test is handed


class Stock:
    """A connection of Python's sqlite3, in autocommit."""

    def __init__(self, conn, address=None):
        self.conn = conn
        self.address = address

    def rows(self, sql, params=()):
        return self.conn.execute(sql, params).fetchall()

    def write(self, sql, params=()):
        self.conn.execute(sql, params)

    def transaction(self, sql, params):
        self.conn.execute("BEGIN")
        self.conn.execute(sql, params)
        self.conn.execute("COMMIT")

    def second(self):
        return Stock(connect(self.address))

    def drop_open(self):
        """Rolls back what was not committed. For the checker."""
        if self.conn.in_transaction:
            self.conn.execute("ROLLBACK")

    def close(self):
        self.conn.close()


class StockInside(Stock):
    """A connection with a transaction open around the test, whose own
    transaction is a savepoint in it."""

    def transaction(self, sql, params):
        self.conn.execute("SAVEPOINT test")
        self.conn.execute(sql, params)
        self.conn.execute("RELEASE test")

    def drop_open(self):
        try:
            self.conn.execute("ROLLBACK TO test")
            self.conn.execute("RELEASE test")
        except sqlite3.OperationalError:
            pass  # it was released


class OnFork:
    def __init__(self, fork):
        self.fork = fork

    def rows(self, sql, params=()):
        return self.fork.query(sql, params)

    def write(self, sql, params=()):
        self.fork.execute(sql, params)

    def transaction(self, sql, params):
        self.fork.execute("BEGIN")
        self.fork.execute(sql, params)
        self.fork.execute("COMMIT")

    def drop_open(self):
        try:
            self.fork.execute("ROLLBACK")
        except forklite.SqliteError:
            pass  # no transaction is open

    def close(self):
        self.fork.close()


class OnTransaction:
    """A pooled transaction. After a commit the test goes on from what was
    committed, and a further write is a transaction of its own."""

    def __init__(self, base):
        self.base = base
        self.tx = base.begin()
        self.now = self.tx

    def rows(self, sql, params=()):
        return self.now.query(sql, params)

    def write(self, sql, params=()):
        self.tx.execute(sql, params)

    def transaction(self, sql, params):
        tx = self.tx or self.now.begin()
        tx.execute(sql, params)
        self.now = tx.commit()
        self.tx = None

    def drop_open(self):
        if self.tx:
            self.tx.rollback()
            self.tx, self.now = None, self.base

    def close(self):
        if self.tx:
            self.tx.rollback()


class OnEpisode:
    """An episode, where each statement is a transaction."""

    def __init__(self, episode):
        self.episode = episode

    def rows(self, sql, params=()):
        return self.episode.sql(sql, params)

    def write(self, sql, params=()):
        self.episode.sql(sql, params)

    def transaction(self, sql, params):
        self.episode.sql(sql, params)

    def drop_open(self):
        pass

    def close(self):
        pass


# --- the ways


def connect(address, foreign_keys=True, **options):
    """A stock connection that enforces foreign keys, as forklite's do."""
    uri = str(address).startswith("file:")
    conn = sqlite3.connect(address, isolation_level=None, uri=uri, **options)
    if foreign_keys:
        conn.execute("PRAGMA foreign_keys = ON")
    return conn


def in_memory(base, **options):
    """A base in the memory of one stock connection."""
    conn = connect(":memory:", **options)
    file = sqlite3.connect(base.path)
    file.backup(conn)
    file.close()
    return conn


NOT_COMMITTED = "the test commits, and the reset is a ROLLBACK"
ONE_CONNECTION = "a second connection does not reach it"


class Way:
    """Made once for all tests of a cell, which are all `test`."""

    name = ""
    cannot = {}

    def __init__(self, base, test, directory):
        raise NotImplementedError

    def open(self):
        raise NotImplementedError

    def close(self, db):
        db.close()

    def end(self):
        pass


class Rollback(Way):
    name = "stock, BEGIN and ROLLBACK"
    cannot = dict.fromkeys(["commit", "twice", "second"], NOT_COMMITTED)
    handle = Stock
    options = {}

    def __init__(self, base, test, directory):
        self.db = self.handle(in_memory(base, **self.options))

    def open(self):
        self.db.conn.execute("BEGIN")
        return self.db

    def close(self, db):
        db.conn.execute("ROLLBACK")

    def end(self):
        self.db.close()


class Savepoint(Rollback):
    """The recipe of many suites: the transaction of the test is a savepoint
    in the one that is rolled back."""

    name = "stock, ROLLBACK, commits as savepoints"
    cannot = {"second": ONE_CONNECTION}
    handle = StockInside


class Deserialize(Way):
    name = "stock, deserialize"
    cannot = {"second": ONE_CONNECTION}

    def __init__(self, base, test, directory):
        self.image = base.path.read_bytes()

    def open(self):
        conn = connect(":memory:")
        conn.deserialize(self.image)
        return Stock(conn)


class DeserializeMapping(Way):
    """`Deserialize` without the image in memory of its own: it is copied from
    a mapping of the file."""

    name = "stock, deserialize from a mapping"
    cannot = {"second": ONE_CONNECTION}

    def __init__(self, base, test, directory):
        with open(base.path, "rb") as file:
            self.image = mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ)

    def open(self):
        conn = connect(":memory:")
        conn.deserialize(self.image)
        return Stock(conn)

    def end(self):
        self.image.close()


def new_in_memory(test, number, **options):
    """A new database in memory; for the test that opens a second connection,
    one that has a name in this process, which SQLite calls `memdb`."""
    if test != "second":
        return Stock(connect(":memory:", **options))
    address = f"file:/bench-{number}?vfs=memdb"
    return Stock(connect(address, **options), address)


class Backup(Way):
    name = "stock, backup from a template"

    def __init__(self, base, test, directory):
        self.template = in_memory(base)
        self.test, self.number = test, 0

    def open(self):
        self.number += 1
        db = new_in_memory(self.test, self.number)
        self.template.backup(db.conn)
        return db

    def end(self):
        self.template.close()


class BackupOfFile(Backup):
    """`Backup` without the template in memory: the pages come from the file."""

    name = "stock, backup from the file"

    def __init__(self, base, test, directory):
        self.template = sqlite3.connect(base.path)
        self.test, self.number = test, 0


class CopyOfFile(Way):
    """On the copy, which nobody keeps, nothing waits for the disk."""

    name = "stock, copy of a file"

    def __init__(self, base, test, directory):
        self.template, self.directory, self.number = base.path, directory, 0

    def open(self):
        self.number += 1
        path = os.path.join(self.directory, f"test-{self.number}.db")
        shutil.copy2(self.template, path)  # the copy of the system, where it has one
        conn = connect(path)
        conn.execute("PRAGMA synchronous = OFF")
        conn.execute("PRAGMA journal_mode = MEMORY")
        return Stock(conn, path)

    def close(self, db):
        db.close()
        os.unlink(db.address)


class WrittenAgain(Way):
    """The rows wait as Python objects; what is timed is their writing. The
    foreign keys are turned on after it, as these rows are known to be right."""

    name = "stock, schema and rows written again"

    def __init__(self, base, test, directory):
        self.shape = base.shape
        self.rows = [
            list(bases.rows_of(self.shape, table, base.rows)) for table in range(self.shape.tables)
        ]
        self.test, self.number = test, 0

    def open(self):
        self.number += 1
        db = new_in_memory(self.test, self.number, foreign_keys=False)
        bases.fill(db.conn, self.shape, self.rows)
        db.conn.execute("PRAGMA foreign_keys = ON")
        return db


class AFork(Way):
    name = "forklite, a fork"
    cannot = {"second": ONE_CONNECTION}

    def __init__(self, base, test, directory):
        self.base = forklite.load(base.path).head

    def open(self):
        return OnFork(self.base.fork())


class ATransaction(Way):
    name = 'forklite, a pooled transaction, "trusted"'
    cannot = {"second": ONE_CONNECTION}

    def __init__(self, base, test, directory):
        self.base = forklite.load(base.path, policy="trusted").head

    def open(self):
        return OnTransaction(self.base)


class AnEpisode(Way):
    """With the deadline and the quota of `Environment.load`. Its policy
    refuses to change the schema unless told, so that test tells it."""

    name = "forklite, an episode"
    cannot = {"second": ONE_CONNECTION}

    def __init__(self, base, test, directory):
        policy = "dml_ddl" if test == "schema" else "dml"
        self.environment = Environment.load(base.path, policy=policy)

    def open(self):
        return OnEpisode(self.environment.episode())


class FewStatements(Rollback):
    """`Rollback` with as many compiled statements kept as forklite keeps,
    where Python's sqlite3 keeps 128."""

    name = "stock, BEGIN and ROLLBACK, 16 statements"
    options = {"cached_statements": 16}


class OneFork(Way):
    """No way to use the library: beside `Rollback`, it tells what is not the
    cost of a fork. Between the two are another build of SQLite, another
    binding, the page tree in place of SQLite's own pages in memory, a page
    cache of 256 pages, and a cache of 16 statements."""

    name = "one fork for all, BEGIN and ROLLBACK"
    cannot = Rollback.cannot

    def __init__(self, base, test, directory):
        self.db = OnFork(forklite.load(base.path).head.fork())

    def open(self):
        self.db.fork.execute("BEGIN")
        return self.db

    def close(self, db):
        db.fork.execute("ROLLBACK")

    def end(self):
        self.db.close()


WAYS = [
    Rollback,
    Savepoint,
    Deserialize,
    Backup,
    CopyOfFile,
    WrittenAgain,
    AFork,
    ATransaction,
    AnEpisode,
]
# The two that copy from the file, for what they do not hold; they are not timed.
FROM_THE_FILE = [DeserializeMapping, BackupOfFile]
# One connection for all tests, on each side.
KEPT = [Rollback, FewStatements, OneFork]
CHECKED = list(dict.fromkeys([*WAYS, *FROM_THE_FILE, *KEPT]))

NOT_RUN = {
    "stock, a cloning copy of a file": "NTFS has none, and neither have the usual containers",
    "forkdb, a branch": "not installed: it would be a new dependency of the measurements",
    "Offshoot, a branch": "not installed, and not read yet",
}

