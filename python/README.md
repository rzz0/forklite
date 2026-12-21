# forklite for Python

Forkable in-memory SQLite databases with copy-on-write snapshots. This package
is a binding to the Rust crate in the same repository, with SQLite compiled
in. See the [repository README](../README.md) for what the library is and
where it is not the right tool.

**Status: not released.** The names below may still change.

```python
import forklite

db = forklite.load("app.db")          # or forklite.Database() for an empty one
base = db.head                        # a snapshot: it never changes

rows = base.query("SELECT name FROM users WHERE id = ?", (1,))
child = base.execute("UPDATE users SET name = ? WHERE id = ?", ("Ada", 1))

with base.begin() as tx:              # several statements, one transaction
    tx.execute("DELETE FROM users WHERE id = ?", (2,))
    left = tx.query("SELECT count(*) FROM users")
other = tx.snapshot                   # what the block committed

db.promote(child)                     # make a snapshot the head
```

`base`, `child` and `other` are three versions of the database. They share
every page that the statements did not write, and each can be queried, branched
again or dropped independently. Dropping a snapshot frees what only it held.

## The objects

| Object | What it is | SQL methods return |
|---|---|---|
| `Database` | A pointer to the head snapshot: `head`, `promote`, `compare_and_promote`, `stats` | |
| `Snapshot` | An immutable version: `query`, `query_dicts`, `execute`, `executemany`, `executescript`, `begin`, `fork`, `to_bytes`, `save` | rows, or a **new snapshot** |
| `Transaction` | A transaction in progress on a branch, from `snapshot.begin()`: commits at the end of its `with` block, rolls back on an exception | rows, or the number of rows changed |
| `Fork` | A branch with a connection of its own, from `snapshot.fork()`: statements commit one by one, `snapshot()` freezes the current state | rows, or the number of rows changed |

Parameters are a sequence for `?` or a dict for `:name`, `@name` and `$name`.
Values are `None`, `int`, `float`, `str` and `bytes`, as in the standard
`sqlite3` module. Rows are lists of tuples; `query_dicts` gives dicts keyed by
column name.

## Three things to know

**Connections are reused.** `Snapshot` and `Transaction` run on connections
from a pool, which is what makes a branch cost microseconds and not a schema
load. So no connection object reaches Python on that path, and nothing may be
left on one: do not run `PRAGMA` statements that change settings there. Use a
`Fork` for that; its connection is its own. `db.stats()` shows what the pool
did (`pool_opened`, `pool_reused`, `pool_discarded`).

A quick measurement, not a benchmark: on a desktop with a release build and a
database of 20 tables, the median `query` of one row took 2.4 µs and the
median `execute` of a one-row update 6.3 µs with the pool, against 84 µs and
94 µs with `pool_size=0`.

**An open transaction keeps a connection to itself.** Do the slow work, such as
a call to a model, outside the `with` block. For one statement, `execute` and
`query` on the snapshot hold a connection only for the length of the call.

**Threads, not processes.** Snapshots can be used from many threads at once,
and the interpreter lock is released while SQLite runs. A database lives in
one process; another process has to load its own.

## Not there yet

- No statement is refused. Do not run SQL from an untrusted source.
- No `sqlite3.Connection` and no DB-API (PEP 249) layer, so SQLAlchemy and
  pandas do not work on it.
- Wheels do not support the free-threaded build of Python.

## Building and testing

```sh
python -m venv .venv
.venv/bin/pip install maturin pytest hypothesis    # .venv\Scripts\pip on Windows
.venv/bin/maturin develop
.venv/bin/pytest
```

The tests compare this package with the standard `sqlite3` module: every
snapshot against an independent copy made with the backup API
(`tests/test_differential.py`), and every value against what `sqlite3` stores
and returns for it (`tests/test_values.py`). `FORKLITE_FIRST_SEED` moves the
seeds of the first.
