# Architecture

forklite is unmodified SQLite reading and writing its database file through a
virtual file system (VFS) whose "file" is a copy-on-write tree of pages held
in memory.

```mermaid
flowchart TD
    Db["Db<br/>pointer to the head"] -->|"head()"| Snap["Snapshot<br/>immutable root"]
    Snap -->|"fork() / apply() / read()"| Fork["Fork<br/>private root + SQLite connection"]
    Fork -.->|"snapshot()"| Snap
    Snap -.->|"promote()"| Db
    Fork -->|SQL| Pager["SQLite pager"]
    Pager -->|"xRead / xWrite / xFileSize / xTruncate"| Vfs["VFS (forklite)"]
    Vfs --> PT["Page table of the fork"]
    PT --> N["Node, 32 slots"] --> L["Leaf, 32 slots"] --> P["Page, 4 KiB"]
```

## Page table

`forklite/src/page_table.rs`. A radix tree with 32 slots per node, keyed by
page number, with 4 KiB pages at the leaves. Every node and page is behind a
reference-counted pointer. The module is internal: it is public only for the
tests of this repository and the Python binding, hidden from the documentation
and not part of the stable API.

- Cloning a table clones one pointer. That is the fork and the snapshot.
- Reading a page follows one pointer per level.
- Writing a page copies the page and the nodes on the path to it, but only
  those still shared with another table (`Arc::make_mut`). Everything else
  stays shared.
- Dropping a table frees what only it owned.
- A version can be marked (`PageTable::mark`). Two marks are equal exactly
  where `PageTable::ptr_eq` is true of the tables they were made of, and that
  stays so when those are gone. A mark is a weak reference to the root and the
  size. It keeps no page and no node, only the memory the root was in, 272
  bytes on a 64-bit system, so that no later root has that address. The one
  holder of a root that was marked cannot write to it where it is:
  `Arc::make_mut` moves that node first, once for each version that was marked.
- Two tables can be asked which pages they do not share
  (`PageTable::changed_pages`). The walk compares pointers and does not look
  into a subtree both tables hold, so it costs what was written since the
  two were one, not the size of the file. Every page whose bytes differ is
  listed, and a listed page may hold the same bytes in both: a write copies
  a shared page whatever it writes. Only under a page quota does a write of
  the bytes that are there leave the page shared. Whether any page is not
  shared is the same walk, ended at the first one, and how many pages of one
  table the other does not share is the same walk, counted up to the end of
  the first. A page is 4 KiB here, whatever page size the database has, and
  the lengths of the two files are not compared.
- The height grows with the file: three levels cover 128 MiB, four cover
  4 GiB. The maximum is 2^27 pages, 512 GiB.

It is safe Rust with no dependency on SQLite, checked by a property test
against a plain vector and by Miri. The choice of 32 slots is measured in
[benchmarks.md](benchmarks.md).

## Virtual file system

`forklite/src/ffi/vfs.rs`. A `sqlite3_vfs` written by hand over
`libsqlite3-sys`, registered under a name that starts with `forklite-`. Each
fork has one file, named after its id, backed by its page table. SQLite gives
a new database pages of 4096 bytes, its default and the size of a page of the
tree. An imported file, or `PRAGMA page_size` and a `VACUUM` on a fork, can
bring another size: the tree keeps the bytes in pages of 4 KiB all the same.
Locks are tracked in memory. There is no journal file and no WAL:
connections run with `journal_mode=MEMORY`, `synchronous=OFF` and
`temp_store=MEMORY`. A fork may set another journal mode, and what that can do
to its snapshots is under "Db, Snapshot, Fork" below.

The rest of the name is the version and the address of a static of the crate,
which no other copy of the crate in the process has. A program can hold two,
through dependencies that ask for different versions. When both link one
SQLite they share its list of VFSes, where a name finds the VFS registered
under it last, but not their files. Version 0.1 is registered as `forklite`,
and under one name the copy that was used first looked for its files among
those of the other. The name is made once in a process and may differ in the
next, so it is not one to open a file with.

The Python package gives the same VFS to a second SQLite, the one under the
module `sqlite3` of Python (`ffi/host.rs`, behind the feature `host-sqlite`).
That SQLite loads the extension module as an extension of its own, and the
entry point registers a copy of the struct there, under the name with `-host`
at its end. The callbacks work on the tree and on what they are given, and
the few that need a platform ask the default VFS of the SQLite that calls. A
`HostFork` (`db/host.rs`) has the file of a connection the library never
sees: it freezes what the file holds when the lock says that no transaction
is writing, with a schema id of its own, and the pool is not involved. Such a
file has one connection at a time, as a fork has: locks are tracked for one,
and nothing would tell a second that its page cache is old.

A pooled connection of a database with a page quota is the exception on two
counts: it is opened on a VFS of its own, a copy of this one registered
under another name, and with `temp_store=FILE`. "A page quota" below says
why.

## Db, Snapshot, Fork

`forklite/src/db.rs`.

- **`Snapshot`**: an immutable root. No connection, no page cache. `Send`
  and `Sync`.
- **`Fork`**: a private root and one connection. `Send`, not `Sync`.
  `fork.snapshot()` freezes its committed state; it fails while a write
  transaction is open.
- **`Db`**: the head snapshot behind a mutex, the registry of open forks and
  the counters of live pages and nodes. `promote` swaps the head;
  `compare_and_promote` swaps it only if it is still the expected snapshot.
  Existing snapshots and forks keep their own roots, so no connection ever
  sees a root change underneath it.

A state is frozen in one function, `sound` in `db.rs`, for a fork, for `apply`,
for a transaction from `begin` and for a `HostFork`. It reads the first bytes of the file and
fails with `Error::InvalidImage` where they show that SQLite could not open the
snapshot: there are bytes and no header, the header says WAL mode, or it counts
more pages than the file has. An import refuses the same three. Every other call
that gives a snapshot gives one that was there already. What is known to leave a
file so, each held by a test in `smoke.rs`:

| What was done | What is in the file | What the connection is good for then |
|---|---|---|
| `journal_mode=OFF`, and in a database nothing was written to a transaction is rolled back after some of its pages went from the cache to the file | Those pages. The first one, which has the header, was not among them, so its place is zeros | Nothing: every statement fails with `SQLITE_NOTADB`, a change of the journal mode too |
| `locking_mode=EXCLUSIVE`, then `journal_mode=WAL`. SQLite takes the mode because an exclusive lock needs no shared memory, and finds at the next statement that it can open no log | The whole database, with WAL mode in the header | `journal_mode=MEMORY` or `OFF` takes it back with its rows. `DELETE`, `TRUNCATE` and `PERSIST` fail with `SQLITE_CANTOPEN`, because they want a file for the journal of that very change |
| The backup API into a fork, from a source in WAL mode | The same | No change of the journal mode helps: the connection is not in WAL mode as far as it knows, and cannot read the header that says so |
| `journal_mode=OFF`, and a commit is refused part way, which a page quota does in a call of `apply` or a transaction from `begin` | The first page, whose header counts every page of the transaction, and only some of the others | Nothing. The call is over, and what it wrote is lost. The snapshot it began from is as it was |
| An image whose header counts too many pages, with a count SQLite does not go by because it was not written with the last change. `SAVEPOINT` begins a transaction, its first write is taken back with `ROLLBACK TO`, and `RELEASE` commits | The whole database. The write had put the count right, the rollback put the wrong one back, and the commit marked it as written with the last change. Stock SQLite does that to a file on a disk, and then says that it is malformed | `VACUUM` takes it back with its rows: it goes by the length of the file. Other statements that read or write fail with `SQLITE_CORRUPT`. The image reads as before |

The state is refused where it is frozen and not where it comes about. A fork is
the caller's own connection, `journal_mode=OFF` is of use on one that only
commits, and an authorizer that refused the pragmas would be one the caller can
replace; none of that would stop a copy by the backup API either. To write
"not WAL" into the header of the snapshot was the other way for the two rows of
WAL mode. The fork itself would still read nothing, and nobody would be told.

**An image that ends inside a page.** One whose header has no count of pages
that SQLite goes by, because it is zero or was not written with the last change,
is imported as long as it is, and so is one with bytes after its last page. The
first transaction that writes puts a count in the header, and one that makes the
database grow counts a page where those bytes are. The pager writes such a page
only if it has a use for it, and makes a file longer only if a whole page or
more is missing. The file stayed short of what its header then said, and an
import refused the export. So `to_open` in `db.rs` gives the connection such a
file with its last page whole, and zeros in the part that was missing. `frozen`
gives back the image, and not that file, if nothing was written: a database
nobody wrote to is exported as the bytes that came in.

The zeros are pages of the tree where SQLite's page is larger than 4 KiB: up to
fifteen, for each connection that is open on such an image, and for each
snapshot of what was written straight on it: two of those do not share them, and
two snapshots of one version that was written do. They are also written again
for each connection that is handed out: a `read` that does nothing took six to
seven times as long on an image that ends inside a page of 64 KiB as on a whole
one, at every call. After a write there is nothing left to make whole. A hole
would read the same and take nothing. But a rollback writes back every page it
has the first contents of, and under a page quota that has to need no room. It
needs none where the bytes are there already, and some in a hole: with 65,536
byte pages, a commit that the quota refused could not be rolled back, and left a
damaged database for a closure that went on.

It is done before SQLite writes and not after, because a commit that was refused
part way can end inside a page too, with a page larger than 4 KiB. From the
length alone the two are not told apart: a file that shrank and grew again can
end where the image did. As it is, no file is short when a connection gets it.
One that is short when the connection is done has lost something, or has the
wrong count of the last row above, and SQLite opens neither.

The zeros are what a connection of the library reads there, before a write and
after it. They are not always what SQLite makes of the file on a disk. The VFS
it has for a disk lets it read a long value past its page cache, which that of
the library does not, and such a read fails with "disk I/O error" if the value
goes on in the part that is missing, while `PRAGMA integrity_check` says `ok`.
The library has no such error, and if what was cut was not zeros nothing says
that the value has lost its end. The export after a write has the zeros in it,
and SQLite reads them from a disk as well.

**What `frozen` does not notice.** SQLite documents what a rollback without a
journal leaves as undefined, and that is a `ROLLBACK`, one statement that fails
or a commit that is refused. The header can be sound afterwards and the file as
long as it says. Of 2,000 rows, an `INSERT` that was rolled back left 34 of its
own and `PRAGMA integrity_check` said `ok`; an `UPDATE` left most rows changed
and the table damaged. Such a snapshot is made, and SQLite can also find its
schema malformed and read nothing of it. The savepoint of the last row above
does that too where the wrong count is too low, and stock SQLite finds the same
in the file on a disk. To look for the damage would take a reading of the whole
database, and would not find the first of them.

Both `promote` and `compare_and_promote` take a snapshot of another `Db` of the
process too. The head is then that
version, with the same pages, and it is a snapshot of the database that
promoted:

- **Whose options hold.** The head, what is made from it, the head that was
  replaced and the one `HeadMoved` gives run on the connections of the
  database that promoted: its `on_connect`, pool, policy, deadline and page
  quota, and its counters in `Stats`. The snapshot the caller passed, and what
  is made from it, stay with the database they were of. Either database can be
  dropped first: the head keeps pages of the other, and none of its
  connections nor its hook.
- **The schema** comes as it is, also one that no statement under the policy
  could have written. What a statement can do through it is what it can do on
  the same image imported under that policy ("Policy" below).
- **Which version.** `compare_and_promote` compares versions, as
  `Snapshot::ptr_eq` does. An `expected` of another database is the head when
  the head is that version, and a head that went elsewhere and came back is
  the expected one again. Two imports of one image are two versions. Nothing
  in Rust says which database a snapshot is of; the Python package has
  `Snapshot.is_of`.
- **Not promised.** Nothing in the snapshot is read or checked. A schema SQLite
  cannot read is found by the first call on the head. Rows that break a foreign
  key, let in where `on_connect` had turned the check off, are there, and
  nothing says so. A
  function, a collation or a module that `on_connect` registers for a schema
  has to be registered by the database that takes it in, and be the same one.
  Without the collation of an index, a statement that needs it fails; with
  another of that name, SQLite can look in the wrong place and miss rows.

Schema ids are handed out once in the process, and not once for each database,
so a pool that serves versions of several does not take one schema for
another.

`Snapshot::diff` says what differs between two snapshots: the rows of
`sqlite_schema`, and for each table the rows inserted, deleted and updated,
by key (`forklite/src/diff.rs`). Two snapshots of one length that share
every page hold the same bytes. The walk of their page trees finds that out
at a cost that follows what was written since they were one version; the
answer is then empty and SQLite is not asked. The walk ends at the first
page they do not share. That a page is not shared does not say that a row
differs, so the rows are what is compared next: `diff` opens a connection of
its own on the first snapshot, attaches the second to it as a second file of
the VFS, and compares table with table in SQL, so SQLite does the reading
and the cost follows the size of the tables, whatever their statistics say
(below). A table with a rowid is
compared by rowid and a table without one by its primary key, as SQLite's
`sqldiff` does unless told otherwise; tables are matched by name, and one
that is new or whose statement changed is given whole.

`Snapshot::diff_narrow` is the same diff without the reading of the tables that
cannot have changed. It is a call of its own, because its answer is not that of
`diff` in every case (below), and `diff` is as it was. It is hidden from the
documentation and not part of the stable API, which `diff` now is. A table is
left alone when its row of the schema and
its root page are the same in both snapshots and no page of its tree in the
first, overflow pages included, lies in a granule the two do not share or past
the end of the shorter file. The second snapshot then reads the same tree from
the same bytes, so it has the same rows, and the three queries of the table
would answer nothing. Which tree owns which page is asked of SQLite, once in a
call and only when a table could be left alone: `SELECT name, pageno FROM
main.dbstat` on the connection of the diff, set against the list of
`PageTable::changed_pages` (`Narrow` in `diff.rs`). A granule is 4 KiB, so
where a page is smaller a change marks the pages beside it, and small tables
whose pages lie together are read together. `dbstat` reads every page of the
first snapshot once: the cost still follows the size of the database. What is
saved is the comparison of every row of both, and that is most of a diff of a
large base and a small change. The call also gives how many tables it read and
how many it left alone (`DiffReading`) ([benchmarks](benchmarks.md#a-diff)).

A table that is left alone is still asked what every table is asked before its
first row is read: its shape, and its queries compiled. So a diff fails for a
table of more than 2000 values to a row whether the table changed or not, as it
did.

The rule for where the answer is not that of `diff` is one: the rows of a
table that is left alone are not read, so nothing that only the reading of
them does is done. Where the image is sound and `on_connect` left SQLite's own
code and limits on the connection, the rows are equal and the two answers are
one. The list below is of what was found and tried, and is not closed: any
code, limit or setting of the hook that acts as a row is read belongs to it.

- an error in an image that is damaged and was accepted;
- a limit that `on_connect` set and a row passes: with
  `SQLITE_LIMIT_LENGTH` under the length of a value in a table that did not
  change, the diff that reads everything fails with `string or blob too big`
  and this one answers;
- an authorizer that `on_connect` left through the raw handle and that hides a
  column of one of the two databases: read, every row of the table differs;
  left alone, none does;
- a collation `on_connect` put in the place of the one a key is stored by, of
  another order: `diff` then looks rows up where they are not and lists rows of
  a table that did not change, and this call lists none;
- the collation `BINARY` or the function `typeof`, which the comparison uses
  and SQLite lets a hook replace: with one that calls equal values unequal,
  `diff` lists every row of every table and this call those of the tables it
  read;
- memory: under a `PRAGMA hard_heap_limit` that the reading of all tables
  passes, `diff` fails with `out of memory` and this call answers;
- the time. A table that is not read takes none, so a deadline or an interrupt
  that would have ended the diff there does not; and `dbstat` takes some, so
  one can end a diff that had the time before.

In all of these `diff` is the one that meets the hook, and this call gives what
a hook that left nothing would have given for the tables it left alone. One
thing goes the other way. This call trusts the module `dbstat` of the
connection, and a hook can put another in its place through the raw handle:
one that lists the root of every table and no other page makes this call leave
alone a table that changed, and miss the change. `diff` asks no module. No
call here can see that a module, a function or a collation was replaced: they
are code.

Every table is read, as before, wherever the question has no sure answer: the
two headers differ in the page size, the reserved bytes, a version of the
format, the format of the schema or the text encoding; the two share no granule
of the first, as two databases, two loads of one file and a snapshot after
`VACUUM` do; the first snapshot has an object named `dbstat`, which is what the
query would then read; `on_connect` wrote to the first database of the
connection, or left a transaction open or a statement running on it, so that
it is not the snapshot the pages were compared for; `dbstat` or the reading of the root pages fails or is
refused by an authorizer that `on_connect` left; a name or a root is not a text
and an integer. A table is also read when the schema gives its name more than
one root, when its root is not the same in the second snapshot, and when
`dbstat` did not list its root, which is how a module that was told of no root
is noticed. A table that auto-vacuum moved to another root is read for that,
though its rows are the same.

A diff has the `Options::deadline` of its database, the smaller one when the
snapshots are of two databases, as the time of the whole call: it starts
before the walk of the page trees and is asked until the answer is whole.
The connection has a progress handler from before its first statement, so
opening it, the SQL of the caller's `on_connect`, the attach and every query
are stopped by SQLite, which here looks at the clock every hundred
instructions and not every thousand. The library looks at it too, before
each row it copies and before each table, because the statements about a
small table end before SQLite asks, and once more before it gives the
answer. A diff that is stopped fails with
`SQLITE_INTERRUPT`, gives no part of the answer, and closes the connection it
opened, which is all it held.

An interrupt through a handle that `on_connect` kept ends a diff with the same
code. SQLite forgets one that comes while no statement runs, and a diff is
hundreds of short statements with the library's own work between them. So one
more statement, `SELECT 1`, is begun before the attach and not finished until
the answer is there: it reads nothing, holds no lock, and while it runs SQLite
keeps the interrupt for whichever statement is next. Only what comes before it,
while the connection is opened, can still be forgotten. An attach that is
stopped would have SQLite say that it was unable to open the database, with the
name the library gave it for the moment of the attach. The text is that of any
other stop instead. One that stops SQLite as it opens a virtual table keeps the
text SQLite has for a module that failed, such as `vtable constructor failed`,
with the code of an interrupt.

The time is not a guarantee. Five things are not interrupted, and a diff can
be late by any of them. The walk of the page trees is one, on purpose: it
reads nodes and no page. With every node of both trees copied and every page
still shared, the longest walk there is, it took 0.3 ms for 1 GiB and 3 ms for
3 GiB on one desktop, and it is followed by a look at the clock. The others
are compiling a statement, which takes longer the more columns a table has and
made one stop 73 ms late for a table of 1,900; one step of SQLite, such as the
comparison of two long values; what `on_connect` does outside SQL; and freeing
the rows that were already copied, some tens of milliseconds for 400,000 of
them.

Of these, compiling has no useful bound where SQL may create views. For the
list of the tables (`PRAGMA table_list`) SQLite compiles the views inside one
statement, to know their columns, and one of them as many times as a database
has tables and views: where it does not find the columns, and in the second
database, whose views it looks up without the name of the database and so finds
those of the first. A dozen views that each join the one before with itself took
over a second, whatever the deadline.

The size of the answer is bounded by the caller, through
`Snapshot::diff_counting`: a closure is told of each row, how many values it
has and how many bytes are in them, before any of the row is copied, and its
error ends the diff. The Python package counts `max_rows` and `max_bytes`
there. For this to bound the memory, SQLite must not gather the rows itself,
and it does where it sorts them: it has read them all when it gives the first.
It has to for a table `WITHOUT ROWID` whose primary key has columns of both
directions, `(a, b DESC)`. And it can for a table that is new, whose rows are
given without a comparison, by the statistics `ANALYZE` left in the snapshot:
an index that was analyzed when its table was small is taken for a small one,
and read in place of the key. So SQLite is asked for its plan of each query
whose rows are counted (`EXPLAIN QUERY PLAN`), and unless every step of it is
known to hold no rows, they are counted by the query without its order first
and sorted after. The text of a plan can change with the version of SQLite. A
step that is not known is taken for a sort, which costs a second reading and
no memory, and a unit test holds what is read in the plans to the number of
sorts SQLite counts for each statement. The sort is one step of SQLite and is
not interrupted. After a count it has no more rows than the caller let pass.

That the cost follows the size of the tables is not left to the statistics
either. A table that `ANALYZE` found with one row SQLite takes for a table of
one row, and by its reckoning such a table is as well read whole as searched:
a join then reads it for each row of the other, and 4,000 rows that take
some milliseconds took more than a second. Each query of a diff reads one
table, in the order of its key (`NOT INDEXED` keeps its other indexes out),
and asks for each row whether the other table has it in a query of its own,
about that table alone and by its key, which SQLite answers with a search.
Only the rows that were updated are read by a join, because that is the faster
way, and SQLite is asked for its plan of it first. Unless the plan is to read
the second table once and look its rows up in the first by the key, the rows
are read as the others are. With no index to choose, SQLite makes none of its
own either. A unit test holds the rows and the instructions SQLite counts for
each query, over tables and statistics of every kind, to a small multiple of
what they are with no statistics.

Nor does the cost follow the square of the number of tables. `PRAGMA table_list`
goes through all of them whichever it is asked for, so a call asks it once and
keeps the answer: asked for each table, it was nearly all of the time of a diff
of some thousand tables. The question is shorter than the one that reads a
schema, so that no limit of `on_connect` on the length of a statement takes the
rest of a diff and not this, and a diff whose second snapshot has no table does
not ask it. The rows of the two schemas are matched by type, name and table. A
schema written to by hand can have thousands of rows alike in these, and they
are put together by a hash of their statement first, so that a row is compared
with those of its hash and not with each. SQLite still says whether two
statements are one, and a hash two of them share changes no answer. Of what is
left two things are steeper than the number of tables. SQLite begins its list
again for each view and each virtual table, to know its columns. And the three
calls below hold the name of each table against that of each virtual table, which
a diff does not. Both are one short step for each pair.

What `on_connect` left on the connection holds while a diff compares: an
authorizer, a limit, a function or a collation. The schemas are read, the
tables described and the rows compared by what any diff needs: four columns of
`sqlite_schema`, the attach, `PRAGMA query_only` and the pragmas that list the
columns and keys of a table, and `typeof`. An authorizer that refuses one of
these refuses the diff. The pragmas are asked by their statements. SQLite has a
table for each as well, `pragma_table_list` for one, but an object of the
database that has the name is read in its place, and a view would then say which
tables a diff sees. The rest is done without where one of them refuses it:
the plan of a query, whose rows are then counted before they are sorted; the
rowids of `sqlite_schema`, by which the statements of two schemas are compared
in place, and without which they are copied; and the query in the place of the
join, which is the deeper expression, and without which the join is run by the
plan it has. Only a refusal is a reason to go on without: `SQLITE_ERROR`,
`SQLITE_AUTH` and `SQLITE_TOOBIG`, and `SQLITE_NOMEM` where the hook lowered the
limit on the instructions of a statement, because SQLite reports one that is
over it so (`refused` in `diff.rs`). An interrupt, a real lack of memory, a full
quota or a damaged page ends the call with its own error. An authorizer that
answers `Ignore` refuses nothing: SQLite reads NULL in the place of what it is
asked about, on both sides, and a difference that hides is not in the answer.
Nothing detects that, here or in the three calls below, but for tables that are
hidden from their list, at which a diff fails.

The connection is one of the first snapshot's database, so of two databases it
is the hook of the first that ran, in all four calls, and a diff and the one the
other way round need not mirror each other. What matters most is a collation in
the key of a table `WITHOUT ROWID`. Where its name means another order in the
second database, SQLite searches the rows of that one in an order they are not
stored in, and can miss a row that both have. A hook can also make a diff miss a
difference: the comparison itself uses the collation `BINARY` and the function
`typeof`, and SQLite lets both be replaced. No diff can see either: a collation
is code. So `DiffCoverage::same_on_connect` says what can be known, whether the
two databases have one hook, by its `Arc`, or none. Where it is false nothing is
refused, because two hooks may well do the same. Functions matter less. A diff
calls none that a schema calls, and SQLite reads a schema whose functions are
missing. It does not read one with a function it does not take there, and the
functions it looks at are again those of the first database.

Three more calls ask about the same two snapshots, on a connection opened in
the same way and held to the same deadline. `Snapshot::diff_summary` gives
how many rows a diff would list for each table. It runs the queries of the
diff without their order, steps through their rows and keeps none; it does not
use `count()`, which an authorizer could refuse. With no order to keep, SQLite
could read an index that has all the columns instead of the table, and in a
damaged database the two may not have as many rows. So the table is read `NOT
INDEXED`. The count then differs from the list of a diff only where the diff
itself reads such an index, which it can for a new table, by its statistics. The
join is run in order, in the one plan that has no sort. Where SQLite has another
plan and refuses the query in its place, the join is run without its order.
`Snapshot::diff_coverage` says which tables a diff compares. It compiles the
queries and runs none of them. One function, `asked` in `diff.rs`, says what a
diff asks of a table or why it asks nothing, and all four go by it.

`Snapshot::diff_preview` gives the first rows of what a diff would, held to
`PreviewLimits`: rows of the whole, rows of one table and bytes. The limit of
one table is there so that the first does not take everything, and the rows of
the schema are held to it as well. A text or a blob longer than what is left of
the bytes is cut: `None` stands in its place, which is no value of SQLite. A
table is finished when it was compared to its end and nothing of it was cut, the
preview when all of it is, and only a finished one is empty.

It has to stop early, and one query after the other does not. The rows of a
table that was only updated are found by the third query, after the first read
the whole table for rows that were deleted. So a preview first goes through the
two versions side by side, a row of the one and a row of the other in the order
they are stored in, with a query of each that gives one value for every row:
whether it was deleted, or inserted, or updated. When as many rows differ as the
limits of rows let the table have, or both have ended, each of the three queries
is read for as many rows as were found of its kind. They lie before the place
that was reached, so nothing further is read. The join is not among them,
because its order can begin at the other end of the table: for a key that is
`DESC` it read all of it. The query in its place is read. Nothing is sorted,
which would need every row, and so the order is that of the table as it is
stored. A table with fewer rows that differ than there is room for is read to
its end, and a second time as far as the last of them. A unit test counts the
instructions SQLite runs, for four shapes of table that differ at their
beginning, most in rows of one kind, with statistics that are true and that are
not: for a table twenty times as long they are as many, but for some two hundred
where SQLite has another plan for the same rows. Only where a limit or an
authorizer on the connection refuses these queries and not those of a diff are
the lists read one after the other, or by the join.

All three list every table of either snapshot, those SQLite lists and those the
rows of `sqlite_schema` say there are, and give the reason for each that is not
compared: a virtual table; one whose statement changed, which a diff gives
whole; one that is gone; one that hides its rowid, or that SQLite refuses a
query for, at which a diff fails. A limit on instructions that is too low to
list the columns of a table fails all of them. The summary leaves the shadow
tables out as well, which a diff does compare, and with any table left out it is
not empty. A preview has the reasons of the summary. What a table is is asked of
SQLite (`PRAGMA table_list`). It tells a shadow table by its name: that of the
virtual table, `_` and a word that the module declares. The virtual table it
belongs to is told by the same prefix, and is not given where two fit. Where the
module is not registered on the connection SQLite says "table", so a table with
such a name is then `Unknown`. A diff does give its rows, but the coverage does
not count it as compared, because nobody can say what they are. A table is
`Unknown` too when SQLite and the schema do not agree on it, one table for one
row and both with one name. In an image whose schema was written to by hand a
table can have two rows, with `IF NOT EXISTS`, of which SQLite takes the one it
reads first, and the order need not be that of the other snapshot; and a row can
have the name in another case than its statement. A diff that would have to read
the table by such a schema fails with an error that names it (`agreed` in
`diff.rs`), because a difference would else be left out and nobody told. It does
not fail for a table that is gone, nor for what only the first snapshot has so
when the statement changed, since it reads neither. The same error comes in any
schema where an authorizer answers `Ignore` for the list of the tables, which are
then not in it. The type of a row is taken in any case, as SQLite takes it. A
module that does not declare the names of its tables is not noticed: they are
the application's as far as SQLite knows. To list the tables SQLite opens the
virtual ones, and a module may then read its own settings, as FTS5 does.

All of this comes after the walk. Two snapshots that share every page are
equal with no time left, and also where every other diff of the database is
refused: with a table whose key and columns are more than 2000 values, or
one with a column for every name of its rowid.

`Db::import_file` reads the file in one go, checks the header, and builds the
page tree from the end of what it read to the start, in sixteen parts or in
parts of 1 MiB when those are larger. After each part it gives that end of
the buffer back. Where the allocator shrinks the buffer in place, the call
holds the database and one part and not the database twice. The application
chooses the allocator: with one that copies what is left at a shrink, or keeps
the block as it is, the call holds as much as the database twice. A copy takes
time, and one that was made has already cost the memory, so after the first
the rest is built at once. `Db::import_bytes` does not own its bytes and gives
nothing back. Reading the file in pieces would hold a little less
and be faster. It is not done because the reading then lasts as long as the
building, and a file that something else is writing, which is not to be
imported, would load more often as a mix of an older and a newer state.

`Snapshot::export_file` copies the pages to the file 256 KiB at a time,
through a buffer of that size, where `export_bytes` makes one buffer of the
whole database. While it writes it keeps its snapshot alive, as any holder of
one does, and holds no lock and no connection, so a slow disk stops no other
call. The two are methods of a snapshot alone: a database is written from
`db.head()` and a fork from `fork.snapshot()`.

The file at the destination is replaced whole or not at all, by
`forklite/src/db/replace.rs`:

1. The path is made absolute, once, and what is there is looked at. A link,
   what is not a regular file, a path that ends in a separator, a path with a
   log beside it or a journal that is not empty, and a file this process cannot
   open to write end the call, in this order. Windows finds a file by its
   short name too, `ALONGN~1.DB`, and in letters of either case. From here on
   the file has the name it has in its directory, which `fs::canonicalize`
   gives: its log is beside that one, and a rename to the short name would
   take the long one away. Where the volume does not tell, a file with a `~`
   in its name is refused, `app.db~` as well. On macOS, too, letters of either
   case find a file on most volumes, but the path is used as it is given, and
   the file can have the letters of the path afterwards.
2. A file that was not there is made in the same directory, under the name
   `fork<four digits>.tmp`. It must not be found at the destination before it
   is finished, so no other name may lead to it, and the destination has to
   have another. Windows, or a file server, gives a file whose name has more
   than eight letters before the dot, or three after it, a second and shorter
   one. This name has no more. A number whose digits are those of the
   destination's name is left out, since a file system can take two names for
   one that differ in case or in an accent, and not in a digit. A name that is
   taken is left alone and the next number tried, a hundred times at most. The
   first number of a process is a random one, so that ten thousand names are
   enough for processes that write to one directory, and for what those that
   were killed left there. On Windows nobody else can write to the file until
   it is closed.
3. The file gets the access of the old one; more on it below. On Windows the
   process then opens it by its name for the right to delete it, which is what
   a rename needs, and is refused it in a directory that lets files be made
   and not deleted.
4. The pages are written to it, and it is synced. On macOS `sync_all` is
   `F_FULLFSYNC` with nothing to fall back on, so on a volume without that
   every export fails, as on a file system of Linux without `fsync`.
5. The journal and the log are looked for again, and the file is renamed over
   the destination. Windows renames no file that is open as this one is, so
   there it is closed first. On Unix the directory is then synced; an error of
   that is not reported, because an error of the call says that the old file
   is still there.

If nothing was at the destination in step 1, it is looked at again before
step 4 and before the rename. A file that is there now is one to replace, with
its own access, so the temporary file is removed and the call begins again. It
does as well if the old file is gone when it is opened, a hundred times at
most.

An error in steps 2 to 5 removes the temporary file and is the one returned,
whether or not the removal succeeds. On Windows the open file is removed by
its handle, which was given the right to that when the file was made, whatever
the directory lets the process do. Once it is closed for the rename, it stays
if another program, such as a scanner, has it open without sharing it for
deletion. On Unix a directory can let files be made and not removed, as one
with `chattr +a` does, and nothing says so before the rename: the image was
written, the file is emptied, and it stays. On macOS an access list does the
same. A rename asks for the right to delete both files, and an entry of a file
that denies it, such as `everyone deny delete`, goes before what the directory
allows, except for root. The temporary file has the list of the old one by
then, so it cannot be removed either, and each attempt leaves one. This was
read in the sources of the kernel and not tried.

This makes an export atomic and not durable: what a loss of power leaves is up
to the file system, and nothing is claimed about it. Steps 1 and 5 are apart,
so the first is a rule about what a caller may ask for, and no defence against
a program that changes what is at the path in between. What was looked at last
can still change in the moment before the rename. What systems do differently:

| | Unix | Windows |
|---|---|---|
| Access to the new file | The mode of the old one, its owner and group where the process may give them, and on Linux and macOS its access list; more on it below. Until it has them nothing is written, and only its owner can open it, or on macOS whom the directory lets open new files. Where the process may not give the group, the group gets no access, and the others get no more than the group had. On other systems, such as the BSDs, an access list is lost, and nothing says so. The group bits of a file that has one are the most the list gives, so the group may be able to read what the list kept from it | The access list of the old one, by `forklite/src/ffi/access_list.rs`; more on it below. If nothing was there, or the volume keeps no lists, what the directory gives |
| The destination is open elsewhere | It is replaced, and who has the old file open keeps it; what that means for SQLite is below | An error, and the old file stays, unless it was opened to be shared for writing and for deletion. SQLite does not open it so; the Rust standard library does. A lock on it does not stop the rename |
| Another opens the destination during the rename | It gets the old file or the new one | The same, or for a moment "not found" or "access denied". Another export at that moment can get "access denied" |
| Links | A symbolic link is refused | A symbolic link, a junction and any other reparse point that stands for another name are refused. One that stands for the file itself, as of a deduplicated file, is a file |
| Devices | Refused, with pipes and sockets | `NUL` is in no directory, and is refused for that |
| What a rename cannot replace | A file that is a mount point, as one mounted by itself into a container is: `EBUSY` | An alternate stream, `out.db:stream` |
| A read-only file | Refused, except to root, as a plain write is. In a sticky directory a file of another user is refused too, even one the process may write | Refused, and so is one the process may write and not delete |
| A directory that lets files be made and not deleted | The rename fails after the image was written, and an empty file stays | Refused before anything is written, and nothing stays |

The access list is given to the file before a byte is written, by the module
of `forklite/src/ffi/` for the system. It is then read back, because a file
server can accept a list and make another of it. If it cannot be read or set,
or is not the same in the end, the export fails with nothing written. It is the
list the old file had when the export began.

On Windows the temporary file is made with an empty access list, which lets
nobody in and takes nothing from the directory, and is then given the list of
the old file. To set the list after making the file with that of the directory
would leave a moment in which others could open it for the right to change the
list, and an open file keeps the rights it was opened with. The list is copied
with `GetKernelObjectSecurity` and `SetKernelObjectSecurity`, which take it as
it is, with what was inherited marked so. `SetSecurityInfo` and `icacls` work
out again what is inherited, from the directory the file is in, and a file that
was moved there can lose what kept others out. There are two exceptions, where
nothing is lost: a volume that says it keeps no lists, as FAT does, and a
network share that does not let the process set one, if the directory gives the
new file the same list. Not kept are the owner, which takes a right to give
away that few processes have, so the new file is the process's own; the audit
entries, which take a right to be read; the integrity label; the alternate
streams; and the attributes. `ReplaceFileW` would keep more of them, but it can
fail with the old file gone. One case is left. While another export replaces a
file, its path reads as not found for a moment. An export that looks at such a
moment three times, in step 1 and both times after it, takes the file for a new
one and gives it the list of the directory. It was never seen.

On Linux the list of POSIX is an attribute of the file,
`system.posix_acl_access`, and is copied as the bytes it is, with `fgetxattr`
and `fsetxattr`. The kernel sets the list and the mode in one step. The
directory can have a list for new files, which the temporary one then has from
the start. It is made with the mode `0600`, which leaves the entries of that
list no access, and if the old file has no list, the new one's is removed. If
the process may not give the group, the entry of the group gets no access, the
others get no more than it had, and the entries with a name stay. A process can
have the right to give a file away and not the one to change the mode or the
list of a file of another user, `CAP_CHOWN` without `CAP_FOWNER`. The new file
is the other user's before it has its mode, so the export fails there unless
that is `0600`. The lists of a file server, `system.nfs4_acl` and
`system.cifs_acl`, are compared and not copied, since the server makes its own
of what it is given: if it does not give the new file the same one, the export
fails. A volume of Windows mounted on Linux can have short names too. The one
that is given is used as it is, and the file has no other afterwards.

On macOS the list is asked before the mode, so the entries a directory gives a
new file let others open it from the start, and what they have open stays open.
So the list of the old file is set only on a file that was given none, and a
directory that gives another than the old file has ends the export. The calls
are the `acl_*` ones of the system's library. `fcopyfile` would leave out the
entries the old file had inherited and take what the directory gives now, as
`icacls` does.

SQLite looks for `-journal` and `-wal` by the name of the database, and
applies what they hold to whatever file has it. Beside an image put there by
a plain write, the log of the database that was there before gave the reader
that whole database back, sound by its own integrity check, and a hot journal
gave a malformed one. So any log ends the call, and any journal that is not
empty. What they hold says too little: a connection in WAL mode has an empty
log before it writes, and the journal of a transaction can start with zeros,
as if it were over, until the commit. The journal `journal_mode=PERSIST` keeps
starts with zeros as well and is refused with them; `TRUNCATE` keeps an empty
one. A name too long to have `-journal` or `-wal` after it has neither. None
is ever removed, since it is another program's.

That leaves, on Unix, ways to harm a database that is open while it is
exported over, which is why the documentation says not to:

- SQLite looks whether the file still has its name when it opens a journal on
  disk, and then the write fails with `SQLITE_READONLY_DBMOVED`. It does not
  look again while it has that open, and with `journal_mode=MEMORY` or `OFF`
  not at all: the commit succeeds in the file without a name and is lost, and
  nobody is told. A transaction that begins to write between the last look
  and the rename of step 5 is such a one, and its journal lies beside the new
  image until it ends.
- It does not look before it writes to a log either, which then lies beside
  the new image. A connection that has not read yet has no log to be seen.
- When a process closes a file, it loses every lock it has on it. SQLite locks
  the database and the `-shm` file, not the journal or the log. Step 1 opens
  the database last, but a connection of the same process that has neither
  beside it loses its locks, and another process can then write to what it is
  reading. The standard library has no way to ask whether a file may be
  written without opening it.

In a search, a tree node is a `Snapshot`. Expanding a node is
`snapshot.apply(..)`, pruning is dropping it, and choosing the winner is
`db.promote(..)`. Connections in use equal the number of worker threads, not
the number of live nodes.

## Connection reuse

Opening a SQLite connection is cheap; loading the schema on its first
statement is not, and grows with the number of tables and indexes. So
`apply` and `read` take connections from a pool (16 by default,
`Options::pool_size`) and point them at the snapshot they are asked to
serve. Three things make that safe.

`Snapshot::begin` takes a connection from the same pool for a caller that
cannot put its work in a closure, and hands out the transaction it opened
on it.
The connection comes back when the transaction is committed, rolled back or
dropped, through the same check as after `apply`.

```mermaid
flowchart TD
    A["apply() or read() on a snapshot"] --> B{"Idle connection that parsed<br/>the snapshot's schema id?"}
    B -- yes --> C["Point its file at the snapshot's root"]
    C --> D["Make SQLite drop its page cache"]
    B -- no --> E["Open a new connection"]
    D --> F["Run the closure"]
    E --> F
    F --> G{"Clean? No lock, autocommit, idle,<br/>nothing attached, no temporary objects"}
    G -- yes --> H["Back to the pool, with the<br/>schema id it now holds"]
    G -- no --> I["Close it"]
```

**Clean connections only.** A connection goes back to the pool only if its
file holds no lock, it is in autocommit mode, no statement is running, and it
has no attached database and no temporary objects. Otherwise it is closed.

**Page cache.** After a connection is re-pointed, the library purges its
page cache with `SQLITE_FCNTL_RESET_CACHE`, the file control SQLite documents
for that. If the call does not answer `SQLITE_OK` the connection is closed
and the caller gets the error: a cache that was not purged may hold another
snapshot's pages. Up to 0.1.1 the library used another way, which passes the same
tests at the same speed: SQLite revalidates its page cache when a connection
goes from no lock to a shared lock, by reading 16 bytes at offset 24 of the
file, and the VFS answered the next such read with a value that cannot match.
That way rests on how the pager is written and not on anything SQLite
documents, so it is now only one of the variants the test matrix compares.

**Tested SQLite versions only.** The file control removes the dependence on
the pager. What remains is in the next paragraph and in
[correctness.md](correctness.md): when SQLite keeps a parsed schema and when
it reads the file again are observed behaviour, established by tests on the
versions they ran on. So a database is created only if the SQLite linked into
the process is one of those versions (every patch release of 3.55 in this
release); otherwise creation fails with `Error::UnsupportedSqlite`. The
SQLite that `rusqlite` bundles at the version this crate asks for is in
range. The check matters for a build that links a system SQLite or a later
`libsqlite3-sys`.

**Schema.** Dropping the page cache does not make SQLite parse the schema
again; it keeps the schema it parsed until it sees another schema cookie, and
sibling branches that each changed the schema once carry the same cookie. A
connection used on such a sibling reads and writes through the wrong schema.
So every snapshot carries a schema id: a child inherits its parent's id unless
its transaction changed the schema, or changed anything while the schema has a
virtual table, in which case it gets a new one. A pooled connection remembers
the id it parsed and serves only snapshots with that id; for any other
snapshot a new connection is opened. [correctness.md](correctness.md) has the
failing programs, the alternatives that were tried and the limits of this
scheme.

**Virtual tables.** A module keeps what it likes in the connection. FTS5 keeps
the configuration of a table and the list of its segments. A counter in the
file tells it whether the configuration is still the one it knows, and that
counter repeats across siblings, as the schema cookie does. For the segments
it asks `PRAGMA data_version`, which moves whenever the connection is pointed
at a snapshot. `PRAGMA integrity_check` asks neither. So when the schema has a
virtual table, every transaction that changed the file gives its snapshot a
new schema id, and a `read` that wrote closes its connection. A pooled
connection then follows one line of versions, which is all a module sees on a
connection of stock SQLite, and the library has to know nothing about any
module.

The price is a new connection for a call on any version but the last one a
pooled connection made or served. It falls on every module, R-tree too, which
keeps nothing that was seen to go wrong: a list of harmless modules would be a
claim about each version of SQLite.

With no virtual table the price is the look that finds none. A pooled
connection looks once for each schema, after the first call that changed the
file. A fork looks when it is asked for a snapshot of a schema it does not
know yet, and reads every row of it: about 10 µs with 20 tables and 50 µs with
200, for a call that takes less than 1 µs without. Forks share the last schema
that one of them found to have none, so forks of one schema look once, and
forks of two schemas by turns look every time.

`has_virtual_table` in `db.rs` decides, once for each connection and schema,
when it first matters. A wrong yes costs a connection and a wrong no can cost
an index, so it says no only when it sees every row of the schema to be
something else. A row that is odd, an error, and a schema that an authorizer
of `on_connect` hides are a yes. A module used by its name alone, without
`CREATE VIRTUAL TABLE`, is not in the schema and is not seen: one that
`on_connect` registers must keep nothing of the database between statements.
Those of the bundled SQLite keep nothing.

`Options::on_connect` runs once per connection, which is where settings such
as `PRAGMA recursive_triggers=ON` belong. A closure that changes connection
settings would hand them to the next user of that connection, and the library
cannot detect it, unless the database has a policy.

**A transaction that was rolled back.** SQLite rolls back the whole transaction,
and not one statement, for `INSERT OR ROLLBACK`, a trigger with
`RAISE(ROLLBACK)`, a write that is interrupted, and at times one with a value
that is too long, or one that finds no room or no memory. A closure can pass
over that error. If it only writes on, the commit finds no transaction and
fails. But a `SAVEPOINT` begins a transaction where none is open, and a commit
then succeeds without what was written before. The state of the connection at
the end does not tell the two apart. The VFS does: SQLite lets a write lock go
after a commit, which it announces with `SQLITE_FCNTL_COMMIT_PHASETWO`, or after
a rollback, which it does not.

The question is what became of the transaction the library began, so the first
write lock a call lets go decides. Without the announcement the transaction was
rolled back once a statement that writes had begun in it, by SQLite or by a
`ROLLBACK` of the caller's, and the call gives no snapshot. With it the caller
gave a `COMMIT`, and what it begins afterwards is its own: the call is not
watched any more. The answer is looked at after the library's commit, whose own
error comes first, and forgotten when the library begins the next transaction.

What is lost and not seen:

- A rollback in the exclusive locking mode, in which SQLite keeps its lock. A
  closure must not set it, but `on_connect` can: with
  `PRAGMA locking_mode=EXCLUSIVE` in the hook, a call that is rolled back and
  goes on with a `SAVEPOINT` or a `BEGIN` succeeds without its first writes.
- A rollback under a page quota with no policy. The library does not look there,
  so that a caller can go on after a `COMMIT` the quota refused. Savepoints are
  refused, so the commit fails, unless the caller gave a `BEGIN` of its own.

What is refused though nothing written before was lost:

- A first write that fails and rolls back, and a `ROLLBACK` after a statement
  that changed nothing, such as a `DELETE` that finds no row. Either had taken
  the write lock.
- A rollback in a transaction the caller began after a `COMMIT` that came before
  any write. Such a commit has no write lock to let go, so the VFS does not see
  it, and what follows counts as the library's transaction.
- A change of the journal mode from `TRUNCATE` or `PERSIST` inside a call, which
  takes a write lock and lets it go with no commit. It is a setting a closure
  must not change.

Foreign keys are enforced on every connection, pooled or of a fork, and under
every policy. The library does not ask for it: `libsqlite3-sys` builds the
bundled SQLite with `SQLITE_DEFAULT_FOREIGN_KEYS=1`, where SQLite's own default
is off. A SQLite that is linked in its place has the default it was built with.
`on_connect` can turn them off for every connection, and a fork for itself. An
import checks no key: rows that break one stay, and `PRAGMA foreign_key_check`
lists them.

## Policy

A program that runs SQL it did not write can give its database a policy:
`Options::policy`, with the presets `ReadOnly`, `Dml` and `DmlDdl`. The
default asks nothing. A policy is about the text of SQL statements on the
pooled connections of `apply`, `read` and `begin`. It is not a defence against the Rust code that calls the library,
which holds the connection, and a `Fork` carries none: the fork is where a
program does what its own SQL needs and a policy refuses.

SQLite asks an authorizer about every action of a statement while it compiles
it. The answers come from a table that denies by default
(`src/policy.rs`): an action code, a function, a pragma or a table of SQLite's
own that the table does not name is refused, and so is one a later SQLite
adds until it is given a line.

| Preset | Allows, on top of the one above |
|---|---|
| `ReadOnly` | `SELECT` from the tables, views and virtual tables of `main`, R-tree excepted; the built-in functions that read only their arguments; the pragmas that describe the schema (`table_info`, `index_list` and the like) and a few that are read and never set (`user_version`, `page_count`, `data_version`) |
| `Dml` | `INSERT`, `UPDATE`, `DELETE` on tables that are not SQLite's own; savepoints |
| `DmlDdl` | `CREATE`, `DROP`, `ALTER` of tables, indexes, views and triggers; `REINDEX`, `ANALYZE`; writes to `sqlite_sequence` and the `sqlite_stat` tables |

No preset allows `ATTACH`, `DETACH` or `VACUUM` (which attaches the copy it
makes), a temporary object, a virtual table made or dropped, a pragma that
sets anything, `load_extension`, a function the host registered, or `BEGIN`,
`COMMIT` and `ROLLBACK`. The transaction of a pooled call is the library's:
it sets a flag around the statements it runs for itself and the authorizer
lets those through. So a refused statement fails like any other SQL error,
the transaction goes on, and the connection goes back to the pool. A statement
that is allowed can still have SQLite roll the transaction back when it fails:
see "A transaction that was rolled back" above.

Behind the authorizer a connection under a policy is set, after
`on_connect` ran, to what SQLite offers against SQL that is not trusted:
defensive mode (no write to a shadow table or to the schema table), trusted
schema off, nothing attachable (`SQLITE_LIMIT_ATTACHED` 0 and the two attach
switches off), extension loading off, no worker threads, one value of at most
64 MiB, and `query_only` under `ReadOnly`.

The authorizer is not asked about everything a schema uses, and the schema
may be one no statement under a policy could have written: an imported file
has its own, and a fork writes what it likes. SQLite gives the authorizer the
name of a virtual table and not that of its module, so a table declared with
`dbstat`, which reads the pages of the file, is a table like any other to it.
And SQLite resolves a `CHECK`, a generated column, and the expressions and the
`WHERE` of an index when it reads the schema, and asks nobody then. (A view, a
trigger and a `DEFAULT` it compiles with the statement that uses them, and
asks.) With trusted schema off it lets such an expression call only functions
marked innocuous, and eight of those are refused to a statement: `changes`,
`total_changes`, `sqlite_source_id`, `sqlite_compileoption_get`,
`sqlite_compileoption_used`, `fts5_source_id`, `fts5_locale` and
`fts5_insttoken`. So when a connection is opened under a policy, the module
and the eight functions are replaced on it by ones that fail with
`SQLITE_AUTH` and say what was refused (`ffi/conn.rs`):

| In the schema | Under a preset | On a fork |
|---|---|---|
| A table declared with `dbstat`, whatever its name | is not read | is read |
| A `CHECK` or an index that calls one of the eight | the table is read; a write that makes the call fails, and one the expression decides without it does not | is written |
| A generated column that calls one, which SQLite allows for `fts5_source_id` alone | a statement for which the call is made fails: a read of the column, and an `INSERT` into the table or an `UPDATE` of any of its columns, for which SQLite computes it whether it is stored or not. One that the expression decides without the call does not fail, except a read of a stored column, which always does. The other columns are read. A virtual column that has another column in its expression can also be read from an index that holds it, which makes no call | is read and written |

A function that `on_connect` registered under one of the eight names, with as
many arguments, is replaced as well: the policy refuses the name to a
statement whoever registered it, and a schema gets the same answer. Functions
of other names are left as the hook registered them, and SQLite lets a schema
call those marked innocuous. SQLite replaces no function while a statement is
running. The statements of a hook borrow the connection and end with it; if
one was leaked, the call fails with `SQLITE_BUSY` and runs nothing.

The module is replaced before `on_connect` runs, and once more after it, in
case the hook registered one of that name. SQLite keeps a table that was
opened, with its module, on the connection, so after the hook would be too
late for a table the hook used. A hook that opens or makes a table of `dbstat`
is therefore refused on a connection that will carry a policy, and if it
passes the error on, the call fails with it. `PRAGMA integrity_check` and
`quick_check` open every virtual table of the schema, and so does a query for
the columns of every table, so in a hook they fail too on a database that has
one of `dbstat`, as that query does in a call. A fork checks such a database.
To look for such tables after the hook, and have SQLite read the schema again
to close them, was tried and is worse: the look and the reading go by what the
hook left, a limit, a function, a progress handler or an authorizer, and fail
on databases that are otherwise served.

A policy answers for `main` alone. The SQL of a call can attach nothing and
make nothing temporary, and the rule for reads counts on there being neither,
because SQLite does not always say which database a table it asks about is
in. `on_connect` runs before the policy is in force, so when a connection is
opened for a pooled call under a policy the library looks at what the hook
left on it, once an authorizer the hook set is taken off. With a database attached, or a temporary table, view or trigger,
the call fails with `SQLITE_MISUSE` and the connection is closed. A fork
carries no policy and is opened as the hook leaves it.

A policy does not bound how long a statement runs. `Options::deadline`,
which is independent of the policy, does: the time one `apply` or
`read` has for its SQL, and a transaction from `begin`, on the clock and from
the moment the connection is handed out. A progress handler reads a clock
that is set then, and SQLite stops the statement that is running when the
time is up, with `SQLITE_INTERRUPT`. The handler does not look at the clock
while the library runs a statement of its own, so a commit or a rollback is
never what is stopped, and the connection goes back to the pool. A `Fork` has
no deadline. A `Snapshot::diff` has the same time for the whole call, as said
under "Db, Snapshot, Fork" above.

The deadline stops a statement that runs long, and is not a bound on the
call. SQLite calls the handler once every thousand instructions of a
prepared statement, counted over all of its runs, so a statement short
enough to end before it is asked completes after the time is up, and a call
made of short statements alone, a long script of them included, is not
stopped. Nor is an instruction that has begun. Most take next to no time, but
a function called on a long value (`replace`, `instr`) is one instruction, and
so is the step of a sort that puts its rows in order, and each can take
seconds. If the statement ends before SQLite asks again, it gives its answer.
The clock runs while the caller's own code does: that code is not stopped, and
the time it takes between two statements counts against the SQL that follows.

Neither bounds what a call writes. `Options::quota_pages`, which is
independent of both, does: how many 4 KiB pages the files of one
`apply`, one `read` or one transaction from `begin` may hold at one time
beyond the pages of its snapshot. A write that needs a page more fails with
`SQLITE_FULL`. The next section says what that counts.

`on_connect` can reach what SQLite keeps one of for each connection through
the raw handle, and on a pooled connection the library's comes after it: the
authorizer of a policy or of a page quota replaces one that the hook set, and
the progress handler of a deadline replaces the hook's.

Three things a policy refuses that a reader may want:

- An R-tree table under `ReadOnly`, because the module compiles the statements
  that write its index when a connection first uses the table.
- `PRAGMA integrity_check` and `quick_check`, which on a database with an FTS
  table run an `INSERT` of the module's.
- `ALTER TABLE .. ADD COLUMN` under `DmlDdl`, when the column has a `CHECK`, or
  is a generated one that is `NOT NULL`, or that is in a `STRICT` table and of a
  type other than `ANY`: SQLite checks the rows that are there with a
  `quick_check` of its own. A `CHECK` can be added after the column, with
  `ALTER TABLE .. ADD CONSTRAINT`.

### A page quota: what it counts, and what it does not

**What is counted.** The files of a call are the private copy it writes and
the nameless files SQLite opens for the connection: the temporary database,
a sort that does not fit in the sorter's memory, an intermediate result
that does not fit in its cache. A page is charged to the call when a file
allocates it, which is when a page of the snapshot is copied to be written
or a page is added to a file. It is charged once, however often it is
written afterwards, and is given back when its file is cut, closed, or, for
the private copy, pointed at the next snapshot. So what is bounded is the
peak of pages alive for the call, not how much it writes: a hundred updates
of the same rows hold the pages of those rows once.

The pages of the snapshot are not the call's, whoever keeps them alive. A
transaction from `begin` may outlive the snapshot it began on, and then its
private copy is all that holds those pages. They were never charged, and a
cut of the file cannot tell them from the ones that were: it gives back the
fewest pages it can have been charged for. The count is then never under
what the call allocated, and may stay over it until the call ends.

**Whose file it is.** SQLite opens a nameless file on the VFS of the
connection and does not say which connection it is for. A thread does not
say it either, because a transaction from `begin` may move between threads.
So a connection with a quota is opened on a VFS that only it uses: a copy
of the forklite VFS under a name of its own, whose `xOpen` gives every
nameless file the budget kept beside it (`BudgetedVfs`). Like the VFS it
copies, one of these is never freed. A connection that is closed gives its
VFS to the next one, so there are as many as there were connections with a
quota open at one time.

The files of a connection are not always written in turn. A trusted call
can give SQLite's sorter worker threads (`PRAGMA threads`; a policy sets
their limit to none), and each of them writes a run to a file of its own.
The budget is therefore behind a lock, held by a write from its look at the
room that is left until it has charged what it allocated, so that two files
cannot both take the last page.

**The refusal.** `xWrite` answers `SQLITE_FULL`, which SQLite reports for
the statement like any other error. It then undoes the statement, or the
whole transaction when it cannot undo less, and to do that it writes the
first contents of pages back to the file. Those writes need no room: a page
the file allocated is written in place, and for a page it never copied the
bytes written are the ones the snapshot holds, which the page table sees
and leaves shared. A rollback therefore does not fail for want of room.
What was refused is not in any snapshot: `apply` gives none when its
closure fails, and a commit that needs more than is left fails and keeps
nothing.

A statement meets the quota when its pages reach the file. With a small
page cache that is in the middle of the statement, as SQLite makes room.
With a cache that holds the whole transaction it is at the commit. A
transaction that is rolled back before any of its pages left the cache is
never refused, and never held a page.

**One count for a call.** The count starts when the connection is handed to
the call and ends with the call, so a transaction from `begin` has one
quota from its start to its commit or rollback, and a `read` has one for
all its statements. The next call starts from nothing: binding the
connection to its snapshot gives back what the call before held. An idle
connection that still holds pages is closed and not pooled. That happens
when a temporary table was written to its file and dropped, which leaves
the file open with the pages it had.

A call that finds no idle connection opens one, and the count starts
before the opening: the caller's `on_connect` runs in it, and what the hook
allocates is the call's. A hook that needs more than the quota fails the
call with `SQLITE_FULL`, every time, and such a call is counted among the
refused though it never had a connection. A hook that changes `temp_store`
fails the call with `SQLITE_MISUSE`: the count is of files, and what is
temporary would leave it. The setting is read again when a connection goes
back to the pool, and one that no longer says files is closed.

**Savepoints.** Each open savepoint keeps in SQLite's memory the first
contents of the pages changed since it, and nothing bounds how many are
nested: fifty of them, each rewriting 420 pages, held 84 MiB with the
database unchanged in size. Under a quota `SAVEPOINT`, `RELEASE` and
`ROLLBACK TO` are refused with `SQLITE_AUTH`, under every preset. With
`Policy::Trusted` the connection then has an authorizer that answers that
one question and allows everything else. The transaction of a call is the
library's and is not a savepoint.

**What is not counted.** The quota bounds pages the library keeps. It is
not a bound on the memory of the process. SQLite's own memory stays outside
it:

- the page cache of the connection, `cache_pages` pages;
- the cache of each temporary b-tree, the temporary database and every
  intermediate result, which holds 2,000 KiB before a page of it reaches
  its file: a temporary table of 1 MiB is never counted;
- the memory of the sorter, 250 pages or `cache_pages`, whichever is more:
  a sort that fits in it reaches no file;
- the journals, which hold the first contents of the pages a transaction
  and a statement changed. With no savepoints they hold no more pages than
  the transaction changed, which is the quota and the cache together. That
  is reasoning from how the pager works, and is not measured.

The nodes of the tree above the pages are not counted: one for every 32
pages, and the path to each. A file whose pages are smaller than 4 KiB can
pass the quota by one page, when it is cut in the middle of a page it
shares. And with `Policy::Trusted` the SQL of a call can set `temp_store`
back to memory, after which nothing temporary of that call is counted, and
can give the sorter worker threads: without a policy a quota bounds SQL
that does not try to get around it. The connection of such a call is
closed, so the call after it is counted as any other.

**What a caller sees.** `Stats` reports, for the pooled calls of a
database, the highest peak one call reached (`quota_peak_pages`), the pages
written, each counted every time (`quota_written_pages`), and the calls in
which a write was refused (`quota_refused`). The second is there to size a
quota from a workload. The quota does not read it. It counts what reached a
file: of a write that was refused, the pages before the one there was no
room for, and what the rollback after it wrote back.

Measured on a table of 4,000 rows in 269 pages (`tests/quota.rs`):

| Call | Peak of pages | Pages written |
|---|---:|---:|
| update of every row, committed | 268 | 268 |
| the same, rolled back, cache of 8 pages | 262 | 529 |
| the same, rolled back, cache of 256 pages | 39 | 306 |
| the same, rolled back, cache of 4,096 pages | 0 | 0 |
| sort of 3 MiB, cache of 8 or 256 pages | 738 | 741 |
| sort of 3 MiB, cache of 4,096 pages | 0 | 0 |
| index on two columns, cache of 8 pages | 517 | 641 |
| temporary table of 1 MiB | 0 | 0 |

## Testing

| Suite | What it checks |
|---|---|
| `tests/differential.rs` | random SQL against each fork and against a twin made by a real copy; 10,240 random steps in the long run. The SQL is that of `tests/common/mod.rs`, which the model tests run too: rows of every size up to several overflow pages, statements that fail halfway on a unique index, savepoints rolled back, changes of schema, and tables of three shapes (keyed by the rowid, stored by their key with no rowid, with no key), rows inserted under keys that were freed, `REPLACE`, large values replaced by others of their length, `DELETE` of a whole table, and triggers that write to other tables. A table is compared with its rowids where it has them. Removing either the cache invalidation or the clean-connection check makes it fail. One run is under the policy that allows the most, `DmlDdl`, and the long run takes one seed in seven a second time under it: every statement of that SQL is one the policy allows, so a script does under the policy what it does on a twin that has none, statement by statement. There the integrity check is made on a new connection, because a policy refuses it to a pooled call. With `hex` or the savepoints refused by the policy that run fails |
| `tests/model.rs` | random lists of the public operations against the same twins: `apply` that succeeds and that fails, `read` that writes and leaves its connection dirty, forks kept open with transactions left open on them, snapshots and forks of forks, `promote`, `compare_and_promote`, export and import, and transactions handed out by `Snapshot::begin`: kept open across other operations, ended by their own statements, committed, abandoned, and two at once on one snapshot that each change the schema, as two forks do too. A failure shrinks to the operations that cause it and its seed is recorded in `proptest-regressions/model.txt`. 256 cases, 16 in the quick verification |
| `tests/promotion.rs`, a snapshot of another database | whose hook, policy, deadline, quota, pool and counters hold, in both directions; 19 statements through schemas made with no policy, under every policy, against the same image imported; schemas with an equal cookie and other root pages; and random walks of three databases that promote each other, are written to and are dropped, against stock databases |
| `tests/model_concurrent.rs` | eight threads, each deriving children from shared snapshots through `apply` and through forks and checking them, and the parent again, against its own copy of a twin; the first turns all on one snapshot, with pools of 0, 1, 3 and 16 connections; then the same run on the library with a mechanism taken away, which has to fail. Runs under ThreadSanitizer in CI |
| `tests/faults.rs` | the cases of `tests/model.rs`, drawn from a fixed seed, on the library with one mechanism taken away at a time: the cache reset, the schema identity, the clean-connection check, the rowid reset, the unbinding of an idle connection, the `expected` of `compare_and_promote`, the new schema id after a schema change in `apply` and in a fork, the refusal to freeze a fork in a write transaction. Each must fail within a fixed number of cases, and with nothing taken away the same cases pass |
| `tests/cost.rs` | what operations cost, on counters and at two database sizes with the same bounds: a head, a clone and a fork allocate nothing; a read leaves nothing behind; a one-row step costs at most two pages and two paths of the page tree, a ten-row step eleven; a read 300 steps from the base reads the pages a read one step from it does; a thousand steps and reads open no connection, and neither do a thousand transactions that were handed out, committed or abandoned; a schema change opens one; a diff of a snapshot with itself, with a clone or with what a transaction that wrote nothing gave opens no connection and reads no page, and a diff of two snapshots that differ opens one and leaves nothing; a diff of two snapshots with most pages rewritten and no row changed is empty, and looks into the nodes of the page trees on the way to the first page and no other; a thousand live snapshots cost what they changed and nothing once dropped. With connections opened on every call, or left bound while idle, or with an abandoned transaction that is not rolled back, it fails. Needs the cargo feature `probe` |
| `tests/diff.rs` | `Snapshot::diff` on pairs of snapshots of random trees, a parent and its child and any two, against two things that do not share its code: the diff applied to a stock copy of the first snapshot's twin gives what the second's twin holds, schema and rows and rowids, and back; and the twins compared by `EXCEPT` in stock SQLite give the same rows and keys. The trees start from tables of the three shapes with rows and grow by the SQL of `tests/common/mod.rs`, with `VACUUM` now and then. Cases written by hand for what that SQL does not write: a value that changed type, case under a collation, or to `NULL`; names that need quotes; an object with the name SQLite has for a pragma; a column called `rowid`; a table that hides its rowid, which is refused. 64 trees in the long run |
| `tests/diff_narrow.rs` | `Snapshot::diff_narrow` against `Snapshot::diff`, as whole results with their refusals, in both orders, on a snapshot and its child and on any two of a tree. The trees are of tables of three shapes in databases of six page sizes and the three modes of auto-vacuum, half of them under a page quota, and grow by a value on overflow pages overwritten at its length, values that gain and lose overflow pages, ranges deleted, `REINDEX`, an index made and dropped, `VACUUM`, a column added, tables made and dropped. With a count of the tables read, so that a diff that always reads everything fails: by hand, a change in one table of five reads that table and no other; an index rebuilt, made or dropped reads none. Also by hand: a value changed on an overflow page alone; a table made again under its statement, at its root and at another; a table whose root auto-vacuum moved; two databases, two loads of one image, two page sizes and a `VACUUM`, where everything is read; a table or a view named `dbstat`, also one that lists the roots; a table too wide for a diff, which fails it unread; and a limit on the length of a value, where the two are not one answer and are held to what each gives. With the overflow pages left out of the map, the roots not compared, or a table left alone without its queries compiled, it fails. 64 trees in the long run, which is not a step of the verification yet |
| `tests/diff_wide.rs` | `Snapshot::diff` on tables as wide as SQLite makes them, where a condition with a term for each column is an expression deeper than SQLite prepares unless its terms are joined half with half: tables of 498 to 1999 columns with a rowid and with a key of one column, and of 496 to 1000 columns that are all in the key, each left alone while another table changes, then with a row inserted, one deleted, and two changed in the last column, in value and in type alone. The rows the diff has to give are written out, and the diff applied to a stock database that ran the statements of the first snapshot gives what one that ran those of the second holds, and back. A wide table that is new is given whole. Then narrow tables of every width up to 33, with a row for each column that differs from another in that column alone, and the same for the columns of a key, so that a condition wrong in one part gives a wrong answer. With the terms joined as a chain it fails from 499 columns and from a key of 497. The two things a diff does not answer are held to an error and to nothing left broken: a table whose key and columns are more than the 2000 values SQLite gives a row, a rowid with 2000 columns or 1001 columns all in the key, fails every diff that compares it with SQLite's `too many columns in result set`, after which the snapshots read and are written to as before and a diff that compares no such table answers; and text that is not UTF-8 fails a diff that has to give it, in a row or in a key, and no other. With such text read as replacement characters, or a query SQLite does not prepare taken for one with no rows, it fails |
| `tests/sandbox.rs` | the policy against a table of its own: every action code of the bundled `sqlite3.h`, every function and every pragma of the engine has a line, or the test fails; each statement of the table asks stock SQLite about the action its line names; each runs under every preset and is refused exactly where its line says, virtual tables, renames, triggers and tables of SQLite's own included. `apply` and `begin` work under every preset, and a statement that would commit, roll back or begin a transaction is refused in them; thirty-odd calls, refused ones among them, open one connection and discard none; the settings behind the authorizer are read back, also after an `on_connect` that unset them. With the authorizer taken away the table fails and the settings still stop a write under `ReadOnly` and an attach under every preset. Files made by stock SQLite, with tables declared with `dbstat` and with each function the policy keeps from a schema in each place that can call one, are refused in every call, on new and on reused connections, and work with no policy and on a fork; a hook is refused such a table too, whatever it does with it, and a schema that is longer, wider or deeper than the limits a hook sets, those SQLite recommends among them, is served; full-text search gives what it gives without a policy. With a deadline, a statement that never ends is stopped within its budget in `read`, `apply` and `begin`, the call that follows has its own time on the same connection, and two thousand rounds of calls with a budget of nothing lose no connection, which they do if the library's own statements are held to the clock. Every statement of the table runs again through `read`, `apply` and a transaction from `begin` that is committed, rolled back and dropped, beside a stock database that is given what the policy let through: what a call gives equals it, a refusal leaves no trace, the snapshot the calls were made on and the next pooled read of it do not change, and no connection is closed but that of a `read` that changed the file, whose schema has virtual tables, or left a savepoint open |
| `tests/quota.rs` | the page quota beside a stock SQLite database that is given the statements that succeeded and no other: the pages alive in the process, read from another thread while a call runs, never pass what was alive before plus the quota; a call that is refused keeps nothing, the snapshot it began on reads as before and passes the integrity check, and its connection is idle in the pool or was closed and counted; the calls after it read what the stock database holds. A transaction has one quota and the next call its own; four threads each have theirs; a sort on SQLite's worker threads stays within its quota; a sort and a temporary table are counted, and are in files only under a quota; what `on_connect` allocates is within the quota of the call, a hook that moves what is temporary to memory is refused, and a call that does loses its connection; savepoints are refused only under one. Sixteen seeded runs of random calls, quotas and cache sizes, a third of them under `Policy::DmlDdl`. The budget and the VFS of a connection have unit tests that call the callbacks without SQLite, eight threads writing to files of one budget among them, under Miri too |
| `tests/escape.rs` | a recorder in the place of every VFS of the platform, the default first, that opens, deletes and loads nothing and writes down what it was asked for. On a database with no policy an `ATTACH` or a `VACUUM INTO` through a VFS of the platform and the load of an extension are recorded; under every preset nothing is, for those and for every other way SQL has to a file or to code, on a connection whose `on_connect` turned extension loading on; and with no policy the library's own work, temporary files and `VACUUM` included, leaves the record empty. With the authorizer taken away the record stays empty under every preset as well, which it does not if extension loading is left as `on_connect` set it |
| `tests/two_copies.rs` | VFSes under the names that 0.1.1 and a budget had before, which know no file of this library, as another copy of the crate has them: registered before the first use of the library they are still found after it, and registered again after it the library still opens its connections, with a quota and without |
| `tests/schema_reuse.rs` | trees of branches whose schemas diverge, compared node by node with independent copies: statement results, schema rows, table contents, `PRAGMA integrity_check`; pools of 0, 1 and 16 |
| `tests/pool.rs`, `promotion.rs`, `stress.rs`, `leak.rs`, `smoke.rs` | pool rules, a call whose transaction was rolled back, by each cause and with a savepoint or a `BEGIN` after it or none, head promotion, 12-thread stress, live-object counters back to zero, also with a mark of each version left, API basics. In `smoke.rs` an exported file is held to `export_bytes`, byte for byte: at lengths around each power of two from 64 KiB to 2 MiB, whole pages and not; for a database with nothing in it and for one with pages that were never written; over a longer file, whose second name keeps what it held. A path that cannot be written gives the error a plain write gives, and one that ends in a separator is refused. An export to the name its temporary file will have, to that in capitals or to a short name of it is watched, and the destination is never there and unfinished. An export to the short name of a file leaves the long one, and sees its log. On Windows an export to a directory that lets files be made and not deleted leaves nothing. An export that fails partway, and a process killed during one, leave the old file whole; readers meanwhile find one whole image or the other; threads that export to one file leave one whole image and nothing beside it. Links, pipes, sockets, devices and read-only files are refused, and so is a path beside a log or a journal, where stock SQLite is shown not to read the image. What becomes of what a stock connection writes that has the file open is held in four journal modes, and in a transaction that is under way, and so is that it keeps its locks when its log stops the export. An export opens no connection and moves no counter of the pool. The deadline of a diff is held there too: two large snapshots that hold the same are stopped; wherever the time runs out the answer is whole or there is none; of two databases the smaller deadline holds; the SQL of `on_connect` is stopped and the time of its other code counts, and the next diff has its own time. With the depth of an expression limited to 10 by `on_connect`, a diff of tables analyzed too early gives the answer it gives without. A summary and a coverage are held to the diff there, over pairs of snapshots from trees grown by the SQL of `tests/common/mod.rs`, half of them with an FTS5 table: each count is the length of a list, and each reason is what the statements of the two snapshots say. By hand: what each kind of table is and why it is not compared, a virtual table without its module, a schema that says `TABLE`, which all four calls compare as any other; one with two rows for a table and one whose names are in other cases, at which a diff fails and names the table and the snapshot; an index that lacks a row, a name of 60,000 `_`, a diff that fails, and for each thing listed as outside every diff two snapshots that differ in it and have an empty diff. Of two databases: that a hook that writes writes to the first alone, in all four calls and both directions; that a collation of one name and two orders has that of the first, and one the first does not have ends the diff; what a coverage says of one hook, of two that are equal, of one alone and of none, and of one image; two page sizes, and two text encodings |
| unit tests in `db/replace.rs` | what no caller can bring about: a file that cannot be synced is not put in place; the first error is returned when removing the temporary file fails too; a name that is taken is left alone, and the tries end; the temporary file is never at the destination, whose name is that of the next one, or that in capitals, and has no second name, which `dir /x` shows on Windows; a file that has come to be at the destination, before the write or during it, is replaced with its own access; a rename that fails leaves the old file; where a directory lets nothing be deleted, nothing is written on Windows and an empty file stays on Unix; a journal or a log that appears while the file is written stops the export; the file that replaces another is private until it has the mode of that one, and its access list on Linux and Windows; a list that cannot be set, or is not the same when it is read back, ends the export before anything is written; without the group nobody may do more than before |
| unit tests in `ffi/access_list*.rs` | on Windows: a list is copied as it is, compared as text and byte for byte, in a directory that lets everybody in: entries that are inherited, from there and from elsewhere, or not; a list that inherits nothing, one with no entries, none at all, and one of 500 entries. A file made closed is opened by nobody, for any right. On Linux: the mode a list says, and the list without its group. In `smoke.rs` an export is held to the list `icacls` saves of the old file, to the attribute Python reads of it on Linux, and to what `ls -le` shows on macOS |
| unit tests in `diff.rs` | what a diff counts, row by row in the order of the answer and before the row is copied, and that the first row refused is the last one read; that the clock is looked at between two rows and between two tables, with a clock the test moves; that rows SQLite sorts are counted before the sort, for a key that goes both ways and for statistics that make it prefer another index; that a plan is taken to hold no rows exactly where SQLite counts no sort, for ten shapes of table under statistics that differ between the two snapshots and between a table and its index; that under all of these no query reads more rows by going through a table than one of the two has, runs more than three times the instructions it runs with no statistics, or has SQLite make an index of its own; that a schema whose rowids an authorizer refuses is compared and counted as any other; that rows of a schema which have one name are told apart by their statements, as text, as a blob and with bytes that are no UTF-8, and that a hash two statements share changes nothing; that rows a summary only counts, or a preview reads, are not sorted; that what a preview goes through two tables by keeps to the same bounds; and that a query is run, and its rows counted before a sort, where a limit on the length of a statement refuses the question for its plan; that all four calls end with the interrupt when one statement of them is stopped and none after it, at each place where SQLite asks whether to stop; and which failures are refusals |
| unit tests in `db.rs` | the copy of a database to a writer that refuses one write and takes those after it, which has to end there with that error, whichever write it is; and to one that takes fewer bytes than it is given, which has to get them all. These two also run under Miri. That a diff whose time is up when its connection is open is stopped in the attach, and one with nothing left to read before it gives its answer; and that two snapshots that share every page and are not of one length, made by hand because no SQL is known to make them, are not equal. That a whole diff runs less than twice the instructions it runs with no statistics, for four shapes of table analyzed too early, late, by hand or not at all in either snapshot. That with an authorizer on the connection which refuses the pragmas a diff has no need of, or the rowids of a schema, the answer is the one there is without, and that one which refuses every pragma, or `typeof`, refuses the diff. That a summary and a preview keep to the same bound on instructions, that a coverage runs as many over 5,000 rows as over 5, and a preview of a table whose first rows differ, but for a few hundred, as many over 8,000 as over 400; that all three need no more of an authorizer than a diff, and with `typeof` refused say so of the tables it is needed for. That all four run less than six times the instructions for four times the tables, or for four times the rows of the schema under one name. That a function which a generated column, a `CHECK` and an index call can be missing from either of two databases, and is not called. That a schema counts as one with no virtual table only when every row of it is seen to be something else: whatever SQLite writes for the other objects is, and an odd row, one that an authorizer hides or refuses, one longer than a limit of the connection and a schema with no row are not |
| `bench/tests/export_memory.rs` | what an export to a file allocates, counted by the allocator of the benchmarks: 512 KiB at one time at most, for a database of 1.6 MB and for one of 32 MB. With the image built first and then written, it fails |
| `bench/tests/import_memory.rs` | what an import of a file allocates, counted by the allocator of the benchmarks: the database and one part of the file at one time at most, for files of 4 MB and of 48 MB. With what was read held until the database is built, it fails. It counts a shrink as given back, which an allocator that copies does not do at once: a unit test in `db.rs` stands in for one, and holds the tree and that there is one copy. In `smoke.rs` a file is held to `import_bytes` of its bytes, the same database or the same error: for three page sizes, files that are sound, cut, longer than their database and damaged in the header. And images that end inside a page, with no length in the header, of all eight page sizes: each is exported as it came until it is written to, and after each of six writes, by `apply`, by a fork and by a transaction from `begin`, the export is imported again and has the rows, the schema and the integrity check of stock SQLite on the same image with zeros for what it lacks. And commits that a quota refuses without a journal, for each quota below 60 pages and four page sizes, on a new database and on an image that ends inside a page: there is all of it or no snapshot |
| unit tests in `page_table.rs` | the tree against a plain vector model, with every page whose bytes differ between two files among the pages `changed_pages` lists; whether two tables share every page, and how many pages of one the other does not, against that list; how many nodes each of the three looks into, counted; that two marks are equal where `ptr_eq` is true, in trees of every height, and that one of a version that is gone, or was written over by the one table that had it, is equal to no later one; also run under Miri, the random cases fewer and shorter there |
| `tests/page_table_model.rs` | the page table against a model that stores only the pages that exist and counts who holds each: offsets up to the 512 GiB limit and past it, the sizes at which the tree gains a level, `live_pages` and `stats` after every operation, the counters falling by what `stats` said when a table is dropped, `ptr_eq`, `changed_pages` of every two tables against the pages the two models do not share, an emptied file that keeps only its root, reads into a buffer that is not zero |
| unit tests in `ffi/conn.rs` | what a policy replaces on a connection, beside functions that `on_connect` registered: those of other names stay, one of the eight names is the policy's in a database of any encoding; an authorizer, a progress handler and functions the hook set, some under names of SQLite's, have no say in how the policy is put on, and a module it registered as `dbstat` is replaced; and a connection on which a statement still runs is not handed out |
| unit tests in `ffi/vfs.rs` | every callback of the VFS called the way SQLite calls it, on a buffer the size of its file handle and with no SQLite: open by name and without one, names nobody published, reads past the end, negative amounts, truncation, lock levels, the forged version read, close twice, the callbacks that forward to the platform's VFS. Run under Miri, whose leak check holds `xClose` to releasing what `xOpen` took |
| unit tests in `ffi/host.rs` and `db/host.rs` | the entry point on a table of functions as SQLite passes it and on ones it cannot use, a VFS registered once; a snapshot in a transaction, after it, in the exclusive locking mode and after a close, one connection at a time, a name that was taken back. With the bundled SQLite in the place of the other: `python/tests/test_stdlib.py` has the real one, and compares random work with the same module on `:memory:` |
| README examples | compiled and run as documentation tests |
| `examples/candidates.rs`, `examples/fixtures.rs`, `examples/game.rs` | the tests inside the three examples: which migration passes and why, wrong migrations of eight kinds rejected, a default that changes what a table accepts, schemas that stay apart, tests that commit in parallel from one preloaded database, two hundred futures of a game held to stock SQLite on one thread and on several, and a choice played again on a head that moved, once and while it keeps moving, and a turn played where its character is dead or its target gone |

All of these pass on Linux and Windows in CI. On macOS they run once a week
and not for a pull request. CI also runs the suite
under AddressSanitizer, the multi-threaded tests under ThreadSanitizer and
the library's unit tests under Miri: the page table and the callbacks of the
VFS. Miri cannot run SQLite, so what it sees of the `unsafe` code is those
callbacks called directly; the wrappers in `ffi/conn.rs`, with the callbacks
a policy registers there, and the registration of the VFS call into SQLite and
are left to AddressSanitizer.
The modules of `ffi/` that call the system are seen by less. On Linux the four
blocks of `ffi/access_list_linux.rs` run under AddressSanitizer with the suite;
Miri runs what the module works out by itself, and none of the calls. On
Windows neither runs: the tests and a reading are all there is of the four
blocks of `ffi/access_list.rs` and the one of `ffi/open_file.rs`. On macOS the
six of `ffi/access_list_macos.rs` have a test in `smoke.rs`, which CI runs
once a week. The weekly wheel exports over files there that have no list,
which reaches the one that asks for a list and no other.
The sanitizers cover the Rust side only: SQLite is C and is not instrumented. The variant matrix of
[correctness.md](correctness.md) is compared with its record by the test suite, in CI as
anywhere else. The benchmarks are not part of CI; they were run on Windows and on Linux.

### A statement under a policy: what is held, and what is not

Three questions about a statement that a policy refuses, or that fails under
one, and what the tests answer to each.

**Is it refused, and by name?**

- Held: the 33 action codes of the header and 49 more statements run under
  each preset through `read`, and each runs or fails with SQLite's refusal
  (`SQLITE_AUTH`, or "not authorized to use function") exactly where its
  line says (`sandbox.rs`). The same lines run through `apply` and on a
  transaction from `begin`: one that is not allowed fails there with the
  refusal, or with the error, code and words, that stock SQLite gives the
  same statement inside a transaction, as it does to `VACUUM`. Every function and every pragma of
  the engine is compiled under each preset and is allowed or refused as its
  list says. The ways SQL has to a file or to code are refused by name in
  `read`, fail in `apply` and `begin`, and reach nothing (`escape.rs`).
- Not held: the statements are written by hand. Nothing generates SQL to
  look for one that gets past the table. No test registers a module of
  another name in `on_connect` to see that it is left alone.
- Held, for a schema made elsewhere: a table declared with `dbstat` is
  refused under every name, preset and pool size, and to `on_connect`, and
  each of the eight functions in each place a schema can
  hold an expression (`sandbox.rs`). A function the hook registered is refused
  to a statement, and in a `CHECK` it is called as before unless it has one of
  the eight names (`ffi/conn.rs`). The lists of functions and modules are
  compared with what the bundled engine has.
- Not held: an engine built with other options. SQLite's functions of
  mathematics are innocuous too and are refused to a statement, but they read
  only their arguments and are left to a schema.

**Is the snapshot the call was made on still what it was?**

- Held: after each of those lines in each of the three calls, the snapshot
  is read on a new connection and holds what a stock database made from the
  same statements holds: the rows of the schema and of every table, those a
  module keeps for itself included, with their rowids; and it passes the
  integrity check (`sandbox.rs`). What an `apply` or a committed transaction
  gives is compared the same way with the stock database after the
  statements the policy let through, so a refused statement leaves no
  trace, and a transaction goes on after one. Trees of snapshots made under
  `DmlDdl` by random scripts equal their twins (`differential.rs`).
- Not held as closely: after a statement the deadline stopped, only the
  number of rows of one table is compared. The integrity check is never made
  on the pooled connection under a policy, which refuses it.

**What becomes of the connection?**

- Held: the pooled read that follows each call shows the three plain tables
  of the fixture as the stock database has them. The fixture has virtual
  tables, so a change of a row counts as a change of the schema does. After a
  call that left the file as it was, that read is on the connection the call
  gave back, which is where a transaction left open or a page left in a cache
  would show: the counters of the pool say it opened none and reused one. An
  `apply` or a committed transaction that changed the file gives its
  connection back for the snapshot it made. That snapshot is then read
  through the pool, on that connection by the same counters, and holds what
  the stock database holds. A refusal in `read`, `apply` or `begin`, a
  transaction rolled back or dropped, and a statement stopped by the deadline
  (on the fixture without its virtual tables) cost no connection: the
  counters of the pool say one was opened and none closed. With a transaction
  that is abandoned and not rolled back, or a connection counted as clean
  while one is open, these fail.
- Two things do cost a connection, and the test names them from what the
  statement does on a fork. A `read` has no transaction of the library's
  around it. One whose SQL changed the file, or left a savepoint open, gives
  back a connection that is closed and not reused. `Dml` allows both. In a
  database with no virtual table a changed row costs nothing, and only a
  changed schema does, which takes `DmlDdl`. Nothing of the call is kept
  either way; the next call opens a connection.
- Not held: that next read compares three tables and not the whole
  database, because the preset that only reads cannot read every table of
  the fixture. No test runs a policy under a schema identity other than the
  default one.
