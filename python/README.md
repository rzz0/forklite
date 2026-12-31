<picture><source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/rzz0/forklite/main/docs/logo/lockup-dark.svg"><img src="https://raw.githubusercontent.com/rzz0/forklite/main/docs/logo/lockup.svg" alt="forklite" width="300"></picture>

# forklite for Python

Forkable in-memory SQLite databases with copy-on-write snapshots. This package
is a binding to the Rust crate in the same repository, with SQLite compiled
in. See the [repository README](https://github.com/rzz0/forklite#readme) for
what the library is and where it is not the right tool, and
[forklite.org](https://forklite.org) for the documentation of both as a site.

**Status: released, alpha.** The names below may still change in any 0.x
version. `forklite.testing`, `forklite.pytest_plugin`, `forklite.catalog`
and `forklite.stdlib` are provisional: a release may rework one of them or take
it out, and may change what the plugin and the catalog write beside a database,
a `failure.json` or a manifest. The databases themselves are plain SQLite files.

## Install

```sh
pip install forklite
```

There is a wheel for CPython 3.11 or newer, but not for its free-threaded
build, on these systems:

- Linux on x86-64 and on arm64, with glibc 2.28 or newer
- Windows on x86-64
- macOS on arm64

Anywhere else, with Python 3.11 or newer, pip compiles the source distribution,
which needs Rust 1.95 or newer and a C compiler. It is tested on Linux x86-64
alone. To work from a checkout see [Building and testing](#building-and-testing).

## A first look

<!-- example: first-look -->
```python
import forklite

db = forklite.Database()              # empty; forklite.load("app.db") opens a file
db.promote(db.head.executescript("""
    CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);
    INSERT INTO users VALUES (1, 'Augusta'), (2, 'Grace'), (3, 'Edsger');
"""))
base = db.head                        # a snapshot: it never changes

rows = base.query("SELECT name FROM users WHERE id = ?", (1,))
child = base.execute("UPDATE users SET name = ? WHERE id = ?", ("Ada", 1))

with base.begin() as tx:              # several statements, one transaction
    tx.execute("DELETE FROM users WHERE id = ?", (2,))
    left = tx.query("SELECT count(*) FROM users")

other = tx.snapshot                   # what the block committed
db.promote(child)                     # make a snapshot the head
changes = base.diff(child)            # what differs between two versions
```

`base`, `child` and `other` are three versions of the database. They share
every page that the statements did not write, and each can be queried, branched
again or dropped independently. Dropping a snapshot frees what only it held.
`changes` says that one row of `users` was updated, and gives it as `child`
has it.

Many of the examples below open a file, `app.db`, with these three rows.
`base.save("app.db")` writes it.

## The objects

| Object | What it is | Its SQL methods return |
|---|---|---|
| `Database` | A pointer to the head snapshot: `head`, `fork`, `promote`, `compare_and_promote`, `stats`; and what it was opened with: `pool_size`, `policy`, `deadline`, `quota_pages` | |
| `Snapshot` | A version that never changes: `query`, `query_dicts`, `query_preview`, `execute`, `executemany`, `executescript`, `begin`, `fork`, `diff`, `diff_summary`, `diff_preview`, `diff_coverage`, `to_bytes`, `save`, `page_count`, `size_bytes`, `sqlite_page_size`, `same_as`, `is_of` | rows, or a **new snapshot** |
| `Transaction` | A transaction in progress on a branch, from `snapshot.begin()`. It commits at the end of its `with` block and rolls back on an exception; `snapshot` is what it committed | rows, or the number of rows changed |
| `Fork` | A branch with a connection of its own, from `snapshot.fork()`. Statements commit one by one, `snapshot()` gives what is committed, `close()` discards the rest | rows, or the number of rows changed |

`forklite.load(path)` and `forklite.loads(data)` make a database from a SQLite
database file and from its bytes; `Snapshot.save` and `Snapshot.to_bytes` go
the other way. `forklite.sqlite_version()` is the version of the SQLite that
is compiled in.

`save` replaces the file at its path whole or not at all: when it raises, the
old file is as it was. It raises `OSError` for a symbolic link, for what is
not a regular file, for a file the process may not write or that is mounted by
itself into a container, and when beside the path is a `-wal` file, or a
`-journal` file that is not empty, which SQLite could apply to the new file.
The new file has the permissions of the old one. An access list is kept on
Linux, macOS and Windows, and `save` raises `OSError` where it cannot be.
A file is written when `save` is called and at no other time, and that it
outlives a loss of power is not promised.

`page_count` counts units of 4 KiB, whatever pages SQLite uses. `size_bytes`
is the exact length of the database, that of `to_bytes()`, and
`sqlite_page_size` the size in bytes SQLite gave its pages. It is `None` for
a database nothing was written to, and raises `InvalidImageError` when the
header gives a size SQLite does not take, as that of a damaged file that was
loaded can. An old file that ends inside its last page is loaded as long as it
is, and has that page whole after the first write, with zeros for what was
missing.

A snapshot belongs to the database it came from: it runs its SQL on that
database's connections, under the policy, the limits, the deadline and the
quota that database was opened with, whoever holds it. `snapshot.is_of(db)`
says whether `db` is that database. It is true of the head of `db`, of every
snapshot made from one of its snapshots by a statement, a transaction or a
fork, and of what `db.promote` returns. It says which database and not which
line of versions, and it is not about contents: a database loaded from the
bytes of a snapshot is another database.

`db.promote` and `db.compare_and_promote` take a snapshot of another database
too. The head is then that version, as a snapshot of `db` and under what `db`
was opened with, and the snapshot you passed stays with its own database.
Nothing in it is checked. A trigger, a view or a constraint that `db` would
not have let a statement write is held as in a file you load: `db.policy`
decides what it may do. `compare_and_promote` compares versions, so
`expected` may be of either database.

Parameters are a sequence for `?` or a mapping for `:name`, `@name` and
`$name`: a dict, or any other `collections.abc.Mapping`, such as a
`types.MappingProxyType` or a `ChainMap`. Values are `None`, `int`, `float`,
`str` and `bytes`, as in the standard `sqlite3` module. Rows are lists of
tuples; `query_dicts` gives dicts keyed by column name.

But for the cases below, what goes wrong with a database or its SQL raises a
`forklite.Error`: `SqliteError` for what SQLite reports, `InvalidImageError` for
bytes that are not a database it can load, or that a fork left where a snapshot
was asked for, `ClosedError` for a transaction that has ended or a fork that is
closed, `TransactionOpenError` for a snapshot asked of a fork whose SQL has a
transaction open, `LimitError` for a statement that returns more than its
database hands over, or a diff that has more.

These are exceptions of Python's own and no `forklite.Error`: `ValueError` for
text in the rows of a query that is not valid UTF-8, which `CAST(a AS BLOB)`
reads; `ValueError` or `TypeError` for an argument that does not fit, the
parameters of a statement among them; `OverflowError` for an integer out of
range, such as a parameter of more than 64 bits, as in `sqlite3`; and `OSError`
for a file that cannot be read or written.

A `SqliteError` says which error it was: `code` is SQLite's result code and
`extended_code` its extended one, the number the standard module calls
`sqlite_errorcode`. The names of the numbers are in that module:
`sqlite3.SQLITE_CONSTRAINT`, `sqlite3.SQLITE_CONSTRAINT_UNIQUE`. A statement
a policy refuses has `sqlite3.SQLITE_AUTH`, with one exception that is
SQLite's own: a statement that calls a function a policy refuses fails with
`sqlite3.SQLITE_ERROR`, as a misspelt one does, and only its message, `not
authorized to use function`, tells the two apart. Both codes are `None` for an error SQLite did
not report, such as text with a second statement in it.

SQL with a NUL character in it raises `ValueError` from every method that
takes SQL, and none of it runs: SQLite reads a statement up to the first NUL
and would run that much without a word about the rest. A NUL in a value that
is bound as a parameter is kept, in text as in bytes.

## Foreign keys are enforced

The SQLite that is compiled in enforces foreign keys from the start. As a rule
others do not, that of Python's `sqlite3` included, until a program runs
`PRAGMA foreign_keys = ON`. Here a row whose parent is not there raises
`SqliteError`, `FOREIGN KEY constraint failed`, and `ON DELETE CASCADE`
deletes, on a snapshot, in a transaction, in an episode and on a fork.

**To match an application that has them off**, run
`PRAGMA foreign_keys = OFF` on a `Fork`, with no transaction open. It holds
for that fork alone: a snapshot of it is held to the keys again. Do not run it
on a snapshot. Every policy but `"trusted"` refuses it there. Under that one it
does nothing inside a transaction, and outside of one, as in a `query`, it can
leave the keys off for a later call, on any snapshot of the database.

**Rows that break a key in a file you load** stay, and nothing says so:
`PRAGMA foreign_key_check` lists them, under any policy.

Two smaller things can differ from the SQLite of an application. There are no
math functions here, such as `sqrt()`. And in a `MATCH` on an FTS3 or FTS4 table
`AND`, `NOT` and parentheses are operators, and `-` is not: for `red -blue`
write `red NOT blue`.

## What SQL may do, and how much it returns

A program often runs SQL it did not write. So the SQL of `Snapshot` and of
`Transaction` is held to a policy, which is an argument of `Database`, `load`
and `loads`:

| `policy` | The SQL may |
|---|---|
| `"read_only"` | read the tables and views of the database |
| `"dml"` | and insert, update and delete their rows |
| `"dml_ddl"`, the default | and create, alter and drop tables, indexes, views and triggers |
| `"trusted"` | do anything SQLite does |

Under the first three a statement cannot reach a file, attach a database,
load an extension, change a setting of its connection, or run `COMMIT` or
`ROLLBACK`. One that tries raises `SqliteError`, with SQLite's
`not authorized`, and changes nothing. After those words the message names the
policy, `"dml_ddl"` for example, and says that a `Fork` is under none. With a
[page quota](#how-many-pages-a-call-may-hold), which refuses savepoints in the
same words, a bare `not authorized` stays bare if `savepoint`, `release` or
`rollback` is anywhere in the text of the call, in a literal, a comment or
another statement of a script too. The presets are those of the Rust
crate, which holds each to a table of every statement, function and pragma
of SQLite.

A file made elsewhere can hold a schema that such a statement could not have
written. Two things in it raise `SqliteError` with `sqlite3.SQLITE_AUTH` when
a statement uses them: a table declared with SQLite's module `dbstat`, which
reads the pages of the file, and a `CHECK`, a generated column or an index
that calls one of eight functions of SQLite's the policy refuses, such as
`total_changes()`. A table with such a `CHECK` is read as any other and takes
no row for which the call is made. The message names the function or the
module; a `Fork` writes to the one and reads the other. To read a generated
column that calls such a function and is `STORED` raises the plainer `not
authorized to use function`, with `sqlite3.SQLITE_ERROR`: SQLite asks about
the function as it compiles the statement.

Three things these policies refuse that you may want, each of which a `Fork`
does:

- **To make or drop a virtual table**, such as one of FTS5 or an R-tree. One
  that is there is read and written like any other, but `"read_only"` does not
  read an R-tree.
- **`ALTER TABLE .. ADD COLUMN` with a `CHECK`**, or with a generated column
  that is `NOT NULL`, or that is in a `STRICT` table and of a type other than
  `ANY`. Under `"dml_ddl"` a `CHECK` can be added after the column, with
  `ALTER TABLE .. ADD CONSTRAINT`.
- **A value of more than 64 MiB**, or to write a row that long, whatever
  `max_bytes` is: `string or blob too big`, with `sqlite3.SQLITE_TOOBIG`.

**A statement that fails can end its transaction.** Most undo what they did and
the transaction goes on. But SQLite rolls all of it back when a conflict meets
`INSERT OR ROLLBACK`, when a trigger runs `RAISE(ROLLBACK)`, when the
[deadline](#how-long-a-statement-may-run) stops a write, and at times when a
write makes a value of more than 64 MiB or the
[page quota](#how-many-pages-a-call-may-hold) refuses it. The `Transaction` is
closed then, and nothing of it is kept: `is_open` is false, and its next call
raises `ClosedError`, as does the end of its `with` block if you caught the
error.

What one statement returns to Python is bounded as well:

| Argument | Default | What it bounds |
|---|---|---|
| `max_rows` | 1,000,000 | the rows of one `query` or `query_dicts` |
| `max_bytes` | 67,108,864 (64 MiB) | their bytes: eight for each value, and the length of each text and blob |

A statement that returns more is stopped at the row or the value that is one
too many, raises `LimitError` and returns nothing. `None` is no limit. The
bytes are those SQLite returned and not the size of the Python objects: on
one desktop a million rows of three small values were 25 MiB by this count,
took a second to return and held 240 MiB as lists and tuples. In a
transaction, a statement that writes and returns rows (`RETURNING`) has
written by the time it is stopped, as SQLite makes its changes before it
returns the first row.

The answer of `Snapshot.diff` is held to the same two numbers, as said
[below](#what-differs-between-two-snapshots).

A `Fork` is the way out of both. Its connection is its own, so its SQL is
under no policy and what it returns has no limit; the snapshots taken of it
are held like any other. Use it for the SQL the program wrote itself: a
`PRAGMA`, a `VACUUM`, an integrity check.

Leave `PRAGMA journal_mode` of a fork as it is. A fork keeps its journal in
memory and has no file for one. With `OFF` there is none, and a `ROLLBACK`, or a
statement that fails, leaves what SQLite calls undefined. In a new database the
header can be missing then, and `snapshot()` raises `InvalidImageError`: discard
the fork. In a database with content the damage is not noticed, and
`PRAGMA integrity_check` can say `ok` of it. With `locking_mode=EXCLUSIVE` and
`WAL` the fork reads nothing any more, and `snapshot()` raises the same error
until `PRAGMA journal_mode=MEMORY` takes the fork back, with its rows.

Under the policy `"trusted"` a script can end the transaction it runs in and set
the mode as well, and all of this holds for it. If `quota_pages` then refuses its
`COMMIT` part way, the header can count pages that were not written, and the
snapshot of the call is an `InvalidImageError`.

A policy says what a statement may do. It does not bound how long one runs
or how many pages it fills: the next two sections do.

### The first rows of a statement

`query_preview`, of a `Snapshot` and of a `Transaction`, gives the first rows
of a statement and says whether they are all of them, where `query` over its
limit raises and returns nothing. It is for SQL whose answer is to be looked
at, by a person or a model, and may be of any length.

<!-- example: first-rows -->
```python
import forklite

db = forklite.load("app.db")
preview = db.head.query_preview("SELECT id, name FROM users ORDER BY id", max_rows=2)
preview.columns     # ("id", "name")
preview.rows        # ((1, "Augusta"), (2, "Grace"))
preview.finished    # False
```

A `QueryPreview` has the names of the `columns`, the `rows`, each a tuple, and
**`finished`**, which is true only if nothing the statement returned was left
out or cut. A result of exactly as many rows as the limit is finished, because
the limit is met at the row that is one too many.

- **The limits** are `max_rows=100` and `max_bytes=1_048_576` unless told, and
  of each the smaller holds, that of the call or that of the database. The bytes
  are counted as for `query`, and cut by the rule of a
  [preview of a diff](#the-first-rows-that-differ): a text or a blob longer than
  what is left is `...`, the `Ellipsis` of Python, and counts as eight bytes,
  and a row that finds no room even so ends the result. `None` is NULL.
- **A statement that SQLite says only reads** is stopped at the limit, so the
  first rows of a very long answer come at once. A sort has to read everything
  first. What the statement would have done past that point does not happen, and
  what it would have failed at there is not raised.
- **Any other statement runs to its end**, whatever the limits: every change is
  made, and only the rows handed back are cut. If it fails it raises, however
  late. On a `Snapshot` what it wrote is discarded, as with `query`.
- **The policy, the deadline and the quota** hold it as they hold `query`. An
  error is that of `query`, a refusal of the policy included, and nothing is
  returned, but it comes only if the statement gets to it. Text that is not
  valid UTF-8 raises only where it would be handed back: not in a row past the
  limit, nor in a value that is cut.
- SQLite says "only reads" of some statements that can write. Examples are a
  `SELECT` that calls `optimize()` of FTS3 or FTS4, which merges the index, and
  one that reads the table `pragma_optimize`, which runs `ANALYZE`. Under
  `"trusted"` a preview that is stopped before it gets there does not write
  what `query` would. The other policies refuse both, but the second only as it
  runs: a preview that is stopped before it gets there has its rows, where
  `query` raises.

## How long a statement may run

`deadline` is an argument of `Database`, `load` and `loads`: the seconds the
SQL of one call on a `Snapshot` has, and of one `Transaction` from its
`begin` to its end. `None`, the default, is no deadline. A number of 2^64
nanoseconds or more, some 584 years, raises `ValueError`: the library does
not count that far, and no deadline is said with `None`.

<!-- example: deadline -->
```
db = forklite.load("app.db", deadline=2.0)
```

A statement that is running when the time is up is stopped when SQLite next
asks the time, and so is one that is run after it. Either raises
`SqliteError` with the code `sqlite3.SQLITE_INTERRUPT` and changes nothing;
the snapshot is what it was, and the connection serves the next call.

What a deadline is, and what it is not:

- The time of a transaction goes on while Python runs between two of its
  statements. A transaction that waits for a model for longer than its
  deadline has no time left for a long statement.
- It stops a statement that runs long. It does not bound a call: SQLite asks
  the time once every thousand steps of a statement, so a statement that is
  over sooner is never asked, and a transaction made of such statements runs
  for as long as it likes. The same text run again and again is one prepared
  statement, whose steps add up, and is stopped on the run in which it is
  asked.
- It does not interrupt a step. Most take next to no time, but a sort, or a
  function such as `replace` on a long text, can be one step of seconds. A
  statement that ends before SQLite asks again returns its rows, however late.
- A commit and a rollback are never what is stopped.
- `Snapshot.diff` has as many seconds, and there they are the time of the
  whole comparison, as said [below](#what-differs-between-two-snapshots).
- A `Fork` has no deadline, as it has no policy and no limit.

## How many pages a call may hold

`quota_pages` is an argument of the same three: how many pages of 4 KiB the
files of one call on a `Snapshot` may hold at one time beyond the pages of
its snapshot, and those of one `Transaction` from its `begin` to its end.
The files are the private copy the call writes and what SQLite keeps in
temporary files for it. `None`, the default, is no quota.

<!-- example: quota -->
```
db = forklite.load("app.db", quota_pages=16_384)    # 64 MiB
```

A write that needs a page more raises `SqliteError` with the code
`sqlite3.SQLITE_FULL`. A call on a `Snapshot` then keeps nothing: the snapshot
is what it was, and the next call has a count of its own. What becomes of a
`Transaction` is said below. `db.stats()` says what the
calls of a database with a quota did: `quota_peak_pages`, the most one call
held; `quota_written_pages`, a diagnostic the quota does not look at; and
`quota_refused`, the calls in which a write was refused.

What a quota is, and what it is not:

- In a transaction the refusal may come late. SQLite keeps the pages a
  transaction changes in its cache and writes them when the cache is full or
  at the commit, so a transaction over its quota is refused by a later
  statement or by its commit. A commit that is refused keeps nothing. A
  statement that is refused keeps nothing of its own, and may
  [end the transaction](#what-sql-may-do-and-how-much-it-returns): `is_open`
  says whether it did, save under `"trusted"`. There it stays true and the
  commit fails, unless a `BEGIN` was run since: the commit then keeps what came
  after it, and says nothing of what was lost.
- With a quota `SAVEPOINT` is refused under every policy, with
  `sqlite3.SQLITE_AUTH`: an open savepoint keeps pages in memory that
  nothing counts.
- It bounds the pages the library keeps for a call, not the memory of the
  process. What SQLite holds in its own memory is not counted: the page
  cache of the connection (`cache_pages`), a sort that fits in memory, and
  the first 2,000 KiB of a temporary table.
- A `Fork` has no quota.

## What differs between two snapshots

`first.diff(second)` compares two snapshots, of one database or of two, and
answers with a `Diff`:

| Object | What it holds |
|---|---|
| `Diff` | `schema_removed` and `schema_added`, the rows of `sqlite_schema` that only the first and only the second has; `tables`, one `TableDiff` for each table with a row that differs; `is_empty`, true when nothing differs |
| `SchemaRow` | A table, an index, a view or a trigger: `kind`, `name`, `table`, and `sql`, the statement that made it |
| `TableDiff` | The `name` of a table, its `key` and its `columns`, the keys that were `deleted`, and the rows that were `inserted` and `updated` |
| `DiffRow` | A row as the second snapshot has it: `key`, the values of the key of its table, and `values`, those of its columns |

Rows are told apart by rowid, or by primary key for a table `WITHOUT ROWID`,
and `TableDiff.key` names what was used. Two values are one when they have
one type and one content: `1` is not `1.0`. A table that is new, or whose
`CREATE TABLE` statement changed, is given whole in `inserted`; a table that
is gone is in `schema_removed` alone. The objects never change, and every
list in them is a tuple.

Two snapshots that share every page are found equal without reading a row.
Any other two are read in full, on a connection opened for the call, so the
cost follows the size of the tables and not what changed in them, and the
whole answer is held in memory. A table whose columns took all three names
of its rowid (`rowid`, `_rowid_`, `oid`) and two snapshots that store text
in two encodings are not compared: the call raises `SqliteError`. So does
any diff whose second snapshot has a table whose key and columns are more
than 2000 together, changed or not, because SQLite gives a row 2000 values
at most (`too many columns in result set`), and one that would have to read a
table for which a schema written to by hand has two rows, or a name that is not
written as SQLite lists it. Text that is not valid UTF-8, in
a row or a key the answer has to hold, raises a `forklite.Error` and no part
of the answer is given; `CAST(v AS BLOB)` in a query reads such bytes.

A diff is held to the limits its database was opened with, and gives the
whole answer or none of it:

- **`max_rows` and `max_bytes`** bound the answer. Each row that was deleted,
  inserted or updated is a row, and so is each `SchemaRow`. The bytes are
  counted as those of a query, eight for each value and the length of each
  text and blob: of the key for a row that was deleted, of the key and the
  values for one inserted or updated, and of the four fields of a
  `SchemaRow`. The names in a `TableDiff` are not counted. The answer is
  counted while it is made, so one over a limit is stopped at the row that is
  one too many, before that row is copied, and raises `LimitError`.
- **`deadline`** is the time of the whole comparison, the opening of its
  connection included. When it is up the call raises `SqliteError` with the
  code `sqlite3.SQLITE_INTERRUPT`. It is no guarantee to the millisecond:
  what SQLite does in one step is not stopped, such as comparing two long
  values, preparing a statement about a table of many hundred columns, or
  sorting the rows a table has in the answer. It sorts them for a table
  `WITHOUT ROWID` whose primary key goes both ways, `(a, b DESC)`, and for a
  table that is new when what `ANALYZE` left makes it prefer another index to
  the key. The rows are counted before they are sorted, so the other
  two limits bound the sort, as they bound the making of the Python objects,
  which comes after the deadline. Nor is SQLite stopped while it compiles the
  views of the database, which has no useful bound: see below.
- Of the snapshots of two databases the smaller of each limit holds, and
  `None` is no limit.

The other options of two databases do not change the answer. The comparison is
made on a connection of its own, with the `cache_pages` and the `lookaside` of
the first, and neither the `policy` nor the `quota_pages` of either holds there.

Nothing has to be asked about functions and collations either. This package has
no way to add one, so every database has those of the SQLite that is compiled
in. In the Rust crate a database can have its own, and a diff then goes by those
of the first. The field `same_on_connect`, by which its `DiffCoverage` says
whether two databases are set up by one hook, could only be true here, and is
left out.

Two page sizes are no obstacle, and two text encodings raise, as said above. A
snapshot in whose schema nothing was ever made, no table and no view, has no
encoding yet: as the second it is compared with one of any encoding, and as the
first it counts as UTF-8.

Two snapshots that share every page are found equal before any of this is
asked. So a snapshot compared with itself gives an empty `Diff` with no time
left, and also in a database of which every other diff is refused, such as
one with a table of 2000 columns.

### How much differs, and what a diff looks at

`first.diff_summary(second)` counts what `diff` would list and keeps no row,
so its memory does not follow what changed. In a damaged database a count is
that of the rows of the table: `diff` can read a new table by an index, and
its list is of another length where the index lacks a row.
`first.diff_coverage(second)` says which tables `diff` compares, and reads no
row of a table for it.

| Object | What it holds |
|---|---|
| `DiffSummary` | `schema_removed` and `schema_added`, how many rows of `sqlite_schema` only the first and only the second has; `tables`, one `TableSummary` for each table of either; `same_image`; `is_empty` |
| `TableSummary` | The `name` of a table and how many rows were `deleted`, `inserted` and `updated`; or `not_compared`, the reason, and `None` for each count |
| `DiffCoverage` | `tables`, one `TableCoverage` for each table of either; `outside`, what no diff looks at, in words for people; `same_image` |
| `TableCoverage` | The `name` of a table; `table_class`, what it is; `virtual_table`, the one a shadow table belongs to; `statement_changed`; and `not_compared`, the reason, or `None` when it counts as compared by `diff` |

`table_class` is `"application"`, `"sqlite"` for a table SQLite keeps for
itself, `"virtual"`, `"shadow"` for a table in which a virtual table stores
what it holds, or `"unknown"`. SQLite tells a shadow table by its name, with
the help of the module of its virtual table. Where the module is not there
the class is `"unknown"`, and so it is where the tables SQLite lists and the
rows of `sqlite_schema` do not agree, one to one and by name, which only a file
whose schema was written to by hand brings about. Where the names of two virtual tables fit,
`virtual_table` is `None`.

`not_compared` is one of these words:

| Reason | The table | `diff` | `diff_summary` |
|---|---|---|---|
| `"virtual"` | is a virtual table | passes over it | does not count it |
| `"shadow"` | is a shadow table | compares it, and never gives this reason | does not count it |
| `"unknown"` | may be a shadow table, or is not one table for one row of the schema, in one of the two | see below | does not count it |
| `"replaced"` | has another `CREATE TABLE` statement | gives it whole in `inserted` | does not count it |
| `"removed"` | is only in the first snapshot | has it in `schema_removed` alone | does not count it |
| `"no_key"` | has a column for each name of its rowid | raises | does not count it |
| `"refused"` | is one SQLite does not compare, such as one of 2000 columns | raises | does not count it |

`diff_coverage` does not vouch for what `diff` does with an `"unknown"` table.
`diff` gives the rows of one that may be a shadow table. Where the schema and
SQLite do not agree it raises `SqliteError`, unless it does not read the table by
the schema that is at odds: a table that is gone it does not read, and of one
whose statement changed only what the second snapshot has. Where the coverage
sees that `diff` raises for another reason, it has `"no_key"` or `"refused"`
instead.

A table that is new is compared: each of its rows was inserted. More reasons
and classes can come, so take a word you do not know for a table that was not
compared.

`DiffSummary.is_empty` is true when every table was compared and nothing
differs. With a table that was not compared it is false, whatever the counts
say. The one exception is `same_image`: two snapshots of one size that share
every page are one image, byte for byte, with their virtual tables and the
header. Both calls then answer at once and list nothing: `tables` is empty
because everything is covered, and not because nothing was compared. It says
nothing about what is not in the image, such as the settings of a connection.

Both calls have the `deadline`, as `diff` has it. For SQL that may create
views, as under `"dml_ddl"`, it is no useful bound on any of the three: SQLite
compiles every view to list the tables and is not stopped, and a dozen views
that each join the one before with itself took over a second. Neither call
returns or keeps a row, so `max_rows` and `max_bytes` do not hold them. A
coverage does not look into the rows, so it does not foresee a diff that
raises for what is in one, such as text that is not UTF-8.

### The first rows that differ

`first.diff_preview(second)` gives a few of the rows that differ and says what
of the comparison it finished. It is there to be looked at, by a person or a
model. It is not a patch, also when it is finished: `diff` gives one. Its limits
are `max_rows=100`, `max_rows_per_table=20` and `max_bytes=1_048_576`, unless
told.

| Object | What it holds |
|---|---|
| `DiffPreview` | `schema_removed` and `schema_added`, rows of `sqlite_schema`, each a tuple of type, name, table and statement; `tables`, one `TablePreview` for each table of either snapshot; `finished`; `same_image`; `is_empty` |
| `TablePreview` | The `name` of a table; the keys that were `deleted`; the rows that were `inserted` and `updated`, each a tuple of two, its key and its values; `key` and `columns`, the names of those, empty when no row is given; `finished`; and `not_compared`, the reason, or `None` |

**`finished`** says of a table that it was compared to its end and nothing of it
was cut, and of the preview that all of it is finished. Only then does no row
mean no difference, as far as a diff looks, and `is_empty` is true in no other
case. It is false where a limit was reached, also when the last row given was
the last there was, because nobody looked further. A table that was not compared
has the reason `diff_summary` gives for it and is not finished, so a preview
with one is neither finished nor empty.

**The limits** hold the rows, counted as said above for `diff`, and the preview
stops at them where `diff` raises. Every table is listed and names are not
counted, so with many tables the answer is longer than `max_bytes`.

- `max_rows` is for the whole. `max_rows_per_table` is for each table, and for
  the rows of the schema together, so that the first table does not take
  everything. The schema comes first, and then the tables by name.
- `max_bytes` is for the whole. A text or a blob longer than what is left of it
  is cut: `...`, the `Ellipsis` of Python, stands in its place and counts as
  eight bytes. `None` is NULL and nothing else. A row that finds no room even so
  ends its list.
- The smaller limit holds: that of a table within `max_rows`, and both of the
  whole within those of the database, or of the smaller of two. So the defaults
  work in every database, and a preview that ends at one says so.
- With the defaults five tables can have their whole share, or four and the
  schema. The bytes are some 10 KiB for each of a hundred rows, more than two
  pages of 4 KiB, and nothing is cut where no row is longer than that.

**What it reads.** The two versions of a table are read side by side from where
the table begins, until as many rows differ as the limits of rows let it have.
So the cost follows how far in the table those are, and not its size. A table
with fewer rows that differ, or with none, is read to its end; what bounds that
is the `deadline`, as for a `diff` and with the same limit where SQL may create
views. A preview that is out of time raises, and gives nothing.

**Which rows come first** is not something to rely on. Each is one `diff` has,
if the database is not damaged; in one that is, a preview can fail where `diff`
answers. In a list they are in the order the table is stored in. That is the
order of `diff`, but for a table `WITHOUT ROWID` with a `DESC` column in its
key.

Two snapshots of one size that share every page are one image, and the answer
says so at once. Text that is not valid UTF-8 raises where the preview has to
give it, as in a `diff`.

## Episodes: `forklite.env`

A module for evaluating a program that writes SQL, an agent for one, against
a database. There is one base, the snapshot `env.episode()` starts one at,
and an episode is a line of snapshots of its own: what one episode does no
other sees, and going back is free. So is a second episode that starts where
one is, to try another continuation of the same state.

<!-- example: episodes -->
```python
from forklite.env import Environment

env = Environment.load("app.db")      # or Environment(db) for a database you opened
episode = env.episode()               # starts at the base

names = episode.sql("SELECT name FROM users WHERE id = ?", (1,))
before = episode.checkpoint()         # a snapshot, kept for as long as you keep it
episode.sql("DELETE FROM users WHERE id = ?", (2,))
changes = episode.diff()              # from the base to where the episode is
other = episode.branch()              # a second episode, from where this one is
counts = episode.stats()              # what it ran, and the pages it changed
episode.rewind(before)                # back to the checkpoint
episode.reset()                       # back to the base

def task(episode):                    # called once for each episode
    episode.sql("UPDATE users SET name = upper(name)")
    return episode.sql("SELECT name FROM users ORDER BY id")

results = env.run(task, episodes=4)   # on threads; the results in order

def attempt(episode, statement):      # called once for each item
    return episode.sql(statement)

written = ["SELECT count(*) FROM users", "SELECT * FROM missing", "DELETE FROM users"]
outcomes = env.map(attempt, written)  # a call that fails does not end the others
answers = [outcome.value for outcome in outcomes if outcome.ok]
failures = [outcome.error_message for outcome in outcomes if not outcome.ok]
```

| Object | What it is |
|---|---|
| `Environment` | A database and a base: `database`, `base`, `episode()` for a new episode, `run`, `map`. `Environment(database, base=None)` is of a database you opened; `Environment.load(path)` and `Environment.loads(data)` open one, and `Environment.restore(state, base)` gives [an episode at a state that was saved](#a-state-and-the-base-it-had) |
| `Episode` | A line of snapshots, from the base or from where another episode was: `sql`, `sql_preview`, `checkpoint`, `branch`, `rewind`, `reset`, `diff`, `stats`, `record`, and `environment` |
| `Outcome` | What became of one item of `map`: `ok`, `value`, `error_type`, `error_message`, `error_text`, `exception`, and `kept` and `keep_error` with a `Keep` |
| `Keep` | Where `map` writes the states of the calls that failed, and what it wrote: `written`, `bytes_written`, `left_out`. See [below](#keeping-the-states-of-the-calls-that-failed) |

**What holds the SQL is the database.** An episode runs its statements under
the policy, the limits, the deadline and the quota its database was opened
with. `Environment.load`, `Environment.loads` and `Environment.restore` take
the options of `forklite.load` and open a database with a deadline of 30
seconds, the policy `"dml"` and a quota of 16,384 pages (64 MiB) unless told.
The 30 seconds are a round number with no measurement behind it.
`Environment(database)` takes a database as it is and adds nothing: a plain
`forklite.Database()` handed to it has no deadline, no quota and the policy
`"dml_ddl"`. A database under
`"trusted"` is refused with `ValueError`, however it was opened.

**`sql` runs one statement** with its parameters, returns its rows as `query`
does and moves the episode to the snapshot after it. A statement that fails
raises what it raises on a snapshot (`SqliteError` with its `code`,
`LimitError`) and leaves the episode where it was, with nothing of what it
wrote. A statement that writes nothing makes no version: the episode stays
at the same snapshot. `sql` does not say how many rows a statement changed;
`RETURNING` gives the rows themselves. The deadline and the quota are of
each statement, not of the episode: an episode of many statements can run
for longer than the deadline, and the snapshots it leaves behind are in no
count. `diff()` has the deadline and the limits as `Snapshot.diff` has them.

**`sql_preview`** is `sql` for a statement whose answer may be long: it takes
`max_rows` and `max_bytes` too and returns a `QueryPreview`, the
[first rows](#the-first-rows-of-a-statement) and whether they are all of them.
The episode moves as with `sql`: every change of a statement that writes is
made, however few of its rows are handed back. Only one that SQLite says only
reads is stopped, and does nothing past the limit, as said there. In `stats()`
and in a record it is a call of `sql`. It does not call `sql`, so a subclass
that has a `sql` of its own needs one of this too.

**A checkpoint is a `Snapshot`**, the one the episode is at, and it can be
used as any other. `rewind` takes any snapshot of the same database: one
another episode took, or one the program made itself. What is asked is the
database and not where the snapshot came from, so an episode can be put
somewhere that does not descend from its base. A snapshot of another
database raises `ValueError`, and so does a `base` of another database. The
base is the head of the database when the environment is made, and does not
follow the head afterwards.

**`branch()` gives a second episode** of the same environment, at the
snapshot the first is at. From there each moves without the other. It copies
nothing and makes no version: for a plain `Episode` it is what
`env.episode()` rewound to `episode.checkpoint()` is, in one call. The base
is the same for both, so `reset()` puts the second at the base of the
environment and not at where it was made, and its `diff()` is from the base
and has what the first did before the call. For the way back to where it was
made, take a `checkpoint()` of it before it moves, and `rewind` to that. An
episode of a subclass gives one of that subclass, made by calling the class
with the environment alone and not by `env.episode()`, so what the subclass
adds starts anew.

What `branch()` gives is an episode and not a `Fork`: it has no connection of
its own and nothing to close, and its SQL is held to what the database was
opened with. `episode.checkpoint().fork()` opens a `Fork` of where an episode
is. The two are two episodes, and each may be on a thread of its own.
`branch()` is a use of the first: call it on the thread that has that one.

**`stats()` says what an episode did**, as a `dict`:

| Key | What it is |
|---|---|
| `statements` | The calls of `sql` that handed their statement to SQLite, whatever became of it: one that fails, is refused, is stopped by the deadline or is over a limit or the quota counts as one that returns does |
| `refused` | Those of `statements` the policy refused: they raised `SqliteError` with `sqlite3.SQLITE_AUTH`, or with the message `not authorized to use function`. A `SAVEPOINT` that a page quota refuses is among them |
| `sql_seconds` | The time spent inside `sql`, from the start of each call to its end. The wait for a connection, one of the pool or a new one, is in it |
| `pages_changed` | How many pages of 4 KiB of the snapshot the episode is at are not shared with the base |

A call that raises before SQLite has its statement is not in `statements`,
and its time is in `sql_seconds`: the statement is not a `str` or has a NUL
character, the parameters are not a sequence or a mapping of values SQLite
has, or there was no connection to be had. Too few or too many parameters are
found by asking SQLite, so that call counts. The time between two calls is in
none of the four.

The first three are of the work: `rewind` and `reset` keep them, and a
`branch()` starts at zero. `pages_changed` is of where the episode is and
moves with it. It says what was copied and not which rows differ: a change
that a second statement undoes leaves an empty `diff()` and pages that were
written. Nor is it the memory the episode holds alone, as a checkpoint or a
branch may share those pages. With `map`, `on_outcome` is given the episode
and can ask it. What a subclass does in a `sql` of its own is counted if it
calls the one of `Episode`.

**`run(task, episodes, workers=None)`** calls `task(episode)` for each of
`episodes` new episodes on a pool of threads and returns what the calls
returned, in the order the episodes were made. `workers` is the number of
threads; without it there are as many as the database keeps connections
(`pool_size`), and one when it keeps none. If a call raises, no call begins
after it, those that had begun are waited for, and the error of the earliest
episode that failed is raised. An episode is for one thread at a time.

**`map(task, items, workers=None)`** calls `task(episode, item)` for each
item, with a new episode for each, and returns a list with one `Outcome` for
each, in the order of the items. An exception a call raises is the outcome of
its item, and the other calls go on. `workers` is as for `run`, and the
episodes are made as `run` makes them, by `env.episode()` on the thread that
called `map`.

An `Outcome` has `ok`, true if the call returned. Then `value` is what it
returned, `None` included. If the call raised, asking for `value` raises
`AttributeError`, and `error_type`, `error_message` and `error_text` are the
class of the exception, its `str()`, and the text Python would print for it.
`map` keeps no episode and no exception, and takes the tracebacks off an
exception it does not keep, and off its causes: one that the task stored
somewhere has lost its own. `keep_exceptions=True` leaves them on and gives
the exception as `exception`, with the `code` of a `SqliteError`, and the
frames and the episode of the call stay with it.

- **Items** are drawn one at a time, on the thread that called `map`, and
  taken by the threads in their order. At most twice as many as there are
  threads are drawn and not over, the hook included. A slow item keeps its
  own thread and holds nothing else.
- **`on_outcome(outcome, item, index, episode)`** is called once for each
  outcome when its call ends, on the thread that ran it and before that
  thread takes another item. This is where to save `episode.checkpoint()` or
  read `episode.diff()`: `map` lets go of the episode when the hook returns.
  Two hooks can run at once.
- **`cancel`** is a `threading.Event`, looked at between calls. Once it is set
  no call begins, those that had begun are waited for, and the list has their
  outcomes: those of the first items. `map` does not interrupt a call: the
  deadline of the database stops a statement, and nothing stops a task, or an
  iterator, that waits for something else.
- **What stops the calls and is raised**: an error of the iterator, of
  `env.episode()`, of the hook or of `cancel.is_set()`, the `RuntimeError` of
  a thread that cannot be started, and any exception of a task that is not an
  `Exception`, such as `SystemExit`. Those that had begun are waited for, and
  the error has the outcomes so far as its attribute `outcomes`, with `None`
  in the place of a call that ended without one. An error that comes before
  `map` has set itself up, such as that of a wrong argument, has no
  `outcomes`.
- **An exception that is sent to a thread**, as packages that limit the time
  of a call do, is the outcome of the call it ends. One that comes when the
  call is over stops the calls and is raised: no item is left out in silence.
  One that comes while the text of an exception is made is named in that text
  or lost, because the code of Python that makes it catches some. After one
  that comes while Python imports a module, `map` can wait for good at a later
  import. The text of an exception can import too: to say more of an error,
  Python may import the module or the package it is about, once more if that
  failed, and read attributes of the object that lacks one.
- **An interrupt** (`KeyboardInterrupt`) does the same. Another that follows
  does not cut the wait short, unless it comes in the few steps in which
  `map` puts an interrupt away: then it may leave at once, with calls still
  under way and without `outcomes`.
- **After a stop**, a cancel included, the iterator is past the items that
  were drawn and had no call, at most twice as many as there are threads.
  They are not given back.
- **The threads** are started as calls begin, so few items start few of them.
  They are daemon threads if the one that called `map` is, as those of `run`
  are. A process that ends while a daemon thread is in `map` does not wait for
  the calls; it does wait for those of `run`.

A quick measurement, not a benchmark, on one desktop with twelve logical
processors and a release build: threads pay for themselves when a statement
works inside SQLite, where the interpreter lock is let go, and not when it
is over in microseconds. For a statement of about a millisecond, 16 threads
ran 7,650 statements a second and one thread 1,308. For a one-row update,
16 threads ran 69,000 a second, 4 threads 173,000 and one thread 132,000.
With `pool_size=0` every statement opens a connection and reads the schema:
19,000 one-row updates a second on its one thread.

### What an episode did

`episode.record()` keeps what the episode does from then on, and what its
branches do, and returns the `Record` that has it. Without the call nothing is
kept, and nothing from before it is in the record. It can be called in a task
of `run` or `map`, on the episode the task is given.

<!-- example: record -->
```python
from forklite.env import Environment

env = Environment.load("app.db")
episode = env.episode()
record = episode.record()             # from here on
start = episode.checkpoint()

episode.sql("DELETE FROM users WHERE id = 3")
other = episode.branch()              # a branch is in the same record
other.sql("UPDATE users SET name = ? WHERE id = ?", ("Ada", 1))
episode.rewind(start)
episode.sql("SELECT count(*) FROM users")

moves = [(event.episode, event.kind, event.left, event.reached) for event in record.events]
# [(1, "sql", 1, 2), (1, "branch", 2, 2), (2, "sql", 2, 3), (1, "rewind", 2, 1), (1, "sql", 1, 1)]
states = [(state.number, state.parent, state.origin) for state in record.states]
# [(1, None, "start"), (2, 1, "statement"), (3, 2, "statement")]
```

A `Record` has four things, which can be read at any time. All that is in them
is a number, a text, a boolean or `None`:

- **`events`**, a `RecordedEvent` for each call, in the order in which the
  calls ended: its `kind`, which is `sql`, `rewind`, `reset` or `branch`, the
  number of its `episode`, and the numbers of the states it `left` and
  `reached`. For a `branch`, `branch` is the number of the episode it made.
  For a `sql` there is the rest, in the table below. A `rewind` that raises is
  no event.
- **`episodes`**, a `RecordedEpisode` for each: its `number`, the `parent` it
  is a branch of, and the `state` it began at.
- **`states`**, a `RecordedState` for each version an episode was at: its
  `number`, the `parent` it was made from, and its `origin`. A statement that
  wrote makes a state, with the one it ran on as its `parent`. One that wrote
  nothing or failed makes none, and neither does a `rewind`, a `reset` or a
  `branch` between states the record knows. An episode can be put at a
  snapshot that nothing in the record made: the base, a checkpoint from before
  it, or one the program made. That is a state with no `parent` and the
  `origin` `elsewhere`: what it came from is not known. The first state has
  the `origin` `start`.
- **`left_out`**, how many events are not in it: those that came when it had
  `max_events`, or from the first on for which there was no memory, or no depth
  of recursion left.

| Of a `sql` | What it is |
|---|---|
| `statement` | Its text, whole, or `None` if what was given is no `str` |
| `has_params` | Whether it was given parameters. They are not kept: neither a value, nor a name, nor how many there were |
| `ended` | `done`, `refused` by the policy, `deadline`, `quota`, `limit` for `max_rows` or `max_bytes`, or `error` for any other failure |
| `finished` | Whether the call had all the rows, with all their values: `False` only for a `sql_preview` that cut them, `None` if the statement did not end `done` |
| `error`, `code` | The name of the class of the exception and, of a `SqliteError`, its `code` |
| `message` | What the exception said, if the package raised it and the statement had no parameters. With parameters it is `None`, because the message can hold the value of one |
| `seconds`, `counted` | What the call added to `sql_seconds` of `stats()`, and whether it is one of the `statements` there |

The record can be taken as plain data, and as the text of a drawing. This goes
on from the example above:

<!-- example: record-as-files -->
```python
import json
from pathlib import Path

Path("episode.json").write_text(json.dumps(record.to_dict()))
Path("episode.mmd").write_text(record.to_mermaid())     # for Mermaid
Path("episode.dot").write_text(record.to_dot())         # for Graphviz
```

- **`to_dict()`** gives a new `dict` with `episodes`, `states`, `events` and
  `left_out`, each entry a `dict` with the names above, and `format`, which is
  1, the number of this layout. It is of one moment, also while other threads
  add to the record. There is nothing in it that JSON does not have.
- **`to_mermaid(*, max_text=60)`** and **`to_dot(*, max_text=60)`** give a
  `str`, made of what is in that `dict` alone. The package draws nothing
  itself: Mermaid does, which GitHub and many editors have, or Graphviz.

This is `episode.mmd`, drawn where Markdown can have a drawing:

<!-- example: record-in-mermaid -->
```mermaid
flowchart TD
    s1(["state 1<br/>start"])
    s2(["state 2"])
    s3(["state 3"])
    s1 -->|"event 1<br/>episode 1<br/>sql done<br/>DELETE FROM users WHERE id #61; 3"| s2
    e2["event 2<br/>episode 1<br/>branch makes episode 2"]
    s2 -.- e2
    s2 -->|"event 3<br/>episode 2<br/>sql with parameters done<br/>UPDATE users SET name #61; #63; WHERE id #61; #63;"| s3
    s2 -.->|"event 4<br/>episode 1<br/>rewind"| s1
    e5["event 5<br/>episode 1<br/>sql done"]
    s1 -.-|"SELECT count#40;#42;#41; FROM users"| e5
    classDef failed stroke:#c00,stroke-width:3px
```

Each state is a node, and each event is there once. One that went to another
state is an arrow, dashed or dotted for a `rewind` or a `reset`. Any other is a
box beside the state it was at: a statement that wrote nothing, a `branch`, and
a statement that failed, which has a red border, how it ended and what the
error said. Of a statement whose rows were cut it says "done, rows cut". A box
says how many events were left out, if any were.

A label has a statement on one line and at most `max_text` characters of it.
The same goes for the name of an error and for its message. No text of a
statement or an error can get out of its label, add anything to the drawing or
run as code: every character but the letters and digits of ASCII and the space
is written as a number or an escape, and so is the first letter of two words
that Mermaid reads wherever they are. Unless it is told otherwise, Mermaid
draws 50,000 characters at the most, which some 300 ordinary statements can
fill, and 500 lines between nodes. For a longer record use Graphviz.

**A record is to be treated as the data is.** It holds each statement whole,
with every value that is written in it, and a message can hold a value of the
database or of the statement. `repr()` shortens the texts; the record does not.
What is made of it is to be treated so too: `to_dict()` has all that the record
has, and a drawing shows the first characters of each statement and message.
The parameters are in none of them.

**A state is a number and not a snapshot.** The record keeps no snapshot, no
episode and no page alive. To go back to a state, take a `checkpoint()` when
the episode is there. Another object for the same version, such as `db.head`
after a `promote`, is known as the state it is, and a version made after
another is gone is never taken for that one.

**`max_events`**, 10,000 unless told, is how many events are kept. When there
are as many, or one could not be kept, nothing more is added to the record, and
`left_out` counts what comes; the episode goes on as before. What is in the
record stays true: no event names a state or an episode that is not there.
There is no bound on the length of a statement, so the record of an episode
that runs long ones is as large as they are. An episode has one record: a
second `record()` returns it, whatever `max_events` it is given.

**A record changes nothing of what a call does**, returns or raises, and runs
no code of the statement or the parameters it is given. There is one exception:
a `MemoryError` or a `RecursionError` that the program itself sends to the
thread, and that comes while an event is recorded, cannot be told from one of
Python's own. The call then goes on as if none had come, and the record ends
there; `left_out` counts the event, also if it is in the record already.

An event is recorded just before the episode moves, which is the last thing a
call does. An interrupt, or another exception that a thread is sent, that comes
between the two is raised by the call, and the episode stays where it was: the
event then says `reached` of a state the episode did not go to, and the `left`
of its next event says where it was. One that comes earlier can end a call that
has no event. A record never lacks a move that was made, unless `left_out` says
that events are missing.

With a record a short statement takes about twice as long. A quick
measurement, not a benchmark, of 48 runs of each on one desktop: by the fastest
run, a read of one row by its key took 5 µs with no record and 9 with one, and
an update of one row 6 µs and 13. The machine was busy, and by the median run
the update took 9 µs and 22.

### Keeping a state in a file

A snapshot is gone when the process ends. To keep the state an episode is in,
save its checkpoint:

<!-- example: keep-a-state -->
```python
from forklite.env import Environment

options = {"policy": "dml_ddl", "max_rows": 1_000, "deadline": 5.0, "quota_pages": 1_024}

env = Environment.load("app.db", **options)
episode = env.episode()
episode.sql("CREATE TABLE notes(body TEXT)")
episode.sql("INSERT INTO notes VALUES (?)", ("kept",))
episode.checkpoint().save("state.db")
```

Another process, or the same one later, opens the file as it opens any other:

<!-- example: open-a-state -->
```python
from forklite.env import Environment

options = {"policy": "dml_ddl", "max_rows": 1_000, "deadline": 5.0, "quota_pages": 1_024}

env = Environment.load("state.db", **options)    # the options, given again
episode = env.episode()               # starts at what was saved
notes = episode.sql("SELECT body FROM notes")
episode.sql("INSERT INTO notes VALUES (?)", ("new",))
changes = episode.diff()              # from state.db, and not from app.db
```

A file in WAL mode is refused at `load` with `InvalidImageError`. `save`
writes none, but another tool that sets `PRAGMA journal_mode=WAL` on
`state.db` makes it one. `PRAGMA journal_mode=DELETE`, run there, takes it
back.

The file is an image of the database at that one snapshot, the bytes that
`to_bytes()` gives, and holds nothing else:

- **No option is in it**: no policy, no limit, no deadline and no quota. Give
  each again at `load`. One that is left out has the default of
  `Environment.load`, whatever the first database was opened with.
- **It has no base other than itself.** What was saved is the base of the
  environment that opens it, so `reset()` goes back to that and `diff()` is
  from that: what the first episode had changed before is not in the answer.
  To have the old base again, give its file as well, as
  [below](#a-state-and-the-base-it-had).
- **No other checkpoint is in it**, and one of the first environment is of
  another database: `rewind` refuses it with `ValueError`.
- **`save` replaces a file that is there** and does not ask, whole or not at
  all, as said [above](#the-objects).

A file this program did not write is loaded in the same way, and the policy
given at `load` holds its schema too. A view or a trigger that does what the
policy refuses does not stop the `load`: the statement that uses it raises
`SqliteError`. What a table of such a file can have in it that is refused is
said [above](#what-sql-may-do-and-how-much-it-returns).

### Keeping the states of the calls that failed

`map` writes nothing to a file unless it is given a `Keep`. With one it saves
the state each call that failed had come to, to be looked at later:

<!-- example: keep-failures -->
```python
from forklite.env import Environment, Keep

def attempt(episode, statements):     # called once for each item
    for statement in statements:
        episode.sql(statement)

written = [
    ["DELETE FROM users WHERE id = 1"],
    ["UPDATE users SET name = 'Ada' WHERE id = 1", "SELECT * FROM missing"],
]
env = Environment.load("app.db")
keep = Keep("failures", max_files=10)
outcomes = env.map(attempt, written, keep=keep)

for outcome in outcomes:
    if outcome.kept:                  # the path of failures/item-000001/state.db
        failed = Environment.load(outcome.kept)
        changes = env.base.diff(failed.base)
```

`Keep(directory, when=None, max_files=20, max_bytes=268_435_456)`:

- **Which states**: those of the outcomes that are not `ok`, or those for
  which `when(outcome)` is true. The state is the snapshot the episode of the
  call is at when the call ends, before `when` is asked, and a statement that
  failed left nothing in it. A call that ends `map`, by an exception that is
  not an `Exception`, has no outcome and is not kept.
- **Where**: in `state.db`, in a new directory of its own below `directory`,
  which is made if it is not there. The name says the place of the item and
  nothing of its value: `item-000001` is the second item, and one with a
  number after that, such as `item-000001-2`, is another at that place, of a
  later `map` or of another process. No file or directory that is there is
  replaced or removed, and several processes can keep into one directory.
- **How much**: `max_files` files at most and `max_bytes` bytes, 256 MiB
  unless told, each file counted with the `size_bytes` of its snapshot. A
  state that is over what is left is not written, and a smaller one after it
  still can be. The budget is of the `Keep` and not of the directory: two
  calls of `map` share that of one `Keep`, and each process has its own.
- **What it did**: `written` has the paths, `bytes_written` the size of the
  files together, and `left_out` how many states the budget left out. An
  `Outcome` has the path as `kept`, or `None`.
- **What goes wrong** with a write, or in `when`, does not stop the calls or
  take the place of the error of the task: its text is the `keep_error` of
  the outcome. So is that of an exception another thread sends while one of
  the two runs. A `SystemExit`, or another that is not an `Exception`, stops
  the calls as one of a task does.
- **When**: on the thread that ran the call, before `on_outcome`, which finds
  `kept` in the outcome. The call is not over for `map` until the file is
  written, and a slow write holds its own thread and nothing else. Two calls
  of `when` can run at once.

**The file is the database, all of it**, with every row the call did not
touch: the states kept of personal data are personal data. No SQL text and no
parameter is written beside it. What `error_text` and `keep_error` say stays
in the outcome.

A file is whole or absent, as `save` has it. A process that is killed as it
writes can leave a directory with no `state.db` in it, and an unfinished
`.tmp` file.

#### A state and the base it had

`Environment.load(state)` makes a state the base. To have it as it was, an
episode that is some way from its base, restore it from the two files:

<!-- example: restore-a-state -->
```python
from forklite.env import Environment

options = {"policy": "dml_ddl", "max_rows": 1_000, "deadline": 5.0, "quota_pages": 1_024}

episode = Environment.restore("state.db", "app.db", **options)    # the state, then its base
notes = episode.sql("SELECT body FROM notes")
changes = episode.diff()              # from app.db to state.db
env = episode.environment             # a new one, whose base is app.db
episode.reset()                       # back to app.db
```

What is restored is a database: the agent that worked on it, its process and
the services it talked to are not.

- **The options** are those of `Environment.load`, with the same defaults, and
  hold the SQL and the schema of both files. None is read from a file.
- **The environment** is one like any other, of a database of its own. Its base
  is the head of that database, as after a `load` of the base, and `rewind`
  takes the checkpoints of that database and of no other.
- **Both are paths**: of an image of a [catalog](#a-catalog-of-images-forklitecatalog)
  it is `image.path`. A digest is no base. It proves which image it was and
  gives none of it back. If you kept the digest of the base, compare the file
  with it before you restore: `Image.sha256` is of the bytes of its file, and the
  catalog says [how to check it](#a-catalog-of-images-forklitecatalog).
- **Whether the two belong together is not checked**, and cannot be told from
  the files. With the two arguments swapped the episode is at the old base and
  its diff is the way back, with no error. With a state that was not made from
  that base the diff is as exact as any, and is between the two files given.
- **A file that cannot be read** raises `OSError`, and one that is not a
  database, is cut short or is in WAL mode raises `InvalidImageError`. The
  message begins with `the state` or `the base` and the path. The state is read
  first, so of two bad files it is the one named. A file of no bytes is an
  empty database, here as at `load`.
- **Two text encodings**: `restore` takes them, and `diff()` raises
  `SqliteError`, as said [above](#what-differs-between-two-snapshots). All the
  rest of the episode works, so it is not refused before a diff is asked for.
  Two page sizes are no obstacle to either.
- **What it costs**: both images are in memory whole and share no page, also
  where the two files are equal. So `diff()` reads every table of both, and
  `pages_changed` of `stats()` counts all the pages of the state.

### A database for each test

Every test starts at one base, made once, and commits what it likes in a
database of its own:

<!-- example: a-fork-for-each-test -->
```python
import forklite

base = forklite.load("app.db").head       # a snapshot, made once

def test_rename():
    with base.fork() as db:               # closed when the test ends
        db.execute("UPDATE users SET name = 'Ada' WHERE id = 1")
        after = db.snapshot()
    (users,) = base.diff(after).tables
    assert [row.values for row in users.updated] == [(1, "Ada")]
```

The same as fixtures of pytest, in a `conftest.py`:

<!-- example: a-fork-from-a-fixture -->
```python
import pytest
from forklite.env import Environment

@pytest.fixture(scope="session")
def env():
    return Environment.load("app.db")     # env.base is the base

@pytest.fixture
def db(env):                              # for the SQL the test wrote
    with env.base.fork() as fork:
        yield fork

@pytest.fixture
def episode(env):                         # for SQL nobody read
    return env.episode()
```

- **A fork or an episode.** On a fork a test commits, opens transactions and
  sets pragmas, and nothing holds its SQL. An episode holds it to the policy
  and the limits of the environment, and has `reset()`. An `Environment` has
  none: ask it for another episode.
- **A base made by SQL**, such as migrations, is the `snapshot()` of a
  `forklite.Database().fork()` that ran it. The fixture `env` then returns
  `Environment.loads(base.to_bytes())`.
- **Before and after** are `base` and `db.snapshot()`, which raises
  `TransactionOpenError` while a write transaction is open, also one that
  changed nothing.
- **No test sees what another did**, on one thread or on many.
- **What a fork costs** is to open a connection and read the schema. It copies
  no page, so it follows the schema and not the data: on one desktop 25 µs with
  one table, of ten rows or of a million, and 0.3 ms with 200 tables.
- **Not all is as in the application.** Foreign keys are
  [enforced here](#foreign-keys-are-enforced). On a fork set
  `PRAGMA foreign_keys` to what the application has; an episode always enforces
  them. Functions and collations of the application cannot be added, and the
  math functions, such as `sqrt()`, are not in this build. Code that opens its
  own connection does not reach the fork: see
  [below](#code-that-opens-its-own-sqlite3-connection).
- **When not to use it**: if nothing under test commits, `BEGIN` and `ROLLBACK`
  on one `sqlite3` connection do, and
  [cost less](https://github.com/rzz0/forklite#when-not-to-use-it).

### Keeping the databases of the tests that failed

The recipe above is enough while nothing is to be kept. `forklite.pytest_plugin`
has the same fixture, and writes the database a failed test started from and
the one it ended with to files. It needs pytest 8 or later. Name it in the top
`conftest.py` of the suite, or give pytest `-p forklite.pytest_plugin`, and
define the base:

<!-- example: a-pytest-plugin -->
```python
import forklite
import pytest

pytest_plugins = ["forklite.pytest_plugin"]

@pytest.fixture(scope="session")
def forklite_base():                      # what every test starts from
    return forklite.load("app.db").head
```

A test takes `forklite_fork`, a `Fork` of that base for it alone, closed when
the test ends:

<!-- example: a-test-of-the-plugin -->
```python
def test_rename(forklite_fork):
    forklite_fork.execute("UPDATE users SET name = 'Ada' WHERE id = 1")
    assert forklite_fork.query("SELECT name FROM users WHERE id = 1") == [("Ada",)]
```

- **Another base** for some tests is the fixture `forklite_base` defined again,
  in their module, their class or a `conftest.py` beside them. It can start
  from the one above it: `forklite_base.execute(...)` is a snapshot too.
  Several bases are its `params`.
- **To keep the failures** run pytest with `--forklite-keep=DIRECTORY`, or put
  `forklite_keep = DIRECTORY` in its configuration file, where the path starts
  at that file. Write the `=`: after a space pytest takes the next word for the
  directory. With no directory they go to `forklite` in pytest's temporary
  directory, and stay as long as pytest's own settings keep that: it can be gone
  as the run ends, or with the next. Name a directory for files that matter. To
  keep nothing leave the line out: `false` is an error.
- **What is written**: a directory for each failure, with `before.db`,
  `after.db` and `failure.json`. The last has the id of the test, the versions
  and the time, and is there only if the other two are whole. Nothing that is
  there is replaced or removed. The end of the run names each directory.
- **Which tests**: those pytest reports as failed, in setup, in the test or in
  teardown, once there is a fork. One that was skipped or failed as `xfail`
  expects is not kept.
- **The state after** is what was committed when the fork is closed. A
  write transaction that is still open is rolled back, and `failure.json` says
  so. If the test closed the fork itself, or a failed test ended before its fork
  was closed, as after an interrupt, nothing is kept, and the end of the run says
  that.
- **How much**: 20 failures and 256 MiB in a run, before and after together, as
  for a `Keep`. How many were left out is said at the end of the run. With
  [workers](#tests-in-several-processes) it is as much in each.
- **A write that fails** changes no result of a test. It is told at the end of
  the run.
- **Not under `@given`**, for the reason below: take `forklite_base` there, and
  fork inside the test.

**The files are the databases, all of them**, and `failure.json` has the whole
id of the test with its parameters. The failures kept of a suite with personal
data are personal data.

#### Opening a kept failure again

Any process can open the two files. They are read into memory and stay as they
are:

<!-- example: open-a-kept-failure -->
```python
import forklite
from forklite.env import Environment

kept = "kept/test_users_py_test_rename"   # a directory the end of the run named
before = forklite.load(f"{kept}/before.db").head
after = forklite.load(f"{kept}/after.db").head
changes = before.diff(after)              # what the test had committed

with before.fork() as db:                 # from where the test began, on a fork
    db.execute("UPDATE users SET name = 'Ada' WHERE id = 1")
    tried = before.diff(db.snapshot())

env = Environment.load(f"{kept}/before.db")
episode = env.episode()                   # or from there, for SQL nobody read
episode.sql("UPDATE users SET name = 'Grace' WHERE id = 1")
other = episode.diff()
```

- **It is a database and not the run.** This does not run the test again as it
  ran: its inputs, the order of the tests, the clock and what its code spoke to
  are not in the files.
- **They are two databases**, so `diff` is held to the smaller of
  [their limits](#what-differs-between-two-snapshots).
- **No option is in them**, and no setting of the fork the test had, such as
  `PRAGMA foreign_keys = OFF`. Give them again. The two loads differ in their
  defaults: `Environment.load` holds SQL to the policy `"dml"`, a deadline and a
  quota, and `forklite.load` to `"dml_ddl"`, with neither of the two.
- **To go on from where the test ended**, with the diff from where it began,
  `Environment.restore(f"{kept}/after.db", f"{kept}/before.db")` is
  [an episode there](#a-state-and-the-base-it-had).

### Tests in several processes

[pytest-xdist](https://pytest-xdist.readthedocs.io) runs the tests of a suite
in processes of their own, its workers: `pytest -n 2` starts two. All the
recipes here hold in each. forklite does not need it and does not install it.

A base that is a file is loaded by every worker, with nothing to change. One
that is made by code is made before the workers start, and saved for them to
load. In the top `conftest.py`:

<!-- example: a-base-for-workers -->
```python
from pathlib import Path

import forklite
import pytest

pytest_plugins = ["forklite.pytest_plugin"]
BASE = Path(__file__).with_name("base.db")

def pytest_configure(config):
    if not hasattr(config, "workerinput"):    # not in a worker: before there is one
        made = forklite.Database().head.executescript("""
            CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT);
            INSERT INTO users(name) VALUES ('Augusta');
        """)
        made.save(BASE)

@pytest.fixture(scope="session")
def forklite_base():                          # once in each worker
    return forklite.load(BASE).head
```

- **Nobody waits and no two write one file.** The process that starts the
  workers has saved the file, whole, before it starts the first, and they only
  read it. With no workers, or without xdist, the same code makes and loads it
  in the one process. A step that runs before pytest and saves the file does as
  well.
- **The file is written in each run**, so it is not one to commit, and two runs
  at the same time need a path each.
- **Workers share nothing.** A worker is a new interpreter and no copy of the
  first, and a fixture of the session runs once in each. So each has the whole
  base in memory of its own, and what a test commits no test of another worker
  sees.
- **What it costs in memory** is the workers times the base. On one desktop with
  Windows a base of 200 MiB took 224 MiB in each of two workers, and 237 MiB in
  each while it was loaded. `forklite.loads`, given the same bytes, holds them
  twice while it loads, and so does `load` where the allocator of the system
  cannot give back a part of a block. A fork costs in a worker what it costs in
  any process.
- **Not a promise of a faster suite.** Each worker also starts Python, imports
  and loads. Measure yours.
- **A file that was cut short** is an `InvalidImageError` for the tests of each
  worker, as it is anywhere.
- **Failures that are kept** have a directory each, whichever worker they are
  of, and the end of the run names them. The budget is of each worker: four
  of them keep up to 80 failures and 1 GiB, and a worker that takes the place of
  one that died has a budget of its own. With no directory named they are below
  that of each worker, `popen-gw0/forklite` and so on in pytest's temporary
  directory.
- **How the end of the run knows of them**: each worker notes a failure before
  it writes it and after, in a small file in the temporary directory of the
  system. If only the first of the two notes is there, the end of the run says
  that it does not know if this one was kept, and below which directory to look.
  It was only if a `failure.json` there names the test, is of this run and is in
  no other line: one of an earlier run, or of another worker, can name the same
  test. If neither note could be written, as on a disk that is full, the end of
  the run says nothing of that failure.
- **A worker that dies** takes its forks with it, and nothing is kept of the
  test it was in. What it had kept before is there and is named. A failure it
  was writing as it died is one of which only the first note is there.
- **Where the plugin has to be named** to keep failures: in the top
  `conftest.py` or with `-p`. The process that prints the end of the run reads
  no test module, so with workers a plugin named in one is an error. So are
  workers that are not started on this machine by that process itself.

### States made from other states

Tests that start where the orders are paid need not make the schema, the
customers and the orders again. Each of these states is a snapshot, made from
the one before it. As fixtures of pytest, in a `conftest.py`:

<!-- example: states-from-states -->
```python
import forklite
import pytest

@pytest.fixture(scope="session")
def database():
    return forklite.Database(deadline=5.0)

@pytest.fixture(scope="session")
def schema(database):
    return database.head.executescript("""
        CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT);
        CREATE TABLE orders(id INTEGER PRIMARY KEY, customer REFERENCES customers, state TEXT);
    """)

@pytest.fixture(scope="session")
def customers(schema):
    return schema.execute("INSERT INTO customers VALUES (1, 'Ada'), (2, 'Grace')")

@pytest.fixture(scope="session", params=[1, 3])
def ordered(customers, request):          # by code that needs a connection
    with customers.fork() as db:
        for _ in range(request.param):
            db.execute("INSERT INTO orders(customer, state) VALUES (2, 'open')")
        return db.snapshot()

@pytest.fixture(scope="session")
def paid(ordered):
    return ordered.execute("UPDATE orders SET state = 'paid'")
```

A test takes the state it starts from:

<!-- example: tests-at-a-state -->
```python
from forklite.env import Environment

def test_refund(paid):
    with paid.fork() as db:
        db.execute("UPDATE orders SET state = 'refunded' WHERE id = 1")
        assert db.query("SELECT id FROM orders WHERE state = 'refunded'") == [(1,)]

def test_cleanup(database, paid):         # for SQL nobody read
    episode = Environment(database, base=paid).episode()
    episode.sql("DELETE FROM orders WHERE state = 'paid'")
    assert episode.sql("SELECT id FROM orders") == []
```

- **No test spoils a state for another**, on one thread or on many: a snapshot
  never changes. So a fixture of any scope can hold it.
- **The rest is pytest's.** A fixture takes its parent, and a state no test asks
  for is not made. With `params` a state and those below it are made for each
  value: both tests here run twice. pytest holds one value at a time, so a state
  is made again if the order of the tests goes back to its value.
- **A state is a value.** What is done to its parent later gives another
  snapshot, and does not reach the state. Make it again from that one.
- **What a state costs** is the pages it does not share with its parent. It
  lives as long as something holds it, such as its fixture, and does not need
  its parent for that.
- **An episode** is held to what `database` was opened with, here a deadline and
  the policy `"dml_ddl"`. The `base` has to be a snapshot of that database.

### Property tests with Hypothesis

[Hypothesis](https://hypothesis.readthedocs.io) runs a test many times, and
again while it shrinks an example that fails. Each of those runs can start at
the base. A state machine does so with an episode of its own:

<!-- example: a-machine-on-an-episode -->
```python
from forklite.env import Environment
from hypothesis import strategies as st
from hypothesis.stateful import RuleBasedStateMachine, invariant, rule

env = Environment.load("app.db")
ids = st.integers(1, 3)

def delete(episode, id):                  # the code under test
    episode.sql("DELETE FROM users WHERE id = ?", (id,))

class Users(RuleBasedStateMachine):
    def __init__(self):                   # called for each run
        super().__init__()
        self.episode = env.episode()
        self.left = {1, 2, 3}

    @rule(id=ids)
    def delete_one(self, id):
        delete(self.episode, id)
        self.left.discard(id)

    @rule(a=ids, b=ids)
    def delete_in_either_order(self, a, b):
        one, other = self.episode.branch(), self.episode.branch()
        for branch, order in (one, (a, b)), (other, (b, a)):
            for id in order:
                delete(branch, id)
        assert one.checkpoint().diff(other.checkpoint()).is_empty

    @invariant()
    def the_others_are_there(self):
        assert {id for (id,) in self.episode.sql("SELECT id FROM users")} == self.left

TestUsers = Users.TestCase
```

For the SQL the test wrote, open the fork inside the test:

<!-- example: a-fork-for-each-example -->
```python
from hypothesis import given

@given(name=st.text())
def test_rename(name):
    with env.base.fork() as db:
        db.execute("UPDATE users SET name = ? WHERE id = 1", (name,))
        assert db.query("SELECT name FROM users WHERE id = 1") == [(name,)]
```

- **Not with the fixture `db`** of
  [a database for each test](#a-database-for-each-test). pytest makes it once
  for a test, and Hypothesis runs all the examples in that one, so each would
  see what the last one wrote. Hypothesis fails such a test by a health check:
  leave the check on. `env` is of the session and is a fixture to use here.
- **A machine on a fork** opens it in `__init__` and closes it in `teardown`,
  which is called after a run that failed too.
- **To compare with stock SQLite**, give the same statements to a `sqlite3`
  connection that starts at the bytes of the base, with
  `PRAGMA foreign_keys = ON`, as it is here.
- **With much data in the base**, compare two branches by a query of what the
  rules touch: `diff` reads every table, in every example.

### A search over states

To try every order of a few actions, make a node of each state: a snapshot. A
child is what one action makes of its parent, on a fork, and a rule is asked at
each. For SQL the author wrote, as a statement that fails ends this search:

<!-- example: a-search-on-forks -->
```python
import forklite

database = forklite.Database()
base = database.head.executescript("""
    CREATE TABLE orders(id INTEGER PRIMARY KEY, shipped INT DEFAULT 0, cancelled INT DEFAULT 0);
    INSERT INTO orders DEFAULT VALUES;
""")
actions = {
    "order": "INSERT INTO orders DEFAULT VALUES",
    "ship": "UPDATE orders SET shipped = 1 WHERE NOT cancelled",
    "cancel": "UPDATE orders SET cancelled = 1",      # also those that were shipped
}
broken = "SELECT id FROM orders WHERE shipped AND cancelled"

def child(node, sql):
    with node.fork() as db:
        db.execute(sql)
        return db.snapshot()

found, level = [], [((), base)]           # paths, and the nodes to go on from
for _ in range(3):
    below = [
        ((*path, name), child(node, sql)) for path, node in level for name, sql in actions.items()
    ]
    found += [path for path, node in below if node.query(broken)]
    level = [(path, node) for path, node in below if not node.query(broken)]
shortest = found[0] if found else None    # ("ship", "cancel")
```

For SQL nobody read, episodes hold each statement to the policy and the limits
of the database. Here each thread goes down one path to its end before the next:

<!-- example: a-search-on-episodes -->
```python
from concurrent.futures import ThreadPoolExecutor
from forklite.env import Environment

env = Environment.loads(base.to_bytes())
proposed = {**actions, "drop": "DROP TABLE orders"}

def walk(episode, path):                  # does the last action of the path, and goes on
    try:
        episode.sql(proposed[path[-1]])
    except forklite.Error:                # it was refused, or failed
        return []
    if episode.sql(broken):
        return [path]
    here, paths = episode.checkpoint(), []
    for name in proposed if len(path) < 3 else ():
        paths += walk(episode, (*path, name))
        episode.rewind(here)
    return paths

start = env.episode()
with ThreadPoolExecutor() as pool:        # a branch for each thread
    walks = [pool.submit(walk, start.branch(), (name,)) for name in proposed]
found_too = [path for done in walks for path in done.result()]
```

- **What the search keeps is what it costs.** A node adds the pages it does not
  share with its parent, and a page goes when no node that has it is held. The
  first search keeps a whole level, which grows with each step, and the second
  no more than the nodes on the path each thread is on. `live_pages` of
  `database.stats()` is the total, of the whole process.
- **It does not know a state it has seen.** Two paths can lead to the same rows,
  and `same_as` is false of two nodes that were written apart. A `diff` tells,
  and reads every table. Two things are cheaper. `same_as` can be true of a
  child and its parent, after an action that changed nothing, and then they are
  one state. And if you know which rows the actions touch, a query of these is a
  key for a `set`, with an `ORDER BY` and as a `tuple`: `query` gives a list.
- **On threads** the children of one node can be made at once, each on a fork of
  its own. An episode is for one thread at a time, so each has a `branch()`.

### A group of attempts at one task

To train or to compare agents, several attempts are made at one task from the
same state, each of a few steps, and the end of each gets a reward. An attempt is
a line of snapshots, and every end can be kept until the group is scored:

<!-- example: a-group-of-attempts -->
```python
import forklite

database = forklite.Database()
start = database.head.executescript("""
    CREATE TABLE stock(item TEXT PRIMARY KEY, held INT, promised INT);
    INSERT INTO stock VALUES ('bolt', 5, 8), ('nut', 9, 4), ('gear', 2, 2);
""")
attempts = {                              # what each agent did, a statement a step
    "buy": ["UPDATE stock SET held = held + 3 WHERE item = 'bolt'"],
    "cancel": ["UPDATE stock SET promised = 0", "DELETE FROM stock WHERE held > 8"],
    "nothing": [],
}
wanted = """
    SELECT count(*) = 3 AND sum(held < promised) = 0 AND sum(promised) = 14 FROM stock
"""

def attempt(state, steps):
    for sql in steps:                     # a model would choose it, from what it reads
        state = state.execute(sql)        # or `with state.begin() as tx:`, for several
    return state

ends = {name: attempt(start, steps) for name, steps in attempts.items()}
rewards = {name: end.query(wanted)[0][0] for name, end in ends.items()}
# {"buy": 1, "cancel": 0, "nothing": 0}
del ends                                  # and the pages only they had are gone
```

- **The time of a fork does not show here.** With a model in the loop, its answers
  are the time. What shows is memory: an end holds the pages its steps wrote, where a
  copy holds the whole database, so every end can be there at once, to be scored
  together, read again or gone on from.
- **A reward read by a query is cheap**: it costs what the query costs. For one that
  asks what else changed there is `diff`, and it costs by the size of the tables and not
  by what the attempt did, once for each end. Where the rows that matter are known, ask
  for those.
- **The SQL of an agent** is held here to the policy and the limits of the database, and
  a statement that fails raises and leaves the state it was given as it was. To have
  also a record of what an attempt did, make each an
  [episode](#episodes-forklite-env) of one environment.
- **One process.** Snapshots are not shared with another process.

### Code that opens its own `sqlite3` connection

Such code can start from a forklite state and be compared with it afterwards.
Code that can be given a `Snapshot`, a `Transaction` or a `Fork` needs none of
this. Nor does code that takes a connection of `sqlite3`, where
[`forklite.stdlib`](#pythons-own-sqlite3-on-a-branch-forklitestdlib) works: it
copies nothing. For code that takes a path, by a file:

<!-- example: own-connection-by-file -->
```python
import sqlite3
from contextlib import closing

import forklite

def rename(path):                     # the code under test
    with closing(sqlite3.connect(path)) as conn, conn:
        conn.execute("UPDATE users SET name = 'Ada' WHERE id = 1")

base = forklite.load("app.db").head
base.save("test.db")
rename("test.db")
after = forklite.load("test.db")      # once every connection is closed
changes = base.diff(after.head)
```

For code that takes a connection, in memory, on a Python where that does not
work:

<!-- example: own-connection-in-memory -->
```python
def remove(conn):                     # the code under test
    with conn:
        conn.execute("DELETE FROM users WHERE id = 2")

with closing(sqlite3.connect(":memory:")) as conn:
    conn.deserialize(base.to_bytes())
    remove(conn)
    assert not conn.in_transaction    # nothing is left open
    after = forklite.loads(conn.serialize())
changes = base.diff(after.head)
versions = sqlite3.sqlite_version, forklite.sqlite_version()
```

**End every transaction before the state is read back**, best by closing every
connection to the file. Neither `load` nor `serialize()` notices one that is
open: what comes back can have none, a part or all of what it changed, or be
damaged. So the `assert` above, as code that never commits can pass without it.
A connection made with `autocommit=False` always fails it: use a file there.

**A file left in WAL mode is refused** with `InvalidImageError`, also when every
connection is closed. Take it out of that mode before the `load`. This raises
`database is locked` while a connection that has run a statement on it is open:

<!-- example: leave-wal-mode -->
```python
with closing(sqlite3.connect("test.db")) as conn:
    conn.execute("PRAGMA journal_mode=DELETE")
```

It also mends the file of a process that was killed in a transaction, unless
that process had its journal in memory or off.

What else to know:

- **What it costs**: the database is copied whole each way, so a test costs by
  its size and not by what the code changes. The fork is lost: what comes back
  is [another database](#what-differs-between-two-snapshots) that shares no
  page with `base`, and the diff reads every table.
- **What it keeps**: the real driver, and the SQLite the application runs on.
  No policy, limit, deadline or quota of forklite holds the code there.
- **Two builds of SQLite are at work**, those in `versions`. The older one may
  not know what the other wrote in a schema, such as a `STRICT` table before
  3.37, and then it reads no table of that database. Functions differ as well,
  and forklite has none that the application made with `create_function`: a
  statement that needs one raises `SqliteError`. Nor has it a collation of the
  application, and a diff raises for a table `WITHOUT ROWID` that stores a
  column with one, in its key or not.
- **Give the options again**, the policy too, at `load` or `loads`: none is in
  the file or the bytes. The smaller limit of the two databases holds the diff,
  so where a test changes much, both need a larger `max_rows` or `max_bytes`.
- **An empty database** goes by a file. Its bytes are `b""`, for which
  `deserialize` raises `MemoryError`.

## Three things to know

**Connections are reused.** `Snapshot` and `Transaction` run on connections
from a pool, which is what makes a call cost microseconds and not a schema
load. So no connection object reaches Python on that path, and nothing may be
left on one. A policy refuses the `PRAGMA` statements that change settings;
with `policy="trusted"` it is for the program not to run them there. Use a
`Fork` for that; its connection is its own. `db.stats()` shows what the pool
did (`pool_opened`, `pool_reused`, `pool_discarded`).

A quick measurement, not a benchmark: on one desktop, with a release build and
a database of 20 tables, the median `query` of one row took 2.1 µs and the
median `execute` of a one-row update 4.5 µs with the pool, against 86 µs and
92 µs with `pool_size=0`.

**An open transaction keeps a connection to itself.** Do the slow work, such as
a call to a model, outside the `with` block. For one statement, `execute` and
`query` on the snapshot hold a connection only for the length of the call.

**Threads, not processes.** Snapshots can be used from many threads at once,
and the interpreter lock is released while SQLite runs. A `Transaction` and a
`Fork` can be passed between threads too; each lets one thread in at a time.
A database lives in one process; another process has to load its own.

## Python's own `sqlite3` on a branch: `forklite.stdlib`

Code that takes a connection of the standard module `sqlite3` gets a real one,
on a branch of a snapshot:

<!-- example: stdlib -->
```python
import forklite
from forklite.stdlib import StdlibFork

base = forklite.load("app.db").head
fork = StdlibFork(base)
conn = fork.connect()                 # a `sqlite3.Connection`
conn.execute("UPDATE users SET name = ? WHERE id = ?", ("Ada", 1))
conn.commit()
after = fork.snapshot()               # what was committed
conn.close()
changes = base.diff(after)
```

The module, its driver and its SQLite are those of the application. forklite
provides the file under them, so nothing of `sqlite3` is imitated and nothing
is copied to open the branch. With SQLAlchemy, which is no dependency of this
package:

<!-- example: stdlib-sqlalchemy -->
```python
from sqlalchemy import create_engine, text
from sqlalchemy.pool import StaticPool

fork = StdlibFork(base)
engine = create_engine("sqlite://", creator=fork.connect, poolclass=StaticPool)
with engine.begin() as conn:
    conn.execute(text("DELETE FROM users WHERE id = 2"))
changes = base.diff(fork.snapshot())
engine.dispose()
```

| Member | What it is |
|---|---|
| `StdlibFork(snapshot)` | A writable branch of the snapshot. It opens nothing yet |
| `connect(...)` | The connection. It takes the options of `sqlite3.connect`, all by name, but for `database` and `uri` |
| `snapshot()` | What was committed, as a `Snapshot` of the same database, with the connection open or closed |

**A fork has one connection at a time.** A second `connect` raises `Error`
until the first is closed, and then finds what that one committed. For two
branches make two forks; two connections that see each other's commits need a
database in a file. For a pool of SQLAlchemy this means:

- `StaticPool` gives the one connection to everybody, so two sessions that are
  open at once are in one transaction, as with `:memory:`.
- `NullPool` opens and closes one each time. A result that was not read to its
  end keeps the old one open: read it whole, or close it before the session. `QueuePool` with
  `pool_size=1, max_overflow=0` makes the second session wait for the first.
- The default for `sqlite://` keeps a connection for each thread, so a second
  thread gets the error.
- `connect_args` goes nowhere when there is a `creator`. For an application
  that is called on another thread, as by the test clients of web frameworks,
  use `creator=lambda: fork.connect(check_same_thread=False)`.

What else to know:

- **`sqlite3` has to load extensions**, since that is how its SQLite is told of
  the file. Not every Python is built with it, and without it `connect` raises
  `Error`. `hasattr(sqlite3.Connection, "enable_load_extension")` tells. It
  worked with the Python of Ubuntu, with those `uv` installs, and with the one
  GitHub's Windows and macOS machines come with. The installer of python.org for
  macOS, tried with 3.11, and the Pythons of the manylinux images cannot. No
  connection you get has the loading of extensions turned on.
- **Nothing of forklite holds the connection**: no policy, limit, deadline or
  quota, as on a `Fork`. It is not for SQL you do not trust. `foreign_keys` is
  off until the code turns it on, as in any connection of `sqlite3`.
- **An open transaction that wrote has no snapshot**: `snapshot()` raises
  `TransactionOpenError`, and it does after `BEGIN IMMEDIATE`, and after a write
  in `locking_mode=EXCLUSIVE` until the connection is closed. What was not committed when the connection
  closes is gone.
- **Close a cursor left before its last row, and then the connection.** In the
  other order SQLite keeps the database open, the cursor cannot be closed any
  more, and the next `connect` raises until nothing refers to it. So does what
  is left of a `factory` that raised, until it is collected.
- **`ATTACH` and `VACUUM INTO` with a plain path fail**, as on a `Fork`. Name the
  VFS of the system: `ATTACH 'file:/data/other.db?vfs=unix' AS other`, and
  `vfs=win32` on Windows.
- **The journal is in memory.** In a mode that needs a file a write fails with
  `unable to open database file`, and so does one in the `__init__` of a
  `factory`, which runs before the mode is set. Leave `journal_mode=OFF`
  alone: with it a rollback can damage the database, and a snapshot then has the
  damage.
- **`deserialize` is refused** on the connection, as it would put another
  database in the place of the fork, and so is a second `__init__`. Use
  `backup` to copy one into it, but not one in WAL mode, after which the fork
  cannot be read. A `factory` has to be a class and is subclassed for this. Code
  that goes past a refusal, as by `sqlite3.Connection.deserialize(conn, ...)`,
  and then closes the connection leaves a fork whose snapshot is of before, with
  no error.
- **Two builds of SQLite are at work**, as in
  [the section above](#code-that-opens-its-own-sqlite3-connection): the one of
  `sqlite3` writes, and that of forklite reads the snapshot.
- **Code that opens a path by itself**, as Django does, is not reached. That
  section has the way by a file.

A quick measurement, not a benchmark: on one Linux machine, with a database of
1 GB, a connection was open after 0.12 ms, against 350 ms for `deserialize`
into `:memory:`, and `snapshot()` took 3 µs, against 760 ms for `serialize()`.
Between them the connection is somewhat slower than one on `:memory:`: 1.0 to
1.2 times the time for reads, 1.6 times for small updates with a commit each.
On 1 MB the updates took 1.1 times as long.

## Checking what changed: `forklite.testing`

A test says which rows it expects to have changed, and that no other did:

<!-- example: changes -->
```python
import forklite
from forklite.testing import Changes

before = forklite.load("app.db").head
with before.begin() as tx:            # what is tested
    tx.execute("UPDATE users SET name = 'Ada' WHERE id = 1")
    tx.execute("DELETE FROM users WHERE name = 'Grace'")
    tx.execute("CREATE INDEX by_name ON users(name)")

changes = Changes(before, tx.snapshot)
changes.updated("users", {"id": 1}, was={"name": "Augusta"}, now={"name": "Ada"})
changes.deleted("users", {"name": "Grace"})
changes.schema_added("index", "by_name")
changes.no_other()                    # fails if another row differs
```

`Changes(before, after, *, accept=(), count_sqlite=False)` makes the whole
[diff](#what-differs-between-two-snapshots) of two snapshots, which reads
every table unless they share every page, and keeps it as `diff`.

| Call | It holds when |
|---|---|
| `inserted(table, where, *, now=None)` | one row that was inserted is the one `where` names |
| `updated(table, where, *, was=None, now=None, also=())` | the same of a row that was updated |
| `deleted(table, where, *, was=None)` | the same of a row that was deleted |
| `schema_added(kind, name)`, `schema_removed(kind, name)` | the schema has, or had, such a `"table"`, `"index"`, `"view"` or `"trigger"`. One whose statement changed is both |
| `no_other()` | no row and no row of the schema differs that no call named, in the tables of the application, and no row that `updated` named changed in a column it did not name. It returns the names of the tables SQLite keeps for itself that differ |

`where`, `was` and `now` map columns to values. `was` is what `before` has and
`now` what `after` has, in every call. `where` goes by the row as `after` has
it, and for a deleted row as `before` has it. Any column can name a row, and so
can the rowid, under the name in `TableDiff.key`: `{"rowid": 7}`. A query has
the rowid of a row that is there: `SELECT rowid FROM orders WHERE code = 'e'`.

If a row that `updated` named changed in a column that is not in `where`, `was`
or `now`, `no_other` fails and says from what to what. `also=("changed_at",)`
names columns that may have changed to a value the test does not know, and need
not have. Nobody looks at those. **A column of an inserted row that no call
names is not checked.**

**A call ends in one of three ways.**

- It holds, returns, and the row is accounted for. A row can be named once: of
  two calls for one row the second fails.
- It does not hold, and raises `AssertionError` with what was asked for and
  what was found, long values and long lists cut.
- It could not be evaluated, and raises `NotEvaluatedError`, which is a
  `forklite.Error` and no `AssertionError`: `where` fits more than one row, or
  the table was not compared. An error of SQLite or a limit of the database is
  raised as it is: by `Changes(...)`, which makes the diff, and by a call that
  reads more. Old values are read from `before` for `was`, for `where` of a
  deleted row and by `no_other`, and the names of the columns, a row for each,
  for any call on a table with no row that differs.

A `Changes` is for one thread at a time.

A table or a column that is not there, `NaN`, which SQLite stores as NULL, and
an integer of more than 64 bits raise `ValueError`. `True` raises `TypeError`:
write `1`. Values are compared as a diff compares them, and as SQLite stored
them: `1` is not `1.0`, `"5"` in an `INTEGER` column is `5`, and `0.0` is `-0.0`.

**A table that was not compared** makes `no_other` raise `NotEvaluatedError`
with the reason, unless `accept` names the table. The rows of a table in
`accept` are left out, compared or not; its row of the schema is not. With a
virtual table go the shadow tables that `diff_coverage` says are its, rows and
schema.

**In a migration** a table whose `CREATE TABLE` statement changed has no rows
to expect, since a diff gives it whole as inserted. Name it in `accept`, and
its two statements with `schema_removed` and `schema_added`. The other tables
are still checked, and the rows of this one are for a query on each snapshot. A
table that was dropped is accepted too, and named with `schema_removed`.

**What SQLite keeps for itself**, such as `sqlite_sequence`, is left out, and
so is the index it makes for a `UNIQUE` column of a table that is new or gone.
After an insert into an `AUTOINCREMENT` table that was deleted again `no_other`
returns `("sqlite_sequence",)`: the rows are the same, and the next id is not.
`count_sqlite=True` holds these to what the others are held to.

**A diff compares two states**, and not what ran between them:

- What a trigger writes and what a foreign key cascades to are changes too, in
  their own tables.
- An `UPDATE` to the values that were there is no change.
- A row that was deleted and written again, as `INSERT OR REPLACE` does, is the
  same row if `TableDiff.key` has the same values for it. As it was it is no
  change, and with another value it was updated. So it is with an `INTEGER
  PRIMARY KEY` and in a table `WITHOUT ROWID`. In any other table it can get
  another rowid, and then one row was deleted and one inserted.
- No diff compares `user_version`, `application_id` and the rest that
  `before.diff_coverage(after).outside` lists. Read those two with a query,
  `PRAGMA user_version`.

For the rest a query is enough: `SELECT count(*) FROM users` for a table that
is to be empty, `SELECT count(*) FROM sqlite_schema WHERE type = 'index' AND
name = 'by_name'` for an index, and `PRAGMA foreign_key_check`, which returns a
row for each key that leads nowhere. `PRAGMA integrity_check` runs on a `Fork`:
every policy but `"trusted"` refuses it.

## Checking a migration

A migration runs on a `Fork`, so the database it started from is still there
to be compared with, and several scripts for one change can each be tried on
the same data. Here `price`, in dollars as a `REAL`, is to become
`price_cents`, an `INTEGER`, and nothing else is to change:

<!-- example: migration -->
```python
import forklite
from sqlite3 import (
    SQLITE_CONSTRAINT_CHECK,
    SQLITE_CONSTRAINT_FOREIGNKEY,
    SQLITE_CONSTRAINT_NOTNULL,
)

db = forklite.Database()
db.promote(db.head.executescript("""
    CREATE TABLE orders(id INTEGER PRIMARY KEY, placed_on TEXT NOT NULL);
    CREATE TABLE order_item(
        id INTEGER PRIMARY KEY,
        order_id INTEGER NOT NULL REFERENCES orders(id),
        price REAL NOT NULL CHECK (price >= 0));
    CREATE INDEX order_item_order ON order_item(order_id);
    INSERT INTO orders VALUES (1, '2026-01-05'), (2, '2026-02-07');
    INSERT INTO order_item VALUES (1, 1, 19.99), (2, 1, 0.29), (3, 2, 150.0);
"""))
base = db.head

UP = """
    BEGIN;
    CREATE TABLE item_new(
        id INTEGER PRIMARY KEY,
        order_id INTEGER NOT NULL REFERENCES orders(id),
        price_cents INTEGER NOT NULL CHECK (price_cents >= 0));
    INSERT INTO item_new
        SELECT id, order_id, CAST(round(price * 100) AS INTEGER) FROM order_item;
    DROP TABLE order_item;
    ALTER TABLE item_new RENAME TO order_item;
    CREATE INDEX order_item_order ON order_item(order_id);
    COMMIT;
"""

def migrate(state, script):
    with state.fork() as fork:                     # a failed script leaves nothing
        fork.execute("PRAGMA foreign_keys = OFF")  # as your migration runner does
        fork.executescript(script)
        return fork.snapshot()                     # raises if a transaction is open

def structure(state):
    """The columns, foreign keys and indexes of the table, from the pragmas."""
    with state.fork() as fork:
        return [fork.query(sql) for sql in (
            """SELECT name, type, "notnull", dflt_value, pk, hidden
               FROM pragma_table_xinfo('order_item') ORDER BY cid""",
            """SELECT id, seq, "table", "from", "to", on_update, on_delete
               FROM pragma_foreign_key_list('order_item') ORDER BY id, seq""",
            """SELECT i.name, i."unique", i.partial, c.name, c."desc", c.coll
               FROM pragma_index_list('order_item') AS i,
                    pragma_index_xinfo(i.name) AS c
               WHERE c."key" ORDER BY i.name, c.seqno""",
        )]

def refusal(state, sql):
    """The code of the error `sql` meets on a fork thrown away, or None."""
    with state.fork() as fork:
        try:
            fork.execute(sql)
        except forklite.SqliteError as error:
            return error.extended_code

def sound(before, after):
    """What holds for the way up and the way down."""
    assert after.query("PRAGMA foreign_key_check") == [], "orphans"
    with after.fork() as fork:                     # a policy refuses it elsewhere
        assert fork.query("PRAGMA integrity_check") == [("ok",)], "integrity"
    # The rows are those there were, by key, with what was to stay.
    kept = "SELECT id, order_id FROM order_item ORDER BY id"
    assert after.query(kept) == before.query(kept), "rows"

def nothing_else(before, after):
    """The rows of the other tables, by the diff, and the rest of the schema
    with every trigger, by its text."""
    for table in before.diff_summary(after).tables:
        # Not the statistics of ANALYZE, which go with the table that is dropped.
        if table.name != "order_item" and not table.name.startswith("sqlite_stat"):
            counts = (table.deleted, table.inserted, table.updated)
            assert counts == (0, 0, 0), "other tables"
    rest = """SELECT type, name, tbl_name, sql FROM sqlite_schema
              WHERE tbl_name <> 'order_item' OR type = 'trigger'
              ORDER BY type, name"""
    assert after.query(rest) == before.query(rest), "other schema"

def check(before, after):
    columns, keys, indexes = structure(after)
    _, keys_before, indexes_before = structure(before)
    assert columns == [
        ("id", "INTEGER", 0, None, 1, 0),
        ("order_id", "INTEGER", 1, None, 0, 0),
        ("price_cents", "INTEGER", 1, None, 0, 0),
    ], "columns"
    assert keys == keys_before, "foreign keys"
    assert indexes == indexes_before, "indexes"

    sound(before, after)
    types = "SELECT typeof(price_cents), count(*) FROM order_item GROUP BY 1"
    (count,) = before.query("SELECT count(*) FROM order_item")[0]
    assert after.query(types) == [("integer", count)], "types"
    dollars = before.query("SELECT price FROM order_item ORDER BY id")
    cents = after.query("SELECT price_cents FROM order_item ORDER BY id")
    assert all(abs(c - d * 100) < 0.5 for (d,), (c,) in zip(dollars, cents)), "amounts"

    # What must fail, and for which reason, and what must not.
    insert = "INSERT INTO order_item(order_id, price_cents) VALUES "
    assert refusal(after, insert + "(2, 500)") is None, "a sound row"
    assert refusal(after, insert + "(9, 500)") == SQLITE_CONSTRAINT_FOREIGNKEY, "no order"
    assert refusal(after, insert + "(2, -1)") == SQLITE_CONSTRAINT_CHECK, "negative price"
    no_price = "INSERT INTO order_item(order_id) VALUES (2)"
    assert refusal(after, no_price) == SQLITE_CONSTRAINT_NOTNULL, "no price"
    nothing_else(before, after)

# Two scripts for one change, each on the same base and judged against it.
# The second cuts the fraction off: 0.29 dollars become 28 cents.
verdicts = {}
for name, script in {"round": UP, "cut": UP.replace("round(price * 100)", "price * 100")}.items():
    try:
        check(base, migrate(base, script))
        verdicts[name] = "passed"
    except AssertionError as failed:
        verdicts[name] = f"rejected: {failed}"
    except forklite.Error as error:
        verdicts[name] = f"did not run: {error}"

# The way down starts where the way up ended, and has to give the base again.
DOWN = """
    BEGIN;
    CREATE TABLE item_old(
        id INTEGER PRIMARY KEY,
        order_id INTEGER NOT NULL REFERENCES orders(id),
        price REAL NOT NULL CHECK (price >= 0));
    INSERT INTO item_old SELECT id, order_id, price_cents / 100.0 FROM order_item;
    DROP TABLE order_item;
    ALTER TABLE item_old RENAME TO order_item;
    CREATE INDEX order_item_order ON order_item(order_id);
    COMMIT;
"""
def check_down(base, back):
    assert structure(back) == structure(base), "structure"
    sound(base, back)
    everything = "SELECT * FROM order_item ORDER BY id"
    assert back.query(everything) == base.query(everything), "prices"
    negative = "UPDATE order_item SET price = -1"
    assert refusal(back, negative) == SQLITE_CONSTRAINT_CHECK, "negative price"
    nothing_else(base, back)

check_down(base, migrate(migrate(base, UP), DOWN))
```

The checks are those of this change, so write your own for yours. They are
`assert` statements, as in a test, which `python -O` drops.

- **Foreign keys** are [on from the start](#foreign-keys-are-enforced) here.
  SQLite's own
  [procedure for changing a table](https://www.sqlite.org/lang_altertable.html#otheralter)
  turns them off first, and with them on a `DROP TABLE` of a table that others
  refer to deletes its rows first, which can cascade. Set on the fork what your
  migration runner sets.
- **Ask the pragmas for the structure**, not the text of `sqlite_schema`, which
  differs for one structure written two ways. What these three queries do not
  show includes the body of a `CHECK`, `AUTOINCREMENT`, what a constraint does
  on a conflict, the collation of a column, the expression of a generated
  column, the `WHERE` of a partial index, whether a foreign key is deferred,
  and whether a table is `STRICT`. A statement that must
  fail or must succeed asks for some of these.
- **The diff does not compare the rows of the table that changed** with the old
  ones: its `CREATE TABLE` statement differs, so it is
  [new as far as a diff goes](#what-differs-between-two-snapshots). That is
  what the queries on the two snapshots are for. They are held to `max_rows`
  and `max_bytes` of the database.
- **A table the diff does not compare**, such as a virtual one, has `None` for
  its counts and fails the check above: compare it with a query. No diff
  compares `user_version` or what else
  [`diff_coverage` lists as outside](#how-much-differs-and-what-a-diff-looks-at).
- **What none of this finds** is a change of meaning that you did not ask
  about: a unit, a default, a column that is read in another way.

## A catalog of images: `forklite.catalog`

A directory in which snapshots are saved under a name and found again, by this
process or by another one:

<!-- example: catalog -->
```python
import forklite
from forklite.catalog import Catalog

catalog = Catalog("images")           # a directory; the first put makes it
base = forklite.load("app.db").head
catalog.put("shop", base)             # FileExistsError if the name is taken
smaller = base.execute("DELETE FROM users WHERE id > 1")
catalog.put("shop", smaller, replace=True)

image = catalog.get("shop")           # name, path, size_bytes, sha256
db = forklite.load(image.path, policy="dml", deadline=5.0)
```

| Object | What it is |
|---|---|
| `Catalog` | The images of a directory: `put(name, snapshot, *, replace=False)`, `get(name)`, `names()`, `remove(name)` |
| `Image` | What was put: `name`; `path`, of a file any SQLite opens; `size_bytes`, that of the snapshot; `sha256`, of its bytes, in hexadecimal |

`get` opens no database. **No policy and no limit is in a catalog**: give them
at `load`, as for any other file.

- **Names** are 1 to 64 of the characters `a-z`, `0-9`, `.`, `_` and `-`, with
  a letter or a digit at both ends. Any other raises `ValueError`, on every
  system: capitals, which Windows and macOS take for small letters, accents,
  separators, `..`, a dot at the end. `con` and the others that Windows keeps
  for itself are names like any other, as every file has more in its name.
- **How long an image is kept**: until its name is replaced or removed. Nothing
  else removes one, and nothing is removed for its age or its size. `get` and
  `remove` raise `FileNotFoundError` for a name that is not there.
- **Which is believed**: a name is what its manifest says, a small file beside
  the images, one for each name. `get` compares the size of the image with it
  and raises `InvalidImageError` if they differ or the image is gone. The name
  is still taken then: replace or remove it. A manifest that cannot be read,
  or that is of another name, raises the same error from every call but
  `names()` and is left for you to look at.
- **The digest** is of the bytes that were put, and no call here checks it: that
  means to read the whole file, which `get` does not. To check it, read the
  file once and load what was read:
  `data = open(image.path, "rb").read()`, compare
  `hashlib.sha256(data).hexdigest()` with `image.sha256`, and
  `forklite.loads(data)`. It tells of damage and of mistakes. It is no defence
  against somebody who can write to the directory, who can write a manifest
  that agrees. To make it, `put` holds a copy of the database in memory.
- **A call that was interrupted**, by an exception or because its process was
  killed, was made whole or not at all: after a `put` the name is at the new
  image, or it is at the old one or free, as it was. Files that no name is at
  can be left. The next `put` or `remove` of the name takes them away, and
  `remove` does so for a name that is not there too. An `OSError` of `put`
  says that the name is as it was, and `put` then takes away what it wrote, if
  it has a turn for that.
- **A path is of one `put`** and is never written again. Once the name is
  replaced or removed, the file is gone: `load` raises `FileNotFoundError`, and
  another `get` has the new path. A database that was loaded is not touched, as
  it is in memory. A program that has the file open goes on reading the old
  image on Linux and macOS. On Windows a file stays while Python or SQLite has
  it open: `put` leaves it for the next `put` or `remove` of the name, and
  `remove` takes the name away and raises `PermissionError`; call it again when
  the file is closed. Open an image to read: what writes to it changes it for
  everyone.
- **Threads and processes** of one machine can use a directory at once. A call
  waits for its turn, which is short, as images are written outside of it. A
  `put` lists the directory in its turn: on one machine that took 5 ms with
  1,000 images and 50 ms with 20,000. The turn is a lock of the system on
  `catalog.lock`, and a process that ends has it no more, however it ends. One
  case is different: if it is killed in its turn, on Linux or macOS, a child
  that it forked in that turn has the lock until the child ends too. A call
  that has no turn for a minute raises `TimeoutError`. Of two that put one name
  without `replace`, one is refused.
- **The files of others**: the catalog takes for its own `catalog.lock`, which
  is to stay where it is, and `image-<name>.json`, `image-<name>.<digits>` and
  `image-<name>.<digits>.tmp`, with 16 hexadecimal digits. It changes and
  removes nothing else, nor an `image-<name>.json` that it did not write, nor
  an `image-<name>.<digits>` that is a file or a link to a directory, a
  junction of Windows too: that stays, with all it leads to, and `remove` takes
  no notice of it. A file of yours in the directory of an image stays there,
  and `remove` then raises `OSError` when the name and the image are gone.

Use a local drive: a network drive was not tried, and not all of them have
such locks. That an image outlives a loss of power is not promised, as for
`save`.

## Not there yet

- A policy, a deadline and a quota bound what the SQL of a call may do,
  for how long and in how many pages. They are not a boundary around SQLite
  itself: a fault in SQLite is not something they stop, so they are not
  enough for SQL from a source that means harm.
- No DB-API (PEP 249) layer over the SQLite of forklite. SQLAlchemy and pandas
  work on the SQLite of Python, with one connection to a branch
  ([`forklite.stdlib`](#pythons-own-sqlite3-on-a-branch-forklitestdlib)).
- Wheels do not support the free-threaded build of Python.

## Building and testing

From the root of the repository, `cargo xtask python` (`just python`) builds
the wheel in a new virtual environment under `target/python`, installs it and
runs the tests against what was installed. It needs Python 3.11 or newer and
a Rust toolchain.

A workflow of the repository (`.github/workflows/wheels.yml`) runs the same
command on Linux x86-64 and arm64, Windows x86-64 and macOS arm64, so each
of the four wheels is built and tested on the platform it is for. Its weekly
run covers the four, and its run for a pull request leaves macOS out. Each
wheel is tested on Python 3.11, the oldest it is for, and on one more: 3.15 for
Linux, and for Windows and macOS the one the runner comes with.
A wheel that passed is kept as an artifact of the run. The workflow publishes
nothing. Its Linux wheels are manylinux wheels that need glibc 2.28 or newer,
which Ubuntu 20.04, Debian 10 and RHEL 8 have. They are built and tested in a
container with that glibc. A wheel that you build on a newer Linux may need a
newer one.

The same workflow makes a source distribution (`cargo xtask python-sdist`), for
a system that none of the four wheels is for. It holds the library too, so it
builds outside the repository, with Rust 1.95 or newer and a C compiler.

To work on the package in place:

```sh
cd python
python -m venv .venv
.venv/bin/pip install maturin pytest hypothesis pytest-xdist    # .venv\Scripts\pip on Windows
.venv/bin/maturin develop
.venv/bin/pytest
```

The tests compare this package with the standard `sqlite3` module: every
snapshot against an independent copy made with the backup API
(`tests/test_differential.py`), every value against what `sqlite3` stores
and returns for it (`tests/test_values.py`), and every diff by applying it to
such a copy of the first snapshot, which must then hold what the copy of the
second holds (`tests/test_diff.py`). Every episode is compared with a copy
of its own after each step, taken alone, in turns with others, on threads
and beside those made of it (`tests/test_env.py`). Every episode that is
restored is compared with the one that was saved and with what `sqlite3` reads
in the two files (`tests/test_restore.py`). A record is compared with
a model of the calls that were made (`tests/test_record.py`).
`FORKLITE_FIRST_SEED` moves the seeds of the first.
