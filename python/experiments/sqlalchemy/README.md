# SQLAlchemy on a fork: an experiment

`forklite._stdlib` lets the standard module `sqlite3` open a branch of a
snapshot. This directory asks whether programs on SQLAlchemy run on such a
connection as they run on `:memory:`. The module is private, and nothing here
is a promise of the package.

```python
from forklite._stdlib import StdlibFork
from sqlalchemy import create_engine
from sqlalchemy.pool import StaticPool

fork = StdlibFork(base)               # `base` is a `forklite.Snapshot`
engine = create_engine("sqlite://", creator=fork.connect, poolclass=StaticPool)
...
after = fork.snapshot()               # what was committed
changes = base.diff(after)
```

The driver, the dialect and SQLite are those of the application. No function
of `sqlite3` is imitated: forklite provides the file, as a VFS that is
registered with the SQLite Python uses.

## What is not there

- **One connection to a fork at a time.** A pool that opens a second gets an
  error. Code that needs several connections on one state cannot use this.
- **A Python whose `sqlite3` loads extensions.** Not every build does. Without
  it `connect` raises `forklite.Error`.
- **`deserialize` is refused** on such a connection: it would put another
  database in the place of the fork.
- **No snapshot while a transaction that wrote is open**, or in the exclusive
  locking mode.
- **Code that opens its own connection by a path** is not reached.
- **Nothing of the policy, the limits, the deadline and the quota** of the
  database holds the connection.

## Run it

In an environment with the wheel of this package:

```sh
pip install -r requirements.txt
pytest test_same_as_memory.py
```

For the suite of a consumer, unpack its source distribution and run its tests
with the plugin, which puts a fork in the place of each `:memory:` database:

```sh
PYTHONPATH=<this directory> python -m pytest -p forks_for_memory tests
```

## What was seen

On 2026-12-30, on Linux, with Python 3.13.18, its SQLite 3.55.0 and the
versions of `requirements.txt`. Compared test by test with the same suite on
`:memory:`:

| Suite | On `:memory:` | On forks | Connections on a fork |
|---|---|---|---|
| Flask-SQLAlchemy 3.1.1 | 450 pass, 2 fail | the same 450 and the same 2 | 162 |
| dataset 2.0.0 | 61 pass | the same 61 | 60 |
| `test_same_as_memory.py`, 7 scenarios in 2 modes | the reference | equal | |

- The two that fail do so without forklite too: `test_explicit_table` of
  Flask-SQLAlchemy, on two of its base classes.
- Tests that use a database in a file ran on that file: 14 connections of
  Flask-SQLAlchemy and 6 of dataset.
- `test_same_as_memory.py` passes with SQLAlchemy 2.1.10 as well.
- Every fork froze to a snapshot that `PRAGMA integrity_check` finds sound.
- Speed was not a question here: these databases are of a few kilobytes.
