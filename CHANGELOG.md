# Changelog

Versions follow [semantic versioning](https://semver.org). Before 1.0, a
minor version may break the API. `rusqlite` types appear in the API, so
moving to a new major version of `rusqlite` counts as a breaking change. A new
field of `Options` does not: write `Options { pool_size: 4,
..Options::default() }`, which keeps compiling when a field is added.

## Unreleased

- A new field of `Options` is no longer announced as a breaking change, as the
  three of 0.2.0 were. The documentation of `Options` says so. Nothing changes
  for a literal that ends in `..Options::default()`.
- `Snapshot::size_bytes`, `Snapshot::sqlite_page_size` and
  `Snapshot::pages_not_shared_with` are part of the stable API and in the
  documentation. They were in 0.2.0, hidden, and are as they were.
  `Snapshot::mark` stays hidden: it is there for the Python package.
- `Options::policy` with `Policy`, `Options::deadline`, `Options::quota_pages`
  and the three `quota_*` fields of `Stats` are part of the stable API and in
  the documentation, and do what they did in 0.2.0. Of a preset of `Policy` its
  name, its purpose and the order of the presets are stable. What it allows may
  grow in a minor release, and shrink in any release to close a hole.
- `Snapshot::begin` and `OpenTransaction` are part of the stable API and in the
  documentation, in another shape than the hidden one of 0.2.0.
  `OpenTransaction::commit` and `rollback` take the transaction, where they
  borrowed it, so to commit twice or to use one that has ended does not compile.
  `OpenTransaction::conn` gives the connection, where it gave an `Option`: take
  the `unwrap` out.
- `Snapshot::diff`, `diff_summary`, `diff_preview` and `diff_coverage` are part
  of the stable API and in the documentation, with the types they answer with.
  A table with a rowid is compared by its rowid, also when it declares another
  primary key, as in 0.2.0. `Snapshot::diff_counting` stays hidden: it is there
  for the Python package.
- The rows of a preview have names for their parts, which the hidden shape of
  0.2.0 had not. A row of a table is a `PreviewRow` with `key` and `values`,
  where it was a tuple, and one of the schema a `PreviewSchemaRow` with `kind`,
  `name`, `table` and `sql`, where it was a list. `PreviewLimits` can be written
  as `PreviewLimits { max_rows: 10, ..PreviewLimits::default() }`; as with
  `Options`, a new field of it is not a breaking change.
- The Python package has `forklite.stdlib`, provisional. `StdlibFork` opens a
  branch of a snapshot as a connection of Python's own `sqlite3`, so code that
  takes one, such as SQLAlchemy, works on a branch without a copy of the
  database. A branch has one connection at a time, and that `sqlite3` has to
  be able to load extensions.

## 0.2.0 (2026-12-28)

**Who has to act:** whoever used 0.1.0 or 0.1.1 on a database with an FTS5
table that has `secure-delete` set, also if another program set it before the
import. An upgrade does not repair what those two did to it. The first item
says how to tell and what to do. What can stop code written for 0.1 from
compiling or from working is marked **Breaking**.

- **In 0.1.0 and 0.1.1 an FTS5 table could be damaged, give wrong rows, or
  keep words that were deleted.** `apply` and `read` reuse connections, and a
  reused one could work on one branch with the settings that FTS5 had read on
  another.

  *Are you affected?* Yes, if `secure-delete` was set on an FTS5 table, by you
  or in the file you imported, before you branched or after, unless `pool_size`
  was 0. It took two branches that had changed the settings of the table as
  often, but not in the same way, and the first delete under `secure-delete`
  counts as a change. Then:
  - An `apply` that deleted or updated rows could damage the index, also with
    the `'delete'` command of external content and contentless tables.
  - A search from the last row to the first (`ORDER BY rowid DESC`,
    `max(rowid)`) could return a row 0 that does not exist, miss rows, or fail
    with `fts5: corruption found`, on a damaged index and on a sound one.
  - A deleted word could stay in the index, as if `secure-delete` were off,
    and in every file exported since.

  With `secure-delete` or without, there were two lesser effects: a search
  could be sorted by the `rank` set on another branch, and
  `PRAGMA integrity_check` in a `read` could report damage that is not there.

  *How do you tell?* `PRAGMA integrity_check` on a fork or on an exported file
  finds a damaged index, with SQLite 3.44.0 or later. With an older one run
  `INSERT INTO ft(ft) VALUES('integrity-check')`, with the name of the table
  for `ft`, which fails if the index is damaged. No check shows a word that
  stayed or a wrong answer that was given.

  *What do you do?* On a fork of each snapshot you keep, run
  `INSERT INTO ft(ft) VALUES('rebuild')` for each such table. It builds the
  index again from the rows of the table, or of its external content, which
  repairs it and takes the deleted words out of it. A contentless table cannot
  be rebuilt: there `'optimize'` takes the words out, and a damaged one has to
  be emptied with `'delete-all'` and filled again.

  *Must the words be gone from the bytes of the file too?* They can still be
  in its free space, where no query finds them. `VACUUM` takes them out, but
  it can break a sound database: it may give new rowids to any table without
  an `INTEGER PRIMARY KEY`, and `PRAGMA integrity_check` still says `ok`. So
  look first at what goes by the rowids of such a table:
  - Anything but FTS5 tables with external content, such as a contentless
    table, an ordinary FTS5 table you join by rowid, a column or your program:
    do not run `VACUUM`.
  - Only FTS5 tables with external content: run `VACUUM`, and then `'rebuild'`
    on every one of them, also on those you had rebuilt.
  - Nothing: run `VACUUM`.

  Then take the snapshot, and replace what you exported. What a program wrote
  from a wrong answer stays as it is.
- **Breaking:** `apply` could return `Ok` with a snapshot that lacked some of
  what its closure wrote, in 0.1.0 and 0.1.1. SQLite rolls back the whole
  transaction, and not one statement, for `INSERT OR ROLLBACK`, a trigger with
  `RAISE(ROLLBACK)`, a write that is interrupted, and at times a value that is
  too long or a lack of room or memory. If the closure passed over that error
  and then ran a `SAVEPOINT` or a `BEGIN`, the call succeeded without what was
  written before the error. It now fails with `SQLITE_ABORT_ROLLBACK` and keeps
  nothing. So does a closure that runs `ROLLBACK; BEGIN` once a statement that
  writes has begun, which used to work: return an error from the closure and
  call `apply` again. A closure that commits its own writes goes on as before.
  The rollback is still not seen under `PRAGMA locking_mode=EXCLUSIVE`, which
  `Options::on_connect` can set, nor, if the closure then runs a `BEGIN`, with
  `Options::quota_pages` and no policy.
- Two copies of `forklite` in one program, such as 0.1.1 and this version
  through two dependencies, no longer disturb each other. Both would have
  registered their SQLite VFS as `forklite`, and the copy used first could then
  open no new connection, or in a race opened a database of the other. Each
  copy now has a name of its own, which may differ from one run to the next.
  0.1.1 does not have to change.
- With a virtual table of any module in the schema, a pooled connection now
  goes from a snapshot only to the child it made, and a `read` that wrote
  closes its connection. Many calls on siblings of one base therefore open a
  connection each: `apply` after `apply` on one base took about 0.35 ms with
  20 tables in the schema and 1.3 ms with 200, where it took 12 µs. With no
  virtual table, pooled calls are served as before, but `Fork::snapshot` may
  read the schema to see that there is none: once for each schema of a fork,
  unless the last fork that looked had the same one. That took about 10 µs
  with 20 tables and 50 µs with 200, for a call that took less than 1 µs.
- The page cache of a reused connection is purged with
  `SQLITE_FCNTL_RESET_CACHE`, which SQLite documents, in place of a forged
  read of the file's change counter, which relied on how the pager is
  written. Both pass the same tests. If SQLite does not answer the call
  with `SQLITE_OK`, the connection is closed and the caller gets the error.
- The name a connection's file is opened under can be opened once. Before,
  a second open of it during the first, by an `ATTACH` in SQL running on
  another thread, put two connections on one file.
- **Breaking:** `Error` has a new variant, `UnsupportedSqlite`, and is now
  `#[non_exhaustive]`, so a `match` on it needs a wildcard arm. Creating a
  database fails with the new variant when the SQLite linked into the process
  is not a version this release was tested with (every patch release of
  3.55). The bundled SQLite is one of them; a system SQLite or a later
  `libsqlite3-sys` may not be.
- **Breaking:** `Options` has three new fields, `policy`, `deadline` and
  `quota_pages`, so a literal that names every field no longer compiles
  (`E0063`). Write `Options { pool_size: 4, ..Options::default() }`, which
  keeps compiling when a field is added. The three fields are hidden from
  the documentation and not part of the stable API yet: `policy` says what
  the SQL of `Snapshot::apply` and `Snapshot::read` may do, for a program
  that runs SQL it did not write, `deadline` stops a statement of theirs
  that runs long, and `quota_pages` bounds the pages their files hold
  beyond the snapshot. The defaults ask nothing, stop nothing and bound
  nothing.
- A policy also holds for what the schema of an imported file, or one
  written on a fork, uses without SQLite asking about it. A table declared
  with the module `dbstat` is refused under any name. So is a `CHECK`, a
  generated column or an index that calls one of eight functions the policy
  refuses to a statement, `total_changes` and `changes` among them, when a
  statement evaluates it: such a table takes no row under a preset for which
  the call is made. The error is `SQLITE_AUTH`, or `SQLITE_ERROR` where
  such a column is stored and read, and names what was refused. A query for
  the columns of every table fails on a database with a table of `dbstat`.
  `Options::on_connect` cannot open a table of `dbstat` either on a connection
  that will carry a policy, and a `PRAGMA integrity_check` opens every virtual
  table of the database: a hook that passes that error on fails every call. A
  fork, and a database with no policy, read and write both as before.
- With `Options::quota_pages` set, a write of a pooled call that needs a
  page more than the quota fails with SQLite's `SQLITE_FULL`, and a call that
  ends in that error keeps nothing. The pooled connections of such a database
  keep what is temporary in files of the library (`temp_store=FILE`), where it
  is counted, and refuse `SAVEPOINT`. `Options::on_connect` runs within the
  quota of the call a connection is opened for, and a hook that changes
  `temp_store` fails that call with `SQLITE_MISUSE`. `Stats` has three
  hidden fields that say what the calls did with their quota:
  `quota_peak_pages`, `quota_written_pages` and `quota_refused`. Without a
  quota nothing changes.
- **Breaking:** `Stats` and `ForkStats` are now `#[non_exhaustive]`: they can
  be read field by field, and cannot be built or matched in full outside the
  crate. A pattern that names their fields needs a `..` at its end.
- The module `page_table`, with `PageTable`, is internal. It was in the
  documentation of 0.1.0 and 0.1.1 as if it were part of the API, and is now
  hidden from it. It can still be called, because the tests of the repository
  and the Python package do so, but semantic versioning no longer covers it:
  any release may change or remove what is in it, without an entry here.
- **Breaking:** the cargo feature `experimental` is now called
  `internal-test-variants`, and there is no alias: a manifest that names the
  old one no longer resolves. Take it out of yours: no application should turn
  it on under either name. It is for the tests and benchmarks of the
  repository, and lets options and environment variables select mechanisms
  that are incorrect on purpose and switch off the check of the SQLite
  version. What the README calls experimental needs no feature.
- `Stats` has three new fields that say what the connection pool of a
  database did: `pool_opened`, `pool_reused` and `pool_discarded`.
- `Snapshot::page_count` reads the count from the size of the database.
  It went through the walk that counts what a table holds alone, which on
  a snapshot that shares nothing visits every page. The number returned is
  the same.
- `Snapshot::size_bytes` is the exact length of the database in bytes, and
  `Snapshot::sqlite_page_size` the size SQLite gave its pages, read from
  the header: `None` for a database nothing was written to, and
  `Error::InvalidImage` when the header gives a size that is none SQLite
  takes, as that of a damaged image that was imported can.
  `Snapshot::page_count` still counts units of 4 KiB. Both are hidden from
  the documentation and not part of the stable API yet.
- `Snapshot::diff` says what differs between two snapshots: the rows of
  the schema, and for each table the rows inserted, deleted and updated,
  by rowid or, for a table without one, by primary key. Two snapshots
  that share every page are known to be equal without asking SQLite. It
  is hidden from the documentation and not part of the stable API yet.
- `Snapshot::diff` has the `Options::deadline` of its database as the time
  of the whole call, the opening of its connection included, and fails with
  `SQLITE_INTERRUPT` and no part of the answer when it is up.
  `Snapshot::diff_counting`, hidden as well, is the same call for a caller
  that bounds the size of the answer: it is told of each row before the row
  is copied, and can end the call. The Python package holds `diff` to
  `max_rows` and `max_bytes` with it.
- An interrupt ends a `Snapshot::diff` whenever it comes, through a handle that
  `on_connect` kept. The same holds for the summary, the coverage and the
  preview, which are named below.
- `Snapshot::diff` leaves no table out in silence for what its schema says. In
  an image whose schema was written to by hand a row can have the type `TABLE`,
  which SQLite takes: that table is compared. A table can have two rows there,
  of which SQLite takes the one it reads first: a diff that would have to read
  such a table fails with `SQLITE_ERROR` and says so. The summary, the coverage
  and the preview say of the first that it is compared and of the second that
  it is `Unknown`. The same error comes, in any schema, where an authorizer
  that `on_connect` left hides the tables from their list by the answer
  `Ignore`.
- `Snapshot::diff_summary` counts the rows `diff` would list, table by
  table, and keeps none. It lists each table it did not compare with the
  reason, a virtual table and its shadow tables among them, and is then not
  empty. `Snapshot::diff_coverage` says which tables `diff` compares, what
  each of them is, and what no diff looks at, and reads no row of a table.
  Both are hidden from the documentation, with their types, and not part of
  the stable API yet.
- `Snapshot::diff_preview` gives the first rows that differ, up to a limit of
  rows for the whole and for each table and one of bytes, and says of each
  table whether it was compared to its end. It reads a table no further than it
  has to for them. A text or a blob that finds no room is cut and told as cut.
  It is hidden from the documentation, with its types, and not part of the
  stable API yet.
- A diff between snapshots of two databases goes by the `Options::on_connect`
  of the first, so that a diff and the one the other way round need not mirror
  each other. `DiffCoverage::same_on_connect` says whether the two go by one
  hook, and is hidden as `DiffCoverage` is.
- `Snapshot::mark` and `Snapshot::pages_not_shared_with` are there for the
  Python package. Both are hidden from the documentation and not part of the
  stable API.
- **Breaking:** `Error` has a new variant, `MainReplaced`. `Fork::snapshot`,
  `Fork::into_snapshot` and `Fork::fork` return it when the `main` database
  of the fork's connection was replaced, which `Connection::deserialize`
  does. They used to succeed with the state the fork had before, which the
  connection no longer showed. `Db::import_bytes` loads an image, and the
  backup API copies a database into a fork.
- `Db::import_file` gives back what it read of the file while it builds the
  database from it. It held both whole, so an import took twice the memory of
  the database it returned, and now takes about a sixteenth more, or 1 MiB
  more when that is larger. An import takes a few percent longer. With a
  global allocator that cannot shrink a block where it is, it takes twice
  the memory, as before, and up to half as long again, measured with a
  simulated one.
- **Breaking:** `Db::import_bytes` and `Db::import_file` refuse an image
  shorter than its header says, with `Error::InvalidImage`. Such an image used
  to load. SQLite reads the bytes a short file does not have as zeros: with a
  page missing the first query failed, and with a few bytes missing queries
  returned rows that were not the ones stored. Copy the database again, whole.
- **Breaking:** a state is not made a snapshot any more when its header is
  missing, says WAL mode, or counts more pages than there are, for nothing could
  open that snapshot. `Fork::snapshot`, `Fork::into_snapshot` and `Fork::fork`
  fail with `Error::InvalidImage`, whose text says what to do, and so does an
  `apply` whose closure ended its transaction and left such a database. They
  used to succeed, and the first read of the snapshot failed. Five things are
  known to leave a database so: a rollback with `PRAGMA journal_mode=OFF` where
  nothing was written before; a commit that a page quota refused part way, in
  the same mode; in an image whose header had a wrong count that SQLite did not
  go by, a `ROLLBACK TO` the savepoint that began the transaction, after which
  SQLite goes by it; `PRAGMA journal_mode=WAL` in the exclusive locking mode;
  and the backup API with a source in WAL mode. A program that only exported the
  snapshot of such a copy, for stock SQLite to read, has to take the source out
  of WAL mode first. Other damage that a missing journal does is still not
  noticed: see `Fork::snapshot`.
- An imported image that ends inside its last page, and whose header has no
  length SQLite goes by, as that of an old file, can be exported and imported
  again after a write. The write gives the header a length, and the snapshot
  now has the rest of the page, as the zeros a connection of the library reads
  there. The export used to be shorter than its header says, which an import
  refuses. The same holds for an image with a few bytes after its last page,
  which are a whole page from the first write on. Until something is written
  the export is the image as it was, byte for byte.
- If the end of such an image was cut off and was not zeros, nothing says so:
  see `Db::import_bytes`.
- `Snapshot::export_file` copies the database to the file 256 KiB at a time.
  It built the whole image in memory and then wrote it, so an export took as
  much memory again as the database has. The file is the same.
- **Breaking:** `Snapshot::export_file` replaces the file at its path whole
  or not at all. It wrote over the file that was there, so an error or the
  end of the process part-way left it cut. It now writes a temporary file in
  the same directory, syncs it and renames it to the path. The signature and
  the error type are the same. What a caller can notice:
  - An export takes longer, by the time the disk takes to sync the file. It
    fails on a volume that cannot sync one, as without `F_FULLFSYNC` on macOS
    or without `fsync` on Linux.
  - The directory must let the process make a file and delete it, and have
    room for both files. One that lets files be made and not deleted, as a
    directory for backups can be, worked for a plain write and no longer
    does. On Windows the export fails there before anything is written and
    leaves nothing. On Unix it fails at the rename and leaves an empty file.
    So it does on macOS over a file whose access list denies deleting it, as
    an entry `everyone deny delete` does to all but root.
  - A file named `fork<four digits>.tmp` can stay in the directory: that one,
    one of a process that was killed, and on Windows one of an export that
    failed while another program, such as a scanner, had it open.
  - In a sticky directory such as `/tmp` a file of another user cannot be
    exported over, even one the process may write.
  - A symbolic link is refused, and on Windows a junction. The export used
    to write to what the link names.
  - A path that ends in a separator is refused, as a plain write refuses it.
  - On Windows a file with a `~` in its name, such as `app.db~`, is refused on
    a volume that does not tell the names of its files, because it could be
    the short name of another.
  - A device or a pipe is refused. To write to `/dev/stdout`, write what
    `Snapshot::export_bytes` returns.
  - A single file mounted into a container (`docker -v file:file`) cannot be
    renamed over, so every export to it fails. Mount its directory, or write
    what `export_bytes` returns. An alternate stream of a file on Windows,
    `out.db:stream`, fails too.
  - A path with a `-wal` file beside it is refused, and one with a
    `-journal` file that is not empty, because SQLite could apply them to
    the new file. The export used to succeed, and the next reader could find
    the old database there, or a corrupt one. The journal that
    `journal_mode=PERSIST` keeps has to be deleted first.
  - A second name of the old file, a hard link, keeps the old contents. It
    used to show the new ones.
  - On Unix the new file has the mode of the old one, and its owner and
    group where the process may give them. Where it may not give the group,
    the group gets no access, and the others no more than the group had. A
    process that may give the owner and not set the mode after that, as with
    `CAP_CHOWN` and without `CAP_FOWNER`, can no longer export over a file of
    another user, unless its mode is `0600`.
  - On Linux, macOS and Windows the new file has the access list of the old
    one, or the export fails. It fails on Linux for a file on a server, over
    NFS or SMB, whose list the server does not give the new file by itself,
    and on macOS if the directory gives new files entries, unless they are the
    whole list of the old file. On other systems, such as FreeBSD, the list is
    lost and nothing says so: the group may then read what the list kept from
    it.
  - On Unix the new file does not have other attributes of the old one, such
    as the label of SELinux, and on Windows not its owner, its audit entries,
    its integrity label, its alternate streams or attributes such as hidden or
    encrypted. On Windows a file the process may write but not delete is
    refused.
  - Of several exports to one path at the same time, one can fail on Windows
    with "Access is denied", and succeeds when it is tried again. It was seen
    3 times in 12,000 exports.
  - Over a file that another program has open, the export used to write. On
    Windows it now fails unless the file is shared for writing and deletion,
    which SQLite does not do; if it is, the export replaces it, and a lock on
    it no longer makes the export fail. On Unix it succeeds, and the other
    program still has the old file. What an SQLite connection writes there
    next fails, or with `journal_mode=MEMORY` or `OFF` is lost without an
    error; in WAL mode its log is beside the new file.

  That the file outlives a loss of power is not promised. `Snapshot.save` of
  the Python package does the same.
- `Snapshot::begin` opens a transaction on a pooled connection and hands it
  out as an `OpenTransaction`, for a caller that cannot give `apply` a
  closure. Both are hidden from the documentation and are not part of the
  stable API.
- Tests: every cell of the variant matrix is compared with its record on each
  run, and the long differential run takes its first seed from
  `FORKLITE_FIRST_SEED`.
- CI: every week, the long differential run on new seeds, and the tests on
  the newest SQLite `cargo update` reaches and on SQLite's trunk.

### The Python package, 0.2.0 (alpha)

The first release of `forklite` on PyPI, a binding to the crate 0.2.0. It is
alpha: a name may still change in any 0.x version.

- `Database`, `Snapshot`, `Transaction` and `Fork`. The SQL of a `Snapshot` and
  of a `Transaction` is held to a policy and to limits on what a statement
  returns, which are on by default, and to a deadline and a page quota when they
  are given. A `Fork` is under none of these.
- What differs between two snapshots, as rows, counts or the first rows.
- `forklite.env`: episodes over one base, for evaluating a program that writes
  SQL.
- Provisional: `forklite.testing`, `forklite.pytest_plugin` and
  `forklite.catalog`.
- Wheels for CPython 3.11 or newer, but not for its free-threaded build, on
  Linux x86-64 and arm64 (glibc 2.28 or newer), Windows x86-64 and macOS arm64,
  and a source distribution.

[python/README.md](python/README.md) is its documentation.

## 0.1.1

The library is the same as in 0.1.0. This version brings the new examples
and the README that describes them to crates.io and docs.rs.

- Examples `candidates` (candidate migrations tried on branches of one
  database) and `fixtures` (tests that commit, from one preloaded
  database). Both carry tests that `cargo test` runs.
- Benchmark: a `replay` engine that keeps decisions instead of states and
  rebuilds a state by rolling back and repeating writes, measured against
  forklite on the same searches, and a `verify` command that reads the
  states of an engine back during a search. No change to the library.

## 0.1.0

First release. A research prototype: everything lives in memory.

- `Db`, `Snapshot` and `Fork`: copy-on-write versions of an in-memory SQLite
  database. `Snapshot::fork` opens a writable branch without copying data,
  `Snapshot::apply` runs a closure on a branch and returns the new snapshot,
  `Snapshot::read` queries a snapshot, `Db::promote` and
  `Db::compare_and_promote` move the head.
- A pool of connections that are pointed at one snapshot after another. A
  connection keeps its parsed schema only while the snapshots it serves
  share a schema lineage.
- `Options`: page cache size, lookaside, pool size, and `on_connect` to
  register functions, collations or pragmas on every connection.
- `Db::import_file`, `Db::import_bytes`, `Snapshot::export_file` and
  `Snapshot::export_bytes` to move a database in and out as a plain SQLite
  file image.
- `Db::stats` and `Fork::stats` to see how many pages the process holds and
  how many a fork owns alone.
- SQLite 3.55.0, bundled through `rusqlite` 0.44, which is re-exported as
  `forklite::rusqlite`.
