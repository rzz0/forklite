# Does SQLAlchemy run on a fork as it runs on `:memory:`?

[`forklite.stdlib`](../../README.md#pythons-own-sqlite3-on-a-branch-forklitestdlib)
opens a branch of a snapshot as a connection of Python's own `sqlite3`, and
says how to use it with SQLAlchemy and what its limits are. This directory has
what that rests on: scenarios of its own, and a plugin that runs the suite of
another project on forks. No check of the repository runs it, as SQLAlchemy is
not among its tools.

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

The suite of Flask-SQLAlchemy turns every warning into a failure, also those of
a newer Python about code that is not of forklite. Its table below is of a run
with `-o filterwarnings=`, on `:memory:` and on forks alike.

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
- On 2026-12-31, over the module as it is public, the three gave the same.
- These databases are of a few kilobytes. For a large one, random work on forks
  of a base of 400 MB was compared with the same work on `:memory:`: updates,
  deletes, inserts, rollbacks, a `VACUUM` and a connection closed and opened
  again, with a page cache of 200 pages. The rows were equal for each of three
  seeds, and the base stayed as it was, byte for byte.
- The tests of the module passed with Python 3.11 to 3.15 and SQLite 3.37.2,
  3.45.1, 3.53.1 and 3.55.0 under them, and those of the pools the README names
  were tried by hand.
