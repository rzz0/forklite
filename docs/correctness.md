# Correctness of connection reuse across divergent snapshots

Pooled connections are pointed at one snapshot after another. This page says
what a connection carries across such a move, what has to be done about each
piece, and why the library keys its pool on a schema id. It is the reference
for anyone who changes that code.

Everything here was run with SQLite 3.55.0, on Windows and on Linux, with the
same outcome in every cell of the test matrix. The Go implementation tested
alongside is `ncruces/go-sqlite3` v0.39.0.

The library default was variant F up to 0.1.1 and is variant E since: the
cache is purged with the documented file control and no longer with the forged
read. The two variants pass and fail the same cells, and since that change
the test suite holds every cell of the matrix to its record on each run.

## Summary

1. **A page-cache reset is necessary and is not sufficient.** Without it a reused
   connection serves another branch's rows. With it, and with nothing else, 13 of
   16 scenario groups fail as soon as sibling branches change the schema.
2. **The two cache resets are equivalent.** The forged change-counter read and the
   official `SQLITE_FCNTL_RESET_CACHE` pass and fail exactly the same cells.
3. **The failures are not only errors.** The minimal programs below produce a read
   answered from another table, a row committed into another table with
   `PRAGMA integrity_check` still reporting `ok`, and an index left out of step
   with its table. All three reproduce on the Go peer with the 11-line reuse
   patch used in the [peer comparison](benchmarks.md#comparison-with-vfsmvcc-of-ncrucesgo-sqlite3). That patch is correct only for workloads that
   never change the schema.
4. **SQLite's own schema cookie cannot be made to do the job by making it unique
   per branch.** That variant still differs from an independent copy in 5 of 16
   groups. No wrong data was observed in it: four groups return a compile-time
   error taken from a stale schema, which stock SQLite also does between two
   connections to one file, and one returns `SQLITE_CORRUPT` for a healthy
   database, which stock SQLite cannot do in a single history. SQLite checks a
   *statement's* cookie when the statement runs; it does not check the
   *connection's* parsed schema when a statement is compiled.
5. **Some explicit schema identity is therefore required to keep a parsed schema
   across a re-point. The lineage id is one of four encodings that pass.** The
   others: a unique cookie plus an explicit reload on mismatch, a hash of the
   schema table, and the lineage id plus reload on mismatch. Always reloading
   also passes, and costs as much as a new connection ([benchmarks.md](benchmarks.md#where-the-time-of-one-step-goes)), so it gives
   up the reason to pool.
6. **Limits found, all shared by every variant that keeps the schema:** rewinding
   the cookie with `PRAGMA schema_version = N`; statistics from a repeated
   `ANALYZE`, which change the query plan and not the result; connection settings
   changed inside a closure. The first is documented by SQLite as able to
   corrupt a database; the third is forbidden by this library's API contract.

## What stays on a connection when its storage is swapped

Read in `sqlite3.c` 3.55.0 (line numbers are of the amalgamation bundled with
`libsqlite3-sys` 0.41.0) and confirmed by the tests where a test is named.

| State | Where it lives | What validates it in stock SQLite | What a re-point must do | Test |
|---|---|---|---|---|
| Cached pages | pager page cache | 16 bytes at file offset 24 (change counter, size in pages, free-list head and count) compared with the copy kept from the last read; a difference calls `pager_reset` | purge unconditionally: siblings that each committed once have equal bytes there | 00 |
| File size, free list, page size, auto-vacuum mode | pager and shared b-tree | re-read from page 1 after a cache reset | nothing more than the purge | 11 |
| Parsed schema: tables, columns, indexes with their **root pages**, views, triggers, foreign keys | `Schema` object of the connection | the schema cookie (offset 40) held in memory, compared **inside a statement's `OP_Transaction`**, line 102293, and otherwise only by `schemaIsValid` after certain compile errors (below) | must not be used for a snapshot with another schema | 01 to 15 |
| Statistics (`sqlite_stat1`, `sqlite_stat4`) | inside the parsed schema | nothing: a repeated `ANALYZE` does not change the cookie | accepted limit (plan only) | X18 |
| Prepared statements, with root pages compiled in | `Vdbe` objects, here in rusqlite's statement cache | the statement's own cookie and schema generation, line 102293; on mismatch SQLite compiles it again | nothing, given the invariant below | 07-08 |
| What a virtual table keeps: FTS5 its configuration, the list of its segments and its totals, FTS4 the `automerge` setting, a module of the application anything | the `sqlite3_vtab` object of the module | FTS5: a counter in the file for the configuration, `PRAGMA data_version` for the segments, and `PRAGMA integrity_check` asks neither; FTS4: nothing | must not be used for a snapshot the connection did not make or serve last | `tests/pool.rs` |
| Open transaction, locks | pager | none | refuse reuse unless autocommit and unlocked | 16 |
| `last_insert_rowid` | connection | none | reset to 0 | 16 |
| Temporary tables, attached databases | connection | none | refuse reuse | 16 |
| Pragmas, registered functions, collations, limits, hooks | connection | none | forbidden by the API contract; not detected. Under a policy the SQL of a call cannot set a pragma (`tests/sandbox.rs`); the Rust of a closure still can | X19 |
| `changes()`, `total_changes()` | connection | none | not reset, not tested | none |

Two details decide everything that follows.

**The cookie is checked per statement, at run time.** `OP_Transaction` compares
the cookie in the file with the cookie the statement was compiled under
(`iMeta!=pOp->p3`) and the schema generation. Only inside that branch does it
compare the file's cookie with the connection's in-memory schema, and reset the
schema if they differ. Compilation (`sqlite3_prepare`) uses the in-memory schema
as it is. It re-validates against the file only when compilation fails with one
of the errors that set `pParse->checkSchema`. There are eight sites in this
version: a table or view not found (line 129925), a column not found (113295,
164580), an index not found (134235, 158600), a trigger not found (163144),
`table ... has no column named` (143503), and the error exit of `CREATE TABLE`
(130946), which is not a not-found error. An error such as
`table n has 3 columns but 2 values were supplied` or `index i already exists`
sets nothing.

**`SQLITE_FCNTL_RESET_CACHE` touches the pager only.** `sqlite3_file_control`
calls `sqlite3BtreeClearCache`, which calls `sqlite3PagerClearCache`, which calls
`pager_reset` (lines 196880, 85797 and 67887; the test that no transaction is
open is at 85799, the test that the database is not temporary at 67889). The header
documents it as purging "the in-memory page cache". It neither resets the schema
nor expires statements. The official API that swaps a database's content,
`sqlite3_deserialize`, does both (from an earlier reading of the source, not
checked again against this version).

## Method

`forklite/tests/schema_reuse.rs`. Every snapshot has a twin: a stock SQLite
database with a connection of its own, made by copying the parent's twin with the
backup API. Each statement runs on both. A scenario fails at the first difference
in:

- a statement's rows, or its error text;
- the schema table, **root pages included**;
- the content of every table and view;
- `PRAGMA integrity_check`.

Each item is compared in full; no aggregate checksum is used. After
each scenario's script, `churn` revisits every node four times in a scrambled
order, so that the pooled connections keep moving between branches, and verifies
every node again.

The suite has 16 scenario groups (numbered 00 to 16; 07 and 08 are one group)
and four probes of the contract's edges (X17 to X20).
Random walk: 6 seeds, 120 steps each, over a growing tree with eight kinds of
schema change. Concurrency: 6 threads, 25 steps each, sharing one pool.

Variants are selected per database through a hidden `Experiment` option,
which exists only when the crate is built with the cargo feature
`internal-test-variants` (the tests and benchmarks turn it on; applications
get the default and nothing else). The
library's default did not change: `default_mode_passes_every_scenario` runs the
16 groups with pools of 0, 1 and 16 as part of the normal test suite. So does
`variant_matrix_matches_the_record`, which runs all 21 variants and compares
every cell with the table below, the failing cells included; the ignored test
`variant_matrix` prints the same runs.

Raw output is in `bench/results/correctness/` (and
`bench/results/linux/correctness/`); the full table of 21 variants by 16
groups and four probes is `bench/results/tables/correctness_matrix.md`.

Three things are deliberately left out of the comparison with the twin:

- A statement's column count is read after its first step. SQLite may compile
  a cached statement again on that step, which is documented
  `sqlite3_prepare_v2` behaviour.
- Error text is compared without the ` in <sql> at offset <n>` tail. SQLite
  omits the offset when the failing compilation was also the one that loaded
  the schema after an explicit reset.
- Schema cookies. The backup API that builds the twin changes them. For the
  same reason the reference copies of the page-size scenario (11) are files:
  SQLite cannot change the page size of an in-memory database with `VACUUM`.

## Results

| Variant | Cache reset | Schema handling | Scenario groups failed (of 16) |
|---|---|---|---|
| A | none needed | new connection for every use | 0 |
| B | **none** | lineage schema id | 1 (data-only siblings) |
| B' | **none** | none | 15 |
| C | `RESET_CACHE` | none (SQLite's cookie check only) | **13** |
| D | forged counter | none | **13** |
| E (library default) | `RESET_CACHE` | lineage schema id | 0 |
| F (the default up to 0.1.1) | forged counter | lineage schema id | 0 |
| G | `RESET_CACHE` | schema discarded on every re-point | 0 |
| J | `RESET_CACHE` | unique cookie per schema-changing snapshot, SQLite's check only | **5** |
| J' | forged counter | as J | **5** |
| K | `RESET_CACHE` | unique cookie, explicit reload when the connection parsed another | 0 |
| H | `RESET_CACHE` | hash of the schema table and file-format settings | 0 |
| L | `RESET_CACHE` | lineage schema id, reload on mismatch instead of a new connection | 0 |

Pools of 1 and of 16 give the same result for C, E, F, G, H, J, K and L. The Go
peer as shipped is variant A (it opens a connection per database); with the reuse
patch it is variant C.

The scenarios C and D pass are the three that do not rely on a parsed schema that
differs between siblings: data-only siblings (00), savepoints whose schema change
is fully undone (10) and residual state (16).

### Minimal counterexamples for variant C (and for the patched peer)

Pool of one connection, cache reset by `SQLITE_FCNTL_RESET_CACHE`, no schema
identity. Output of `minimal_counterexamples`:

```text
1 read: SELECT * FROM x on the branch that has only y        Ok([[Text("y-data"), Null]])
2 write: INSERT INTO x on the branch that has only y         Ok([])
2 a new connection then reads y                              Ok([[Text("y-data")], [Text("written")]])
2 integrity_check of the result                              Ok([[Text("ok")]])
3 write: INSERT INTO t on the branch whose index the connection does not know   Ok([])
3 a new connection: SELECT a FROM t WHERE b = 'two' (uses the index)            Ok([])
3 a new connection: SELECT a FROM t WHERE +b = 'two' (scans the table)          Ok([[Integer(2)]])
3 integrity_check of the result      Ok([["wrong # of entries in index t_b"], ["row 2 missing from index t_b"]])
```

Program 1 and 2, in words: from one parent, branch Y creates table `y`, branch X
creates table `x`. Both tables get the same root page number, and both branches
end with the same schema cookie. A connection that last parsed X's schema is
pointed at Y. `SELECT * FROM x` succeeds and returns `y`'s row. `INSERT INTO x`
succeeds and the row is committed into `y`; no error is raised anywhere, and the
integrity check passes because the b-tree is well formed. Program 3: a
connection that does not know a branch's index inserts into the indexed table,
and the index is not maintained.

The same programs on the Go peer (`peerbench schema-check`):

| Program step | New connection per step (as shipped) | Reuse patch (`Reset` + `RESET_CACHE`) | Reuse patch + `PRAGMA writable_schema=RESET` |
|---|---|---|---|
| 1 read | `no such table: x` | `[(y-data, NULL)]` | `no such table: x` |
| 2 write | `no such table: x` | accepted | `no such table: x` |
| 2 `y` read by a new connection | `[(y-data)]` | `[(y-data) (written)]` | `[(y-data)]` |
| 3 lookup through the index | `[(2)]` | `[]` | `[(2)]` |
| 3 integrity check | `ok` | `wrong # of entries in index t_b`, `row 2 missing from index t_b` | `ok` |

So the patched peer is safe in the [benchmark](benchmarks.md) only because
that workload never changes the schema.

### Why a unique cookie alone fails (variant J)

This is the first alternative to try: let every
schema-changing snapshot carry a cookie no other snapshot has, and let SQLite's
own check do the work. It removes every silent failure of variant C. Five groups
still differ from an independent copy, through two mechanisms of unequal weight.

1. *Compilation uses the stale schema* (groups 02, 03, 05, 15). The connection
   parsed branch B's three-column table `n`; pointed at branch A, where `n` has
   two columns, `INSERT INTO n VALUES (5, 6)` fails with
   `table n has 3 columns but 2 values were supplied`, and
   `CREATE UNIQUE INDEX i ON t(id, a)` fails with `index i already exists`.
   Neither error sets `checkSchema`, so SQLite never looks at the file's cookie.

   **Stock SQLite does the same** to a second connection after another
   connection changed the schema of a shared file:
   `bench/study/stock_two_connections.py` (output in
   `bench/results/correctness/stock_two_connections.txt`, run on the SQLite 3.50.4 that
   ships with Python) gets the same two errors, repeatedly, until some statement
   of the stale connection runs far enough to compare cookies. So this is a
   long-standing property of the engine and not a new defect. It is still a
   visible difference from what a branch is supposed to be: an application that
   forks a database does not expect one branch's `ALTER TABLE` to make a valid
   statement fail on a sibling.
2. *An old statement becomes valid again* (group 13). A connection compiles
   `CREATE TABLE m(a, b)` on a snapshot with cookie U, runs it, and its in-memory
   schema now contains `m`. Pointed back at the parent, whose cookie is still U,
   the cached statement's cookie matches the file, so it runs with no
   recompilation, creates `m` and then fails to add it to an in-memory schema
   that already has it. The transaction fails with `SQLITE_CORRUPT`,
   `database disk image is malformed` (minimal program 4 in
   `bench/results/correctness/minimal_counterexamples.txt`); it is rolled back, and
   `integrity_check` on both branches returns `ok`, but the application has been
   told the database is corrupt. In a single history the file's cookie never
   returns to an earlier value, so stock SQLite never meets this. The case needs
   a DDL statement kept in a statement cache and run again; an application that
   never caches DDL sees only mechanism 1.

Variant K repairs J by discarding the schema explicitly whenever the connection
last parsed another cookie. At that point the cookie is no longer doing the
validation: it is the place where an explicit identity is stored.

Severity, in one table:

| Variant | Wrong rows returned | Rows written to the wrong table, index out of step | Spurious errors | Error `SQLITE_CORRUPT` on a healthy database |
|---|---|---|---|---|
| C, D: cache purge only | yes | yes | yes | yes (groups 11 and 13: root pages from another branch) |
| J: unique cookie | not observed | not observed | yes (as stock SQLite between connections) | yes |
| E, F, G, H, K, L | no | no | no | no |

## Why the lineage id is sound, and on what it rests

A snapshot keeps its parent's id unless the transaction that produced it left
the schema cookie different from the cookie it started with; then it gets an id
no other snapshot has, of this database or of another in the process, whose
snapshots can be promoted here. When the schema has a virtual table it gets one
also if the transaction changed the file in any way, and every snapshot of a
fork gets one, changed or not. A pooled connection remembers the id whose schema
it parsed, takes the id of a child it made, and is pointed only at snapshots
that carry the id it has.

Assumptions, the last two only for a schema with a virtual table:

- (A1) Every committed transaction that changes the schema leaves the cookie
  different from its starting value.
- (A2) A connection that commits a schema change holds the new schema in memory
  afterwards (SQLite parses the new rows into it, or resets it).
- (A3) The page cache is purged on every re-point.
- (A4) A schema with a virtual table is seen to have one, and a call that
  changes the file leaves the change counter of its header different from that
  of the snapshot it began on.
- (A5) A module is right about a file that moves in one line of versions, by
  transactions of its own connection, committed or rolled back. That is how
  stock SQLite uses it. FTS4 has an exception, which changes no answer
  ([below](#what-was-not-done)).

Then, for a pooled connection with id S: (i) all snapshots with id S have the
same schema and the same cookie, because a child with a different schema has a
different cookie (A1) and so a different id, and with a virtual table they are
one file, because a child with any difference has a different id (A4); (ii) the
connection's in-memory schema is that schema (A2), and what the modules of its
virtual tables keep is about that file (A5), because the connection came to S by
opening on it or by making it, and a `read` that changed the file closed its
connection; (iii) every statement in its cache was compiled either under that
schema, or earlier in the connection's life under another one. A statement
records two things when it is compiled: the in-memory cookie (line 129686) and
the schema's generation counter (129687). `OP_Transaction` lets it run without
recompilation only if the first equals the file's cookie and the second equals
the connection's current generation (102293). A connection's id changes only
through its own commit. One that changed the schema raised the cookie, so
statements from before it fail the first test. One that changed only rows, which
gives a new id when there is a virtual table, left the schema, the cookie and
the generation as they were, so statements from before it run, and are right. A
schema change that was rolled back leaves the cookie where it was; the
generation counter, incremented whenever the in-memory schema is cleared
(135951), and SQLite's expiry of prepared statements on a schema change are what
stop a statement compiled inside that transaction from running afterwards.

This is an argument, not a proof, with three caveats. A2 is read from SQLite's behaviour and tested only indirectly, by every
scenario in which a connection commits a schema change and is then used on the
child and compared with the twin (groups 02 to 06, 12, 15); nothing compares an
incrementally updated in-memory schema with a fresh parse field by field. The
argument is about rows and errors, not about plans: under X18 a query with
`LIMIT` and no `ORDER BY` may return different rows on a reused connection,
which the suite does not test. And it assumes the contract on connection
settings (X19).

A transaction that fails is rolled back, the file's cookie returns to its
starting value and SQLite resets the in-memory schema if it had changed; the
library additionally refuses to reuse a connection whose cookie differs from the
one recorded at checkout, and with a virtual table one whose change counter
does. Scenarios 09 and 10 test the first, `tests/pool.rs` the second.

Where the assumptions break:

| Break | Effect | Classification | Test |
|---|---|---|---|
| `PRAGMA schema_version = N` sets the cookie back after a schema change in the same transaction (A1) | without a virtual table, the child keeps the parent's id; a connection that parsed the parent's schema is pointed at it | SQLite documents this pragma as able to cause "incorrect answers and/or database corruption" (in its pragma documentation); outside the contract | X17: fails in every variant that keeps a schema, including the content hash, which is only recomputed when the cookie changed |
| `PRAGMA writable_schema = ON` and direct edits of the schema table (A1, A4) | as above. A virtual table made by such an edit, with the cookie left as it was, is `no such table` on a pooled connection and there on a new one | documented as dangerous; outside the contract | no test in the repository; tried once with FTS5. With another cookie the siblings answered as they should |
| A module that `on_connect` registers and SQL uses by its name alone, without `CREATE VIRTUAL TABLE` (A4) | the schema does not show it, so siblings share an id, and what the module keeps of one is there for the other | outside the contract: `Options::on_connect` says that such a module must keep nothing of the database between statements | no test in the repository; a module written to try it gave a pooled `read` the value of a sibling. By their source, those of the bundled SQLite (`pragma_*`, `json_each`, `json_tree`, `dbstat`, `fts3tokenize`) keep nothing of the database |
| 2^32 transactions in one call (A4) | the change counter is back where it was, and the call counts as one that changed nothing | not reachable in practice | not tested |
| A module that is wrong after a rollback on its own connection (A5) | the connection serves the same snapshot again with what the module kept of the change | a defect of the module, which stock SQLite has too: FTS4 keeps the `automerge` that was rolled back, which changes how an index is laid out and no answer | not tested; seen on stock SQLite |
| 2^32 schema changes in one lineage (A1) | cookie repeats | not reachable in practice | not tested |
| Repeated `ANALYZE` | statistics differ between snapshots with one id; plans differ, results do not | same as two stock connections to one file, where the second keeps old statistics until it reloads | X18: plan differs in every variant that keeps a schema |
| Settings changed in a closure | they reach the next user of the connection | forbidden by the API documentation of `Snapshot::apply` and `Snapshot::read`; not detected | X19: fails in every pooled variant |
| `PRAGMA locking_mode = EXCLUSIVE` in a closure | in exclusive mode the pager keeps its lock and stops reading the change counter, which is the signal the forged cache reset relies on; that purge would be skipped and rows of another branch served. What the file control would leave stale in this mode was not examined, because the next column applies to both | detected: the library does not return to the pool a connection that still holds a file lock, so the connection is closed instead | X20: passes in every variant that resets the cache, the default included |

X19 is the weakest point of the design from a user's side: the library cannot
tell that the closure of a `read` ran `PRAGMA foreign_keys = OFF`, which the
next user of the connection then has. A complete solution would
have to snapshot and restore connection settings, or to run closures behind an
authorizer that rejects pragmas. The second exists for a database that asks
for it: under a policy ([architecture.md](architecture.md#policy)) no
statement sets a pragma, attaches a database or makes a temporary object.
That closes X19 for SQL the program did not write. It does not close it for
the program itself, whose closure holds the connection and can call
`rusqlite` to register a function or set a limit, and a database without a
policy is as before.

### What 0.1.0 and 0.1.1 did with FTS5

Both versions gave a child a new id only when its schema had changed, so A5 did
not hold. FTS5 keeps the settings of a table in the connection, and with them
the format of its index, and reads them again when a counter in the file is not
the one it knows. Siblings that changed the settings as often have the same
counter. The first delete under `secure-delete` raises the format from 4 to 5,
which counts as a change. So `secure-delete` need not differ between the
branches: it is enough that it was set before they parted, that one of them
deleted and that the other changed any setting. On the tags of both versions,
whose library is the same:

| The connection knew | and served | Effect |
|---|---|---|
| format 5 and `secure-delete` | a branch of format 4 | a delete writes format 5 into an index that is still marked 4. The index is damaged: `integrity_check` says so, and a walk by descending rowid goes wrong as in the next row |
| format 4 | a branch of format 5 | a walk by descending rowid goes by the doclist index, which FTS5 does not use in format 5. It gives a row 0, misses rows when terms are combined or under a `LIMIT`, or fails. Other orders are not affected. `integrity_check` on that connection reports damage in a sound index |
| no `secure-delete` | a branch that set it | a delete marks the row and leaves the word, in the old entry and in the mark. The settings in the file still say `secure-delete`, the index is sound, and no search finds the row |
| the `rank` of a sibling | a branch with another | a search is sorted by the wrong one |

`DELETE`, `UPDATE`, `INSERT OR REPLACE` and the `'delete'` command damage an
index in this way; `INSERT`, `'merge'` and `'optimize'` did not. FTS5 also keeps
the list of the segments, which `integrity_check` does not check against the
file: it could report damage with no setting changed at all.

The remedies were tried on random trees made with 0.1.1. `'rebuild'` repaired
each of 1,966 damaged indexes and took the word out of each of 5,527.
`'optimize'`, which a contentless table allows too, took the word out of each of
8,292, but left 434 of 2,975 damaged indexes as they were. After either, bytes
of the word could still be in the free space of an exported file. They are not
of this defect: a connection of its own leaves them as well, unless
`PRAGMA secure_delete` is on. Setting that before the `'rebuild'` is too late,
because pages that were freed earlier are not written again: the bytes were
still in the file in each of 1,346 trees.

`VACUUM` took the bytes out in every case, but it is not harmless. It may give
new rowids to a table without an `INTEGER PRIMARY KEY`, and an FTS5 table with
external content goes by them. With gaps in the rowids, `'rebuild'` and then
`VACUUM` left 462 of 466 such tables with wrong rows. `PRAGMA integrity_check`
said `ok` of each; the `'integrity-check'` command finds it when it is given the
rank 1. A second `'rebuild'` put all of them right. It cannot do that for a
contentless table, or for an ordinary one that holds the rowids of another
table, and there no check tells. So the changelog says who must not run
`VACUUM`. `VACUUM` alone left the word in the index. The advice as it stands
there was followed on 4,319 random trees and 48 made by hand, with both
versions: each word found its own row and no other, the index was sound and
without the deleted word, and where the advice allows the `VACUUM`, the word was
gone from the file as well.

`PRAGMA integrity_check` looks into FTS5 since SQLite 3.44.0, by its release
notes. Of the same damaged files 3.38.2 says `ok`, and 3.49.1 and 3.53.4 report
them; the `'integrity-check'` command fails on them in all three.

## Is there a simpler solution with the same guarantees?

| Alternative | Passes the 16 groups | Guarantees against the lineage id | Cost | Verdict |
|---|---|---|---|---|
| New connection per use (A) | yes | stronger: no residual state at all | the whole schema load every time | the baseline that reuse exists to avoid |
| Always reload (G) | yes | stronger: also immune to X17 and X18 | a schema load every time; measured at 0.81 to 1.06 of a new connection's cost ([benchmarks.md](benchmarks.md#where-the-time-of-one-step-goes)) | simple and correct, and removes the benefit |
| `RESET_CACHE` only (C) | **no** | none once schemas diverge | none | not an alternative |
| Unique cookie (J) | **no** | no wrong data observed; spurious errors, one of them `SQLITE_CORRUPT` | none | acceptable only to an application that already tolerates stock SQLite's stale-schema errors and never returns a connection to an older schema |
| Unique cookie + explicit reload (K) | yes | equal for the schema; none for what a virtual table keeps | rewrites a header field the user can see (`PRAGMA schema_version`); 32-bit space; one extra reload after each schema-changing commit, because the connection's own cookie no longer matches the snapshot's | equivalent, with visible side effects |
| Schema content hash (H) | yes | equal for the schema, and branches that reach the same one independently share connections; none for what a virtual table keeps | one pass over the schema table per schema-changing commit | a more precise identity; cost in [benchmarks.md](benchmarks.md#when-the-schema-changes) |
| Lineage id + reload on mismatch (L) | yes | equal | none beyond the lineage id | a refinement of the pool policy, not of the identity |

So some explicit schema identity is needed if the parsed schema is to be kept
and a branch is to behave as an independent copy: neither of SQLite's built-in
validators is unique once history branches, because the change counter and
the cookie both repeat across siblings. The encoding is a free choice among
the four that pass; the library uses the lineage id because it costs nothing
per commit.

That is about the schema. What a virtual table keeps is another question, and an
identity of the schema does not answer it: siblings with one schema share the
hash (H) and the cookie (K). Under both, the tests of `tests/pool.rs` on virtual
tables fail with wrong ranks, wrong rows and damaged indexes. The lineage id (E,
L) is enough because the library gives a new one to every version of such a
database. A commit still costs nothing, but for one look at the schema by each
connection, and a call on a sibling opens a connection
([architecture.md](architecture.md#connection-reuse)). Discarding the schema on
every reuse (G) also discards what the modules keep of the tables in it: the
answers in those tests are right, and the ones that fail count connections or
set a limit that the reload itself meets.

## What was not done

- **The suite is small and hand-written.** Six random walks of 120 steps over
  eight kinds of schema change, 150 concurrent steps, no exploration of thread
  schedules, no grammar-generated DDL (generated columns, partial and expression
  indexes, `WITHOUT ROWID`), no fine-grained fault injection: the variants are
  coarse mutants, each removing a whole mechanism.
- **The oracle has blind spots.** Not compared with the twin: cookies (the
  backup that builds the twin changes them), query plans, error offsets,
  `changes()`, connection settings, page images.
- **Verification runs on the pooled connection.** Any statement that reaches
  `OP_Transaction` makes a stale connection reload its schema, so a verification
  query can repair the state that the next statement would have exposed. For
  the unsafe variants the failure counts are therefore lower bounds. For the
  variants that pass, the effect cannot hide a wrong row in a verified table,
  because the verification itself reads every table through that connection,
  but it can hide an error that a different statement order would have produced.
- The Go peer was tested with the three minimal programs, not with the 16 groups.
- No other project that re-points connections was tested. Nothing in this
  document says whether any of them is affected.
- Virtual tables are not part of the matrix. `tests/pool.rs` holds the rule
  above for FTS5 with single programs, and for FTS5, FTS4 and R-tree with a
  short random walk over siblings.
- A change that was rolled back is SQLite's to undo in the memory of a module,
  and the connection then serves the same snapshot again. FTS5 undoes it.
  FTS4 keeps the value of an `automerge` that was rolled back, on a connection
  of stock SQLite too, so the next call may merge segments that a new
  connection would not. The answers are the same.
- `ATTACH`, shared-cache mode, WAL mode and `sqlite3_deserialize`
  were not part of the matrix. The library refuses to pool a connection with an
  attached database and does not use WAL.
- On macOS the matrix is compared with its record by the workflow `weekly`
  alone; the raw output in `bench/results/` is from Windows and Linux.
- `changes()` and `total_changes()` are not reset on reuse and were not tested.
