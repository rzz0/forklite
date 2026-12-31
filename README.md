# <picture><source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/rzz0/forklite/main/docs/logo/lockup-dark.svg"><img src="https://raw.githubusercontent.com/rzz0/forklite/main/docs/logo/lockup.svg" alt="forklite" width="300"></picture>

[![website](https://img.shields.io/badge/website-forklite.org-E8590C)](https://forklite.org)
[![crates.io](https://img.shields.io/crates/v/forklite.svg)](https://crates.io/crates/forklite)
[![docs.rs](https://docs.rs/forklite/badge.svg)](https://docs.rs/forklite)
[![ci](https://github.com/rzz0/forklite/actions/workflows/ci.yml/badge.svg)](https://github.com/rzz0/forklite/actions/workflows/ci.yml)
![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)

**In-memory SQLite that forks, for Rust.** forklite is an embedded SQLite
database kept in memory, in which every version is an immutable snapshot. A
program starts any number of branches from a snapshot, runs SQL on each
without the others seeing it, queries the results side by side and keeps
the ones it wants.

A branch is a full, independent database as far as SQL can tell, but
starting one copies a pointer, not data. Writes made afterwards copy only
the pages they touch. So a branch of a 1 GB database starts as fast as one
of a 10 MB database, and a version takes memory only for the pages it
changed.

It is a library, in the process of the program that uses it. There is no
server and no network, and nothing is on disk unless the program exports
it.

**If you use FTS5:** 0.1.0 and 0.1.1 could damage FTS5 tables with
`secure-delete`. Who is affected and what to do is in the first item of 0.2.0
in the [changelog](https://github.com/rzz0/forklite/blob/main/CHANGELOG.md).

## What is released, and what is not

This page describes three things that are not equally ready, and says which
one it is talking about.

| | Where it is | What it is |
|---|---|---|
| **Released** | `forklite` 0.2.0 on crates.io | `Db`, `Snapshot` and `Fork`; `apply`, `read`, `fork`, `promote`, `compare_and_promote`; import and export of a database image. Everything on this page is about this, unless it says otherwise. 0.2.0 has changes that break code written for 0.1, and [CHANGELOG.md](https://github.com/rzz0/forklite/blob/main/CHANGELOG.md) lists them |
| **In the next release** | On `main`. In 0.2.0 it is there, hidden from the documentation and not part of the stable API | The exact length of a snapshot in bytes and the page size SQLite gave it (`Snapshot::size_bytes`, `Snapshot::sqlite_page_size`), and how many pages one snapshot does not share with another (`Snapshot::pages_not_shared_with`). Transactions that are handed out (`Snapshot::begin`), which a commit now consumes. Three options that hold SQL the program did not write: `Options::policy`, `Options::deadline` and `Options::quota_pages`, with the counters of the quota in `Stats`. A row-by-row comparison of two snapshots (`Snapshot::diff`), its counts, its first rows and what it covers (`Snapshot::diff_summary`, `Snapshot::diff_preview`, `Snapshot::diff_coverage`) |
| **Released, alpha** | `forklite` 0.2.0 on PyPI, [python/](https://github.com/rzz0/forklite/blob/main/python/README.md) | A Python package over the same engine, with episodes for evaluating a program that writes SQL, a plugin for pytest and checks of what a test changed. Its names may still change in any 0.x version |

## What it is for

Programs that explore many possible states of the same data and keep only
some of them. How far each use has been taken:

| Use | What there is for it |
|---|---|
| A tool with several candidate changes for a database, such as migrations or data repairs, that runs each against the real data and keeps the one that passes its checks | Released. The [`candidates`](https://github.com/rzz0/forklite/blob/main/forklite/examples/candidates.rs) example and its tests |
| Tests that all start from one preloaded database, commit freely and run in parallel | Released. The [`fixtures`](https://github.com/rzz0/forklite/blob/main/forklite/examples/fixtures.rs) example. The crate has no integration with a test framework: the tests call the library. The [Python package](#python-alpha), which is alpha, has a plugin for pytest |
| Evaluating a program that writes SQL, an agent for one: each attempt on its own line of versions, with a way back and a record of what it changed | Released, alpha: the episodes of the [Python package](#python-alpha), over the policy and limits. Not measured with a model in the loop, and where each step waits for a model the speed of a branch does not show ([When not to use it](#when-not-to-use-it)) |
| A planner or solver that tries many next moves from one state, scores each with a query and continues from the best few (beam search, Monte Carlo tree search, best-first search), where the rules are already SQL or the state does not fit simple data structures ([When not to use it](#when-not-to-use-it)) | Released. The [`beam`](https://github.com/rzz0/forklite/blob/main/forklite/examples/beam.rs) and [`mcts`](https://github.com/rzz0/forklite/blob/main/forklite/examples/mcts.rs) examples, and the two shapes the [benchmarks](https://github.com/rzz0/forklite/blob/main/docs/benchmarks.md) measure |
| A simulation that branches at every decision and compares the outcomes, under the same condition | Released. The [`game`](https://github.com/rzz0/forklite/blob/main/forklite/examples/game.rs) example, its tests and [its times](https://github.com/rzz0/forklite/blob/main/docs/benchmarks.md#a-game-that-looks-ahead), next to those of a rollback |

With stock SQLite the choices are to copy the database for every branch,
which is slow and takes memory in proportion to its size, or to use
savepoints, which only work for one branch at a time. forklite keeps
thousands of versions alive at once, each holding only what it changed.

**Status: research prototype.** Everything lives in memory: no durability,
no network, no server, no merging of branches. The API will change. The
engine is unmodified SQLite, bundled through `rusqlite`, so SQL, JSON and
FTS5 behave as usual. It has the options `rusqlite` builds it with: foreign
keys, for one, are [enforced by default](#rules-for-closures), and there are no
math functions. Tested on Linux and Windows on every change and on macOS once
a week; measured on Windows and Linux.

## Install

```sh
cargo add forklite
```

or, in `Cargo.toml`:

```toml
[dependencies]
forklite = "0.2"
```

That is 0.2.0, the released crate. It needs Rust 1.95 or later and a C
compiler, because SQLite is built from source (the MSVC build tools on
Windows, `gcc` or `clang` elsewhere). `rusqlite` is re-exported as
`forklite::rusqlite`, so you do not need to depend on it yourself. Its types
are part of forklite's API, so a release that moves to a new major version
of `rusqlite` is a breaking one.

## Quickstart

This program runs on 0.1.1 and on 0.2.0 alike:

```rust
use forklite::rusqlite::Connection;
use forklite::{Db, Error, Options};

fn main() -> Result<(), Error> {
    let db = Db::new(Options::default())?;
    let (_, base) = db.head().apply(|tx| {
        tx.execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);
             INSERT INTO t VALUES (1, 10);",
        )
    })?;

    // Two branches from the same snapshot. Neither sees the other.
    let (_, a) = base.apply(|tx| tx.execute("UPDATE t SET v = v + 1", []))?;
    let (_, b) = base.apply(|tx| tx.execute("UPDATE t SET v = v * 5", []))?;

    let v = |c: &Connection| c.query_row("SELECT v FROM t", [], |r| r.get::<_, i64>(0));
    assert_eq!((base.read(v)?, a.read(v)?, b.read(v)?), (10, 11, 50));

    // The winner becomes the head. The other branch is dropped like any value.
    db.promote(&b);
    Ok(())
}
```

What that program built:

```mermaid
flowchart LR
    base["base<br/>v = 10"] -->|"apply: v + 1"| a["a<br/>v = 11"]
    base -->|"apply: v * 5"| b["b<br/>v = 50"]
    b -.->|promote| head(["head of db"])
```

Comparing two versions is what the program does there: it runs the same query
on each. `Snapshot::diff` compares them row by row. In 0.2.0 it is not part of
the stable API; from the next release on it is.

## Files: import and export

A database comes from a file and goes to one as a copy of its bytes.
Nothing ties a `Db` to a file afterwards.

- **Import.** `Db::import_file("app.db", ..)` reads the main database file
  whole into memory, as plain bytes; `Db::import_bytes` takes the same
  bytes from memory. No SQLite lock is taken and no recovery is run. A
  `-journal` file beside the database is not looked at, so a file that
  still needs its journal rolled back, or that something is writing, loads
  as an inconsistent or corrupt database. A file in WAL mode is refused,
  because its latest pages may not be in the main file: convert it first
  with `PRAGMA journal_mode=DELETE`. To copy a database in use, make the
  copy with `VACUUM INTO` or the backup API and import that. An image
  shorter than its header says, one that was cut short or is still being
  written, is refused too.
- **Export.** `snapshot.export_file(..)` writes the image of one snapshot
  to a file; `export_bytes()` returns it. Never export over a database that
  something else has open.
- **Everything else is in memory.** A version that was not exported is
  gone when the process ends, and an exported file does not follow the
  database: what is written after the export is not in it.

`import_file` gives back what it read while it builds the database. With a
global allocator that cannot shrink a block where it is, it holds both whole
and needs twice the memory of the database. `export_file` copies the
database to the file 256 KiB at a time. Of how the file gets there, three
things are told apart:

- **Asked for.** A file is written when `export_file` is called and at no
  other time.
- **Atomic.** What is at the path is replaced whole or not at all: the image
  goes to a new file in the same directory, which is then renamed. After an
  error the old file is as it was, and if the process is killed one of the
  two is there, whole. A symbolic link, a device, a file the process may not
  write, and a path with a `-wal` file beside it or a `-journal` file that is
  not empty are refused. A single file mounted into a container cannot be
  replaced: mount its directory.
- **Durable.** Not promised. The image is synced before the rename, but after
  a loss of power the export may not have happened.

The new file has the permissions of the old one. An access list is kept on
Linux, macOS and Windows, or the export fails. The documentation of the
function says what else becomes of the old file, and what happens when
something else has it open.

## Examples

Complete programs in [forklite/examples](https://github.com/rzz0/forklite/tree/main/forklite/examples). From a checkout,
`cargo run --release -p forklite --example <name>` runs one.

| Example | The situation |
|---|---|
| [`candidates`](https://github.com/rzz0/forklite/blob/main/forklite/examples/candidates.rs) | One change request, five candidate migrations. Each runs against the whole database on its own branch and thread, the same checks judge every result, and the one that passes becomes the head. |
| [`fixtures`](https://github.com/rzz0/forklite/blob/main/forklite/examples/fixtures.rs) | A test suite for code that commits its own transactions, so a rollback cannot undo it. The database is loaded once and every test gets a private copy. |
| [`game`](https://github.com/rzz0/forklite/blob/main/forklite/examples/game.rs) | Characters of a text game who play out a hundred futures of the world, compare them and choose the one that happens, also when the world moved while they were thinking. It times them against rolling back on one connection. |
| [`beam`](https://github.com/rzz0/forklite/blob/main/forklite/examples/beam.rs), [`mcts`](https://github.com/rzz0/forklite/blob/main/forklite/examples/mcts.rs) | The two search shapes the benchmarks measure, on small textbook problems: every state of the search is a snapshot. They show how to use the library, not when: problems this small need no database. |

`game` has a character that plays each of the 100 turns open to it and takes
the best, and a pet that walks 100 paths of 50 steps and is asked for the one
with the most experience, the least damage or the most gold. A future is one
`apply`: a branch, a transaction, a score by a query and a snapshot. What it
prints, before its times:

```text
the world: 40000 rooms, 20020 monsters, 3.6 MiB

the seer saw 100 turns, worth 156 to 292, and took cleave on monster 11 (AsSeen)

the pet saw 100 paths of 50 steps; the futures hold 4.8 MiB:
  Experience  path 91: 111 exp, 111 gold, 73 damage, 26 moves, ends in room 104 east, 99 south
  Safety      path 67:  42 exp,  39 gold, 19 damage, 41 moves, ends in room 104 east, 98 south
  Gold        path 95:  78 exp, 161 gold, 83 damage, 22 moves, ends in room 102 east, 99 south
it took the path for gold (PlayedAgain: the world had moved)
```

It also plays the same futures on one connection of stock SQLite, which undoes
each with a rollback. On one thread that was the faster way: 1.7 ms against
2.2 ms for the 100 turns and 10.1 ms against 12.2 ms for the 100 paths, on a
shared virtual machine that is not the computer of the other figures. It is
enough for a character that only wants to know which turn to take. What the
branches give for the difference:

- **The futures are still there.** Three goals chose among the same hundred
  paths without playing any again, and each future can be queried.
- **The world is not taken.** Others read it and change it while the character
  thinks.
- **Several threads look ahead at once.** Four took about 0.6 of the time of
  one for the paths. For the turns, of about 25 µs each, they took longer.

[docs/benchmarks.md](https://github.com/rzz0/forklite/blob/main/docs/benchmarks.md#a-game-that-looks-ahead)
has the times, also for a world 16 times as large, and what the futures hold.

The chosen branch becomes the world through `compare_and_promote`. If the world
moved in the meantime, the choice is played again on the new one with the same
dice, because there is no merge. It may then turn out otherwise than it was
seen, and no longer be the best. So that it can be played again at all, the
dice come from the program, with one seed for each future, and not from SQLite's
`random()`. A database outside forklite learns of any of it only if the program
writes it there.

The world of the example is made up. The tests hold each of the 200 futures, in
what it returned and in the rows it left, to the same one played on stock
SQLite.

`candidates` turns a price column from dollars in a `REAL` into cents in an
`INTEGER`, with nothing else changed. Four checks judge a result: the table
has the columns that were asked for, declared as the old ones were; every
item is still there with its order, product and quantity, and its amount is
a whole number within half a cent of the old price; no foreign key is
broken; and the query the application runs for one order is still an index
search. The second one reads the old and the new database at the same
moment. One run, recorded with 0.1.1; the times are of that run:

```text
200000 orders, 26.3 MiB, loaded in 561 ms

cast     rejected    514 ms  28588 of 500662 amounts are more than half a cent off; item 18: $138.14 became 13813 cents
strict   failed        0 ms  sqlite: Cannot add a NOT NULL column with default value NULL
default  rejected    561 ms  column `price_cents INTEGER NOT NULL DEFAULT 0` should be `price_cents INTEGER NOT NULL`
rebuild  rejected    843 ms  the total of one order is no longer an index search: SCAN order_item
backfill passed      858 ms

5 candidates in 859 ms; 4 results alive next to the base hold 67.1 MiB of pages of their own
promoted backfill: the head totals 15086699382 cents, the base still answers $150866993.82
```

`default` is the one to look at. It is what `strict` becomes once SQLite
refuses it, and it converts every amount correctly. But the table used to
refuse an item without a price, and with that default it stores one at
zero cents.

Read it for what it shows and for what it costs. The candidates ran at the
same time, the script that failed left nothing behind, and the rejected
results could still be queried to see what went wrong. But a migration that
rewrites a table copies that table: four results hold 67.1 MiB of pages of
their own next to a 26.3 MiB database. That figure counts the pages the
results keep, not the memory the checks use while they compare rows. And
five candidates tried one after another need none of this: a transaction
that is rolled back does it, with the old rows read beforehand.

The tests of the example hold the checks to data they did not produce: the
winner must store the integer cents the prices were generated from, and
eight migrations that convert every price correctly and break something
else (a kept column, zeroed quantities, lost rows, an index that does not
help, a dropped foreign key, a dropped primary key, a dropped `NOT NULL`, a
fraction of a cent) must each be rejected. The checks are what this request
can break in this schema, not a general verifier of migrations: there are
no triggers, views, `CHECK` or `UNIQUE` constraints here, and none is
looked at.

`fixtures` is also a test file: `cargo test -p forklite --example fixtures`
runs eight tests in parallel from one preloaded database. Seven assert
exact balances on the same two accounts, and the eighth checks that
foreign keys are enforced in a copy; one of the seven holds eight copies
alive at the same moment to make sure they overlap. `cargo run` times the
pattern, each figure a median of five rounds: with 0.1.1, on the computer of
the benchmarks, a run on a private copy took 60 to 90 µs, against 35 to
50 ms to load the 50,000 rows again. Both figures moved that much from one
invocation to the next. Loading again is the dearest way to reset a
database, and a test that does not commit needs none of this: a transaction
that is rolled back is cheaper
([measured here](https://github.com/rzz0/forklite/blob/main/docs/benchmarks.md#resetting-state-between-tests)).

## How it works

The database is stored as a tree of 4 KiB pages instead of one block of
memory. A snapshot is a pointer to the root of such a tree. A fork starts
with the same root and copies only the pages it writes, plus the short path
of tree nodes that leads to them; everything else stays shared. Dropping a
snapshot frees the pages that no other snapshot uses.

SQLite itself is not modified. It reads and writes through a small virtual
file system that serves pages from the tree, so it sees an ordinary database
file.

Opening a SQLite connection costs far more than the fork does, because every
new connection reads and parses the schema. So `apply` and `read` take
connections from a pool and point them at the snapshot they are asked to
work on. Doing that safely is the subtle part of the library, and
[docs/correctness.md](https://github.com/rzz0/forklite/blob/main/docs/correctness.md) explains it.

## The model

- **`Db`** is a named pointer to the current snapshot, the *head*. Use it
  when several parts of a program need to agree on which version is current.
- **`Snapshot`** is an immutable version of the whole database. It is a
  value: clone it, send it to another thread, keep it in your search tree,
  drop it.
- **`Fork`** is a writable private copy with its own SQLite connection, for
  when you want to hold a connection across several steps.

| Call | What it does |
|---|---|
| `snapshot.apply(\|tx\| ..)` | Fork, run the closure in one transaction, commit. Returns the closure's result and the new snapshot. If the closure fails, nothing is kept. |
| `snapshot.read(\|conn\| ..)` | Run the closure on a private copy and throw away whatever it writes. |
| `snapshot.fork()` | Open a `Fork` with a dedicated connection. |
| `db.promote(&snapshot)` | Make a snapshot the head. Readers see the old head or the new one, never a mixture. |
| `db.compare_and_promote(&expected, &winner)` | Promote only if the head is still `expected`; otherwise get the head that won. |

There is no merge. Two branches that both matter have to be reconciled by
your program, usually by replaying one of them on top of the other.

## What each operation costs

A branch is cheap because of what it does not do. What each call does, and
what its cost follows:

| Operation | What happens | Its cost follows |
|---|---|---|
| `db.head()`, cloning a `Snapshot` | A pointer to the root of a page tree is copied | Nothing of the database: 17 ns for `db.head()` |
| `snapshot.read(..)`, `snapshot.apply(..)` | A pooled connection is pointed at the snapshot and the closure runs; `apply` runs it in a transaction and keeps the result as a new snapshot | The SQL of the closure, plus microseconds, whatever the size of the database: 2.3 µs to read one row at 1 GB. The pool helps while branches share a schema; with a virtual table in it (FTS5, R-tree), only on one snapshot and on to the child just made from it, and a call on a sibling costs what a fork does |
| `snapshot.fork()` | A SQLite connection is opened for the fork alone, and reads the schema | The size of the schema, as for any new SQLite connection: 105 µs to the first query with 20 tables, 812 µs with 200 |
| Writing | Each 4 KiB page written is copied once for the branch, with the short path of tree nodes above it | What is written: a snapshot one updated row away from its parent kept 19 KiB of its own, one ten rows away 131 KiB. A statement that rewrites a table copies the table |
| Running SQL | SQLite runs it, reading pages from the tree through the virtual file system | SQLite itself. The layer cost about 10% on point reads and was within noise on writes and scans |
| Dropping a snapshot | The pages no other snapshot holds are freed, one by one | The pages it alone held: up to about 0.4 µs each |
| Import and export | An import reads the whole image into memory. `export_bytes` builds it there, and `export_file` writes it in pieces and syncs the file | The size of the database, and for `export_file` the disk. Not timed |
| `Snapshot::diff` | Two snapshots that share every page are found equal without reading a row. Any other two are read in full on a connection opened for the call, and the whole answer is held in memory | The size of the tables of both snapshots, not what changed between them. Timed [from Python](https://github.com/rzz0/forklite/blob/main/docs/benchmarks.md#a-diff) alone. The deadline of a database is the time of the whole call, and no useful bound on it where SQL may create views, which SQLite compiles without being stopped. The size of the answer is bounded in the Python package, by `max_rows` and `max_bytes`, and not in the crate |

The figures are from the measurements of the next section and carry its
conditions.

## What was measured

**Every figure on this page was recorded on 2026-12-20 with the library as
of 0.1.1, the release before this one, and none was measured again with
0.2.0**, but for those of the [`game`](#examples) example, which are
of 0.2.0. That release purges the page cache of a reused connection in another
way (SQLite's `SQLITE_FCNTL_RESET_CACHE`), so the others are figures of 0.1.1
and not of 0.2.0; one table of [docs/benchmarks.md](https://github.com/rzz0/forklite/blob/main/docs/benchmarks.md)
compares the two ways on one workload.

One *step* below is: fork a snapshot, run 5 reads and 2 updates in a
transaction, keep the result as a new snapshot.

| | forklite 0.1.1 | Copying the database (`sqlite3_serialize`) |
|---|---|---|
| Read one row of any snapshot, 1 GB | 2.3 µs, on a pooled connection | 158 ms: copy the database, then query it |
| One step, 100 MB | 25 µs | 13 ms for the copy and one query |
| Tree search, 100 MB | 24,300 steps/s with 1,000 snapshots alive, in 193 MiB | 49 steps/s with 40 alive, in 4.04 GiB; 1,000 alive would need about 100 GiB |
| Tree search, 1 GB, 10,000 snapshots alive | 19,500 steps/s in 1.55 GiB | does not fit |
| Same search on six threads, 100 MB | 109,000 steps/s | |
| Memory per snapshot that changed 10 rows | 131 KiB | the whole database |

The copy column could not keep as many snapshots alive as forklite, so its
search rows were measured with fewer, as stated in each cell. Memory is what
the Rust and SQLite allocators report, not the resident size of the process.

One computer: AMD Ryzen 5 5600X, Windows 11, median of three runs, with
other applications open throughout; on Linux, in a container on the same
computer, the forklite column is 3 to 26% faster. A time measured on one
computer says little about another, and none of these figures is checked
by a machine. What the repository has a check for is four shapes, as ratios
within one run and with loose thresholds: for one, that a fork to its first
query at 100 MB costs at most half again what it costs at 10 MB.
[docs/benchmarks.md](https://github.com/rzz0/forklite/blob/main/docs/benchmarks.md) has every number, where the time
of a step goes, what was not measured, and how to reproduce it.

## When to use it

- **You need many versions alive at the same time.** Breadth-first, beam and
  Monte Carlo tree search all keep a frontier of states and come back to
  them.
- **The database is large compared with what one step changes.** A step
  cost 25 µs at 100 MB and 32 µs at 1 GB, and a snapshot takes memory only
  for the pages it changed.
- **Steps are short.** A step that does microseconds to a few milliseconds
  of work outside the database is where a 25 µs fork matters.
- **Several threads explore from the same state.** Snapshots are shared
  between threads without copying.
- **Tests commit, use several connections, or run in parallel** from one
  preloaded state.

## When not to use it

Stock SQLite, or something simpler, is enough when:

- **The state fits in simple data structures and its rules are easy to
  write in code.** Load what the decision needs and solve it in memory: a
  step there runs no SQL, and an exact method, such as dynamic programming,
  may make the search unnecessary.
- **Each step calls an LLM or a network service, and you keep few
  versions.** Against seconds per step, microseconds do not show: already at
  10 ms per step the connection pool is worth about 1%. What remains is the
  memory saved by sharing pages, which needs many versions of a large
  database to matter.
- **You only need a clean database for each test.** `BEGIN` and `ROLLBACK`
  on one connection are 7 to 17% cheaper than a pooled call whose changes are
  thrown away. A `Fork` for each test opens a connection each time, and cost
  7 to 17 times the rollback.
- **Most steps change the schema.** The connection pool only helps while
  branches share a schema; with 5% of the steps running `CREATE` or `DROP`,
  most of the speed is gone.
- **Your search is depth-first on one thread.** `SAVEPOINT` and
  `ROLLBACK TO` already do that at comparable speed.
- **Memory matters more than time, and one thread is enough.** Keeping the
  decisions that lead to each state and replaying them on one connection
  holds a single copy of the database however many states are alive. On
  the beam and MCTS searches measured it was 4 to 8 times slower than
  forklite, and it used less memory whenever 1,000 or more states were
  alive.
- **You need the data to survive a crash**, or you need to merge branches.
- **Your database is a few megabytes and you keep a handful of versions.**
  Copying it with `sqlite3_serialize` is simple and fast enough.

## Rules for closures

`apply` and `read` run your closure on a pooled connection that other
snapshots used before and will use after. Four things follow:

- Do not change connection settings inside a closure (pragmas, registered
  functions). Put that in `Options::on_connect`, which runs once per
  connection:

  ```rust
  use std::sync::Arc;
  use forklite::{Db, Error, Options};

  fn open() -> Result<Db, Error> {
      Db::new(Options {
          on_connect: Some(Arc::new(|conn| conn.execute_batch("PRAGMA recursive_triggers=ON"))),
          ..Options::default()
      })
  }
  ```

  Foreign keys need no such line. The bundled SQLite enforces them from the
  start, where most builds wait for `PRAGMA foreign_keys=ON`. To match an
  application that has them off, run `PRAGMA foreign_keys=OFF` on a fork, or
  here for every connection. Rows of an imported file that break a key stay,
  and `PRAGMA foreign_key_check` lists them.

- `changes()` and `total_changes()` are not reset: they may still count
  statements of the previous user.
- Temporary tables and attached databases work, but a connection that has
  them is closed instead of reused. What can be attached is under
  [Limits](#limits).
- Do not use an interrupt handle (`get_interrupt_handle`) once the closure has
  returned: it stops whichever call has the connection then.

`Snapshot::fork` gives you a connection of your own with none of these rules.

## What a branch isolates, and what it does not

Three things that are easy to take for one another.

**Branches are isolated from each other as databases.** What one branch
writes to its database, no other branch reads, whatever the SQL. That is what
the tests check, against independent copies made with stock SQLite. It is
tested and not proved ([Limits](#limits)). What two branches both `ATTACH` is
in neither of them and is shared: a file, or an in-memory database that SQLite
opens by name, as `file:x?mode=memory&cache=shared`.

**The crate does not restrict what SQL may do, unless it is asked to.** By
default 0.2.0 installs no authorizer. SQL that runs in a closure or on a
fork has the rights of the process: with a URI that names the file system
of the operating system ([Limits](#limits)) it can `ATTACH` any file the
process can reach and write files with `VACUUM INTO`. That a plain path is
refused protects nothing. There is a policy, which is off by default.
Without it, and on a fork in any case, do not run SQL from an untrusted
source, such as text produced by a model, without checking it first. What the
policy does not stop is said below.

**The crate has that policy and two limits, off unless asked for.** Each is
an option of the database. In 0.2.0 they are hidden from the documentation and
not part of the stable API; from the next release on they are:

| Option | What it holds | Where it stops |
|---|---|---|
| `Options::policy` | The text of SQL statements on pooled connections (`apply`, `read`, `begin`), through SQLite's authorizer and a table that denies by default. Three presets, each adding to the one before: reading; inserting, updating and deleting rows; creating, altering and dropping tables, indexes, views and triggers. None allows `ATTACH`, `VACUUM`, making or dropping a virtual table, a temporary object, a pragma that sets anything, `load_extension`, or a `COMMIT` or `ROLLBACK` of its own | The default asks nothing. Under a preset a value, and a row that is written, has at most 64 MiB. It answers for the statements. A schema that was written without it, such as one that was imported, keeps what it has, but for two things that are refused when a statement uses them: a table declared with `dbstat`, and a `CHECK`, a generated column or an index that calls one of eight functions of SQLite's that the policy refuses |
| `Options::deadline` | The time the SQL of one call has. A statement that is running when it is up is stopped | It is cooperative: SQLite asks the time every thousand steps of a statement, so it stops a statement that runs long. It does not bound a call made of many short ones, nor one step that is long in itself, such as a sort or `replace` on a long text |
| `Options::quota_pages` | The pages the library keeps for one call beyond those of its snapshot | Not the memory of the process: SQLite's page cache and what it sorts in memory are not counted |

What none of them is:

- A `Fork` carries no policy, no deadline and no quota. Its connection is
  its own.
- They are about SQL text. Rust code that holds a connection can do with
  it what `rusqlite` lets it.
- They are not a boundary around SQLite itself. A fault in SQLite is not
  something they stop, so they are not enough for SQL from a source that
  means harm. That needs a boundary of the operating system around the
  process.

[docs/architecture.md](https://github.com/rzz0/forklite/blob/main/docs/architecture.md#policy) has each of the three
in full.

## Limits

- One writer per fork; a fork is not shared between threads.
- Maximum database size 512 GiB.
- Import and export bypass SQLite's locking and recovery: see
  [Files](#files-import-and-export).
- `ATTACH` and `VACUUM INTO` open their file with the VFS of the fork, which
  holds no file of the disk, so a plain path fails with "unable to open
  database". `ATTACH ':memory:'` and `ATTACH ''` work as usual. A file of
  the disk is reached by a URI that names the VFS of the operating system,
  `unix` or `win32`:

  ```sql
  ATTACH 'file:///data/other.db?vfs=unix' AS other;
  VACUUM INTO 'file:///data/copy.db?vfs=unix';
  ```

- A fork isolates data, not the machine: see
  [What a branch isolates](#what-a-branch-isolates-and-what-it-does-not).
- Connection reuse is checked against independent copies by a test suite,
  not proved. Two known gaps: setting `PRAGMA schema_version` by hand inside
  a closure can make two different schemas look alike to the pool, and after
  a repeated `ANALYZE` a reused connection may keep older statistics (query
  plans differ, results do not).
- Connection reuse was tested with the SQLite that `rusqlite` bundles, and
  part of what it relies on is how SQLite behaves, not what it documents.
  So creating a database on any SQLite but the tested one (3.55), such as a
  system library linked in place of the bundled one, fails with
  `Error::UnsupportedSqlite`: keep the bundled SQLite.

## Python (alpha)

`forklite` on PyPI is a Python package, a binding to this crate with SQLite
compiled in. 0.2.0 is its first release and is alpha: its names may still
change in any 0.x version, and the last three modules below are provisional.

```sh
pip install forklite
```

There are wheels for CPython 3.11 or newer, but not for its free-threaded
build, on Linux (x86-64 and arm64, with glibc 2.28 or newer), Windows (x86-64)
and macOS (arm64). Its own page, named below, says what it needs elsewhere.

| Module | What it is for |
|---|---|
| `forklite` | Snapshots, transactions and forks, as the crate has them, with the policy (on by default there, and never on a fork), the deadline, the page quota and the comparison of two snapshots. It adds a bound on the rows and bytes one statement returns, and a call that gives the first rows of a longer result |
| [`forklite.env`](https://github.com/rzz0/forklite/blob/main/python/README.md#episodes-forkliteenv) | Evaluating a program that writes SQL: one base, and an *episode* for each attempt, a line of snapshots that no other episode sees. An episode goes back, branches, and can keep a record of what it did, as data or as the text of a drawing |
| [`forklite.testing`](https://github.com/rzz0/forklite/blob/main/python/README.md#checking-what-changed-forklitetesting) | Tests that say which rows they expect to have changed, and that no other did |
| [`forklite.pytest_plugin`](https://github.com/rzz0/forklite/blob/main/python/README.md#keeping-the-databases-of-the-tests-that-failed) | A fork of one base for each test, and the databases of the tests that failed, kept in files when asked for. It works with several processes, under pytest-xdist |
| [`forklite.catalog`](https://github.com/rzz0/forklite/blob/main/python/README.md#a-catalog-of-images-forklitecatalog) | Snapshots saved in a directory under a name, to be loaded again |
| [`forklite.stdlib`](https://github.com/rzz0/forklite/blob/main/python/README.md#pythons-own-sqlite3-on-a-branch-forklitestdlib) | A connection of Python's own `sqlite3` on a branch, for code that takes one, such as SQLAlchemy. One connection to a branch at a time |

An episode, from its base and back to it:

```python
from forklite.env import Environment

env = Environment.load("app.db")      # held to a policy, a deadline, a quota
episode = env.episode()               # starts at the base

episode.sql("DELETE FROM users WHERE id = ?", (2,))
changes = episode.diff()              # from the base to where the episode is
episode.reset()                       # back to the base
```

[python/README.md](https://github.com/rzz0/forklite/blob/main/python/README.md) is its documentation, with recipes for
states made from other states, for property tests with Hypothesis, for a
search over states and for code that opens its own `sqlite3` connection. It
also says what the package does not do yet. No figure on this page is of the
Python package.

## Related work

The idea is not new. The `vfs/mvcc` package of
[ncruces/go-sqlite3](https://github.com/ncruces/go-sqlite3) offers the same
kind of fork for Go, just as fast and in about the same memory per
snapshot. It
opens a connection for every fork, which is always safe and pays for loading
the schema each time. If you work in Go, look there first.

What forklite adds is a Rust API and a connection pool that stays correct
when branches change the schema. Where it is faster with connections reused
on both sides, the difference comes from native SQLite against SQLite
translated to Go, not from the storage design. Other projects branch SQLite
on disk, with merge, or over object storage; none of them was measured here.

## Documentation

- [forklite.org](https://forklite.org): the documentation of the library and of
  the Python package as a site, with a search.
- [docs/architecture.md](https://github.com/rzz0/forklite/blob/main/docs/architecture.md): page tree, virtual file
  system, connection pool, policy, tests.
- [docs/benchmarks.md](https://github.com/rzz0/forklite/blob/main/docs/benchmarks.md): what it costs and why, on
  Windows and Linux, the comparison with the Go implementation, how to
  reproduce.
- [docs/correctness.md](https://github.com/rzz0/forklite/blob/main/docs/correctness.md): what a reused connection
  carries between snapshots, programs that fail without the schema check,
  the limits.
- [CHANGELOG.md](https://github.com/rzz0/forklite/blob/main/CHANGELOG.md): what each release changed.
- [python/README.md](https://github.com/rzz0/forklite/blob/main/python/README.md): the Python package.
- [CONTRIBUTING.md](https://github.com/rzz0/forklite/blob/main/CONTRIBUTING.md): building and testing.

## License

MIT or Apache-2.0, at your option.
