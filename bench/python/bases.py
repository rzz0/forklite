"""The databases the measurements start from, made again at every run.

A base is `tables` tables of equal length that fill about `mb` MiB. Each
has an integer key, two secondary indexes and a foreign key. The rows come
from SEED and from nothing else, so one version of SQLite makes the same
bytes every time; the digest of the file is told with the results.
"""

import hashlib
import math
import random
import sqlite3
from dataclasses import dataclass
from pathlib import Path

SEED = 1
SPAN = 1 << 20
# The bodies of the rows are pieces of this text.
TEXT = random.Random(SEED).randbytes(SPAN).hex()


@dataclass(frozen=True)
class Shape:
    mb: int
    tables: int = 20
    body: int = 200  # characters in the text of a row

    def __str__(self):
        tables = "1 table" if self.tables == 1 else f"{self.tables} tables"
        return f"{self.mb} MB, {tables}, rows of {self.body}"


@dataclass(frozen=True)
class Base:
    shape: Shape
    path: Path
    rows: int  # in each table; their ids are 1 to `rows`
    bytes: int
    sha256: str

    def __str__(self):
        return (
            f"{self.shape}: {self.rows} rows a table, {self.bytes / 2**20:.1f} MiB, "
            f"sha256 {self.sha256}"
        )


def create(table):
    """The first table refers to itself and each other one to the one before."""
    return (
        f"CREATE TABLE t{table}(id INTEGER PRIMARY KEY, "
        f"parent INTEGER NOT NULL REFERENCES t{max(table - 1, 0)}(id), "
        "n INTEGER NOT NULL, body TEXT NOT NULL)"
    )


def indexes(table):
    return [
        f"CREATE INDEX t{table}_parent ON t{table}(parent)",
        f"CREATE INDEX t{table}_n ON t{table}(n)",
    ]


def rows_of(shape, table, count):
    pick = random.Random(f"{SEED} {table}").random
    for row in range(1, count + 1):
        at = int(pick() * SPAN)
        yield row, 1 + int(pick() * row), int(pick() * 1_000_000), TEXT[at : at + shape.body]


def fill(conn, shape, rows):
    """Writes a base through `conn`: `rows[i]` are the rows of table i."""
    conn.execute("BEGIN")
    for table in range(shape.tables):
        conn.execute(create(table))
        conn.executemany(f"INSERT INTO t{table} VALUES (?, ?, ?, ?)", rows[table])
        for index in indexes(table):
            conn.execute(index)
    conn.execute("COMMIT")


def rows_that_fit(shape):
    """How many rows a table takes until it has its share of the pages.

    A table with its two indexes is three pages at least, so a thousand
    tables are more than 10 MiB. The size is told as it came out.
    """
    share = math.ceil(shape.mb * 256 / shape.tables)
    conn = sqlite3.connect(":memory:", isolation_level=None)
    for statement in [create(0), *indexes(0), "BEGIN"]:
        conn.execute(statement)
    count = 0
    for row in rows_of(shape, 0, 1 << 40):
        conn.execute("INSERT INTO t0 VALUES (?, ?, ?, ?)", row)
        if conn.execute("PRAGMA page_count").fetchone()[0] > share + 1:  # and the schema's
            break
        count += 1
    conn.close()
    return count


def make(shape, directory):
    path = Path(directory) / f"{shape.mb}mb_{shape.tables}t_{shape.body}.db"
    path.unlink(missing_ok=True)
    count = rows_that_fit(shape)
    conn = sqlite3.connect(path, isolation_level=None)
    conn.execute("PRAGMA journal_mode = OFF")
    conn.execute("PRAGMA synchronous = OFF")
    fill(conn, shape, [rows_of(shape, table, count) for table in range(shape.tables)])
    conn.close()
    with open(path, "rb") as file:
        digest = hashlib.file_digest(file, "sha256").hexdigest()
    return Base(shape, path, count, path.stat().st_size, digest)


class Bases:
    """Each base of a run, made when it is first asked for."""

    def __init__(self, directory):
        self.directory = directory
        self.made = {}
        self.asked = {}  # those of the part that runs, for its record

    def __call__(self, shape):
        if shape not in self.made:
            self.made[shape] = make(shape, self.directory)
        self.asked[shape] = self.made[shape]
        return self.made[shape]
