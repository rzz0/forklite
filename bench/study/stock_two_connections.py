"""Stock SQLite, two connections to one file, no branching involved.

Shows that a connection whose parsed schema is stale reports compile-time
errors from that stale schema, and keeps reporting them until some statement
of its own runs far enough to compare schema cookies. This is the baseline
against which the "unique cookie" variant of docs/correctness.md is
classified.

    python bench/study/stock_two_connections.py
"""
import os
import sqlite3
import tempfile

path = os.path.join(tempfile.mkdtemp(), "stale.db")
a = sqlite3.connect(path, isolation_level=None)
b = sqlite3.connect(path, isolation_level=None)
print("sqlite", sqlite3.sqlite_version)


def run(conn, sql):
    try:
        print(f"  {sql!r:45} -> {conn.execute(sql).fetchall()}")
    except sqlite3.Error as error:
        print(f"  {sql!r:45} -> ERROR {error}")


a.execute("CREATE TABLE n(x, y)")
a.execute("INSERT INTO n VALUES (1, 2)")
print("b parses the two-column schema:")
run(b, "SELECT * FROM n")
a.execute("ALTER TABLE n ADD COLUMN z")
print("a added a column; b, still holding the old schema:")
run(b, "INSERT INTO n VALUES (5, 6, 7)")
run(b, "INSERT INTO n VALUES (5, 6, 7)")
print("a statement of b that runs makes it reload:")
run(b, "SELECT count(*) FROM n")
run(b, "INSERT INTO n VALUES (5, 6, 7)")

a.execute("CREATE INDEX i ON n(x)")
run(b, "SELECT count(*) FROM n")
a.execute("DROP INDEX i")
print("a dropped index i; b, still holding it:")
run(b, "CREATE INDEX i ON n(y)")
run(b, "CREATE INDEX i ON n(y)")
