# Benchmarks

Measured on 2026-12-20 on one computer (AMD Ryzen 5 5600X, 32 GB), under
Windows 11 and again under Linux, but for the sections
[measured from Python](#measured-from-python-tests-diffs-states-and-memory) and
on [a game](#a-game-that-looks-ahead), whose records have their own date and
version, and the game its own computer. The tables are the Windows run unless
they say otherwise; ["The same matrix on Linux"](#the-same-matrix-on-linux)
compares the two. Absolute figures will not transfer to another machine.
What the README calls a *step* is an *expansion* here, and throughput is in
nodes (expansions) per second.
Contents:

- What it costs: [tree search](#tree-search),
  [replay instead of states](#keeping-decisions-instead-of-states),
  [threads](#scaling-across-threads),
  [single operations](#single-operations), [Linux](#the-same-matrix-on-linux),
  [fanout](#tree-fanout).
- Why: [where the time of one step goes](#where-the-time-of-one-step-goes),
  [schema load](#schema-load), [when the schema changes](#when-the-schema-changes),
  [resetting state between tests](#resetting-state-between-tests),
  [work outside the database](#when-the-work-outside-the-database-dominates).
- From Python: [tests, diffs, states and memory](#measured-from-python-tests-diffs-states-and-memory).
- An example: [a game that looks ahead](#a-game-that-looks-ahead).
- An experiment: [a diff applied onto another database](#experiment-a-diff-applied-onto-another-database).
- [Comparison with another implementation](#comparison-with-vfsmvcc-of-ncrucesgo-sqlite3),
  [what was not measured](#what-was-not-measured), [reproducing](#reproducing).

## Method

This is the method of the sections measured in Rust. The section measured from
Python and the one on a game have their own.

- AMD Ryzen 5 5600X (6 cores, 12 threads), 32 GB RAM, Windows 11.
  rustc 1.100.1, MSVC target, release profile with thin LTO.
  `rusqlite` 0.44.0 with bundled SQLite 3.55.0.
- Every number of those sections was recorded with the library as of 0.1.1, whose
  default purged the page cache with a forged change-counter read. The
  default is now SQLite's `SQLITE_FCNTL_RESET_CACHE`. Where they say
  "forklite" or "library default" it means the former; the rows "forklite,
  fcntl" in the [peer comparison](#comparison-with-vfsmvcc-of-ncrucesgo-sqlite3)
  measure the latter. Nothing in them was measured again after the
  change.
- `bench/run_matrix.sh` ran the whole matrix three times. Every number
  below is the median of the three passes, with `[min .. max]` where the
  spread matters. Raw output is in `bench/results/run1.txt` to `run3.txt`,
  and `bench/summarize.py` produced `bench/results/summary.txt`.
- **The machine was in use**: other applications were running throughout.
  That depresses absolute numbers, most of all with several threads.
- Datasets are deterministic: `N` tables of about 200-byte rows, each with
  a primary key and two secondary indexes. "1 GB" is 1002.5 MiB.
- Memory is allocator accounting (Rust global allocator plus
  `sqlite3_memory_used`), not process resident size.
- Percentiles are p50 and p99; p99.9 was not
  computed. The maximum of each sample is in the raw output.

## Tree search

One expansion is a fork, 5 point reads and 2 single-row updates in one
transaction, then keeping the child as a live node. One thread.

Nodes expanded per second:

| Database | Shape | forklite | memcpy fork | SAVEPOINT |
|---|---|---|---|---|
| 10 MB | beam, width 100 | 48,091 [34,191 .. 52,669] | 529 | cannot express |
| 10 MB | MCTS, 1,000 live | 33,544 | 495 (300 live) | cannot express |
| 10 MB | depth-first | 56,567 | 484 | 25,493 |
| 100 MB | beam, width 100 | 29,200 | 52 (width 20) | cannot express |
| 100 MB | MCTS, 1,000 live | 24,316 | 49 (40 live) | cannot express |
| 100 MB | depth-first | 28,672 | not run | 17,546 [6,493 .. 17,600] |
| 100 MB, 200 tables | MCTS, 1,000 live | 29,058 | not run | cannot express |
| 1 GB | beam, width 100 | 22,914 | not run | cannot express |
| 1 GB | MCTS, 1,000 live | 20,148 | 6 (4 live) | cannot express |
| 1 GB | MCTS, 10,000 live | 19,546 | does not fit | cannot express |
| 1 GB | depth-first | 27,207 [17,095 .. 27,921] | not run | 14,466 |

Peak memory, including the database itself:

| Database | Frontier | forklite | memcpy fork |
|---|---|---|---|
| 10 MB | beam, width 100 | 32.7 MiB | 2.01 GiB |
| 10 MB | MCTS, 1,000 live | 92.4 MiB | 3.00 GiB at 300 live; about 10 GiB needed |
| 100 MB | beam, width 100 | 128 MiB | 4.23 GiB at width 20; about 20 GiB needed |
| 100 MB | MCTS, 1,000 live | 193 MiB | 4.04 GiB at 40 live; about 100 GiB needed |
| 1 GB | MCTS, 1,000 live | 1.08 GiB | 3.92 GiB at 4 live; about 1 TiB needed |
| 1 GB | MCTS, 10,000 live | 1.55 GiB | does not fit |

- Where memcpy could not hold the target frontier in free memory it ran
  with a smaller one. Its cost per expansion does not depend on frontier
  size, so the throughput is still comparable.
- The backup API reached 260 nodes per second on the 10 MB beam and was not
  run further. A file copy per fork is slower still (see "Single operations").
- Without the pool, forklite MCTS at 100 MB does 5,268 nodes per second.
- **Depth-first is the one shape `SAVEPOINT` can express by itself**; the
  next section measures savepoints with replay on the other shapes. A single
  expand-and-roll-back on one stock connection is slightly faster than a
  forklite expansion (21.7 µs against 25.4 µs p50 at 100 MB). On the
  depth-5 walk forklite came out 1.6 to 2.2 times faster. That walk is
  short (1,364 expansions) and noisy, so read it as "comparable".

### Keeping decisions instead of states

The table above says `SAVEPOINT` cannot express a beam or an MCTS. That is
true of savepoints alone, but there is a way to run those searches on one
stock connection: keep, for every node, the decisions that lead to it, and
rebuild its state when it is needed. The `replay` engine does that. Its
connection holds the only copy of the database, with one savepoint for each
step of the path it is on. To expand another node it rolls back to the
deepest state the two paths share and repeats the writes of the rest of the
path (the reads are not repeated). Nothing is ever committed: the outermost
savepoint opens the transaction, and when the search goes back to the root
that transaction ends with nothing in it.

Both engines ran the same searches in the same session, three passes,
`bench/run_replay.sh`. Nodes expanded per second:

| Database | Shape | forklite | replay | forklite is | Earlier steps repeated per expansion |
|---|---|---|---|---|---|
| 10 MB | beam, width 100 | 51,170 [34,132 .. 53,622] | 10,557 | 4.8x faster | 6.1 |
| 10 MB | MCTS, 1,000 live | 40,433 | 5,217 | 7.8x faster | 15.0 |
| 10 MB | depth-first | 55,539 | 32,908 | 1.7x faster | 0 |
| 100 MB | beam, width 100 | 31,859 | 6,920 | 4.6x faster | 6.0 |
| 100 MB | MCTS, 1,000 live | 27,169 | 3,674 | 7.4x faster | 15.0 |
| 100 MB | depth-first | 28,092 | 16,636 | 1.7x faster | 0 |
| 1 GB | beam, width 100 | 22,708 | 4,676 | 4.9x faster | 6.0 |
| 1 GB | MCTS, 1,000 live | 16,449 [16,413 .. 21,049] | 2,817 | 5.8x faster | 15.0 |
| 1 GB | MCTS, 10,000 live | 19,163 | 5,121 | 3.7x faster | 8.7 |
| 1 GB | depth-first | 23,179 | 12,892 | 1.8x faster | 0 |

Peak memory of the same ten searches, including the database itself:

| Database | Frontier | forklite | replay |
|---|---|---|---|
| 10 MB | beam, width 100 | 32.7 MiB | 26.3 MiB |
| 10 MB | MCTS, 1,000 live | 92.4 MiB | 15.5 MiB |
| 10 MB | depth-first | 10.5 MiB | 16.5 MiB |
| 100 MB | beam, width 100 | 128 MiB | 210 MiB |
| 100 MB | MCTS, 1,000 live | 193 MiB | 106 MiB |
| 100 MB | depth-first | 102 MiB | 110 MiB |
| 1 GB | beam, width 100 | 1.01 GiB | 1.01 GiB |
| 1 GB | MCTS, 1,000 live | 1.08 GiB | 1009 MiB |
| 1 GB | MCTS, 10,000 live | 1.55 GiB | 1008 MiB |
| 1 GB | depth-first | 1009 MiB | 1013 MiB |

**Do the two engines visit the same states?** The checksum printed with
each search, the sum of the scores read, is equal for the two engines in
every row. That is weak evidence. A score depends on an earlier write only
when an expansion reads a row that its own path changed, and that gets
rarer as the database grows: 101 of the 20,340 expansions of the beam at
10 MB, 14 at 100 MB and none at 1 GB. A replay engine changed to skip the
writes of earlier steps gives different checksums at 10 MB and 100 MB and
the same three checksums at 1 GB.

So the states are read back, apart from the timed runs.
`bench/run_verify.sh` repeats every search of the table and, before each
expansion, reads the node being expanded through the engine: every row an
ancestor of the node wrote must hold the last value written on that path,
and the rows written by the 32 latest expansions, when the node's own path
did not write them, must hold what the dataset file holds. Both engines
pass on the three databases. The beam, for one, read back 1.14 million rows
written by ancestors and 1.30 million written by other nodes in 20,340
expansions (`bench/results/replay_verify.txt`). The same check stops the
defective replay by its sixth expansion on all three databases; an
ignored test in `bench/src/main.rs` reproduces that. What it does not do is
compare whole databases: a row that no expansion wrote is never read.

- **Replay costs time in proportion to how far apart the nodes are.** The
  paths reached depth 54 in the beam and 39 in the MCTS. Each expansion
  repeated 6 earlier steps in the beam and 15 in the MCTS with 1,000 live
  nodes; the throughput follows those numbers. In the depth-first walk
  nothing is repeated and replay is the `SAVEPOINT` baseline again (12,892
  against 12,083 nodes per second at 1 GB).
- **Replay holds one copy of the database however many nodes are alive,
  which pays off when many are.** It used less memory in all four searches
  with 1,000 or more live nodes: 15.5 MiB against 92.4 MiB at 10 MB, and no
  growth from 1,000 to 10,000 nodes at 1 GB, where forklite grows from 1.08
  to 1.55 GiB. With 100 live nodes or one, it did not: of the other six
  searches it used less in one, the same in one and more in four.
  - In the 100 MB beam it used 210 MiB against 128 MiB. SQLite's in-memory
    file doubles its buffer when the database gains a page, so the one copy
    sat in a buffer twice its size, while 100 live nodes cost forklite
    about 27 MiB over the database.
  - In the depth-first walk, where one node is alive at a time, it used 4
    to 8 MiB more than forklite at every size, as the `SAVEPOINT` baseline
    does.
- **What replay does not give.** Nothing is committed, so no other
  connection and no other thread can read a node; the search is one thread
  on one connection. A node cannot be handed to code that opens its own
  transaction.
- **What favours each side here.** A step of this workload writes two rows,
  which makes a repeated step cheap; steps that write more make replay
  dearer in proportion. Steps dominated by reads make it relatively cheaper,
  because reads are not repeated. The engine expands nodes in the order the
  search gives them. A replay engine free to reorder a beam's frontier so
  that neighbours share long prefixes would repeat fewer steps; that was not
  measured, because it changes which random numbers each node gets, so the
  two engines would no longer run the same search.
- The forklite figures in this table come from the same passes as the
  replay figures, a later session than the passes of the first table, so the two
  tables differ by a few percent.

## Scaling across threads

Each thread runs its own MCTS-shaped search with 100 live nodes from the
same head, so all threads share the base pages. 30,000 expansions per
thread.

| Threads | 100 MB, nodes/s | Speed-up | 1 GB, nodes/s | Speed-up |
|---|---|---|---|---|
| 1 | 30,693 | 1.0x | 24,545 | 1.0x |
| 2 | 48,788 | 1.6x | 36,287 | 1.5x |
| 4 | 82,913 | 2.7x | 62,783 | 2.6x |
| 6 | 109,050 | 3.6x | 83,215 | 3.4x |
| 12 | 140,360 | 4.6x | 107,079 [93,710 .. 114,526] | 4.4x |

**The limit is the machine, not the library.** Six separate single-thread
processes, which share nothing, were compared with six threads in one
process, three times, back to back: 104,535 to 107,206 nodes per second in
total for the processes, 104,288 to 109,073 for the threads. So the pool
mutex, the allocator and the shared reference counts are not what holds
the curve down. An earlier run on the same day, with less other load,
reached 138,804 on six threads and 136,740 on six processes.

## Single operations

p50, with p99 in parentheses where it was measured. "t" is tables.

| Metric | 10 MB, 5 t | 100 MB, 20 t | 100 MB, 200 t | 1 GB, 20 t |
|---|---|---|---|---|
| Snapshot of the head, mean | 17 ns | 17 ns | 17 ns | 16 ns |
| Fork to first query, new connection | 43.0 µs (135) | 105 µs (262) | 812 µs (1,520) | 104 µs (280) |
| Same on stock SQLite with no copy at all | 42.2 µs (118) | 104 µs (256) | 825 µs (1,600) | 103 µs (274) |
| Read one row of a snapshot, pooled | 1.7 µs (3.7) | 2.0 µs (5.6) | 4.8 µs (11.5) | 2.3 µs (10.3) |
| serialize + deserialize, then query | 1.50 ms | 13.2 ms | | 158 ms |
| Backup API, then query | 5.05 ms | 60.9 ms | | 609 ms |
| File copy, then query | 4.17 ms | 31.4 ms | | 292 ms |
| Fork to first commit, new connection | 61.6 µs (162) | 129 µs (297) | 909 µs (1,660) | 133 µs (303) |
| Expand a node with `apply`, pooled | 14.5 µs (50) | 25.4 µs (78) | 24.5 µs (71) | 31.7 µs (87) |
| Chain of 1,000 forks, total time | 15.7 ms | 23.9 ms | 21.0 ms | 23.3 ms |
| Chain of 1,000 forks, memory | 17.8 MiB | 18.5 MiB | 17.6 MiB | 19.5 MiB |
| Read at chain depth 1 / depth 1,000 | 1.7 / 1.8 µs | 2.1 / 2.1 µs | 5.0 / 5.0 µs | 2.6 / 2.4 µs |
| Tree of 1,110 forks, all alive: time | 17.0 ms | 20.3 ms | 21.6 ms | 17.7 ms |
| Tree of 1,110 forks, all alive: memory | 20.1 MiB | 20.9 MiB | 19.8 MiB | 21.7 MiB |
| Same tree depth-first: time | 10.4 ms | 13.5 ms | 16.8 ms | 16.5 ms |
| Same tree depth-first: peak memory | 83.5 KiB | 81.8 KiB | 81.0 KiB | 86.1 KiB |
| Snapshot after 1 random-row update | 18.5 KiB | 19.2 KiB | 18.1 KiB | 19.9 KiB |
| Snapshot after 10 | 112 KiB | 131 KiB | 78 KiB | 147 KiB |
| Snapshot after 100 | 498 KiB | 698 KiB | 325 KiB | 1.2 MiB |
| Snapshot after 1,000 | 1.7 MiB | 2.9 MiB | 516 KiB | 6.7 MiB |
| Open idle fork, connection included | 151 KiB | 163 KiB | 300 KiB | 163 KiB |
| Update transactions/s, forklite / stock | 193k / 233k | 135k / 133k | 103k / not run | 116k / 89k |
| Rows/s in one batch, forklite / stock | 1.12M / 1.31M | 1.09M / 1.06M | 1.39M / 1.53M | 564k / 466k |
| Point reads/s, forklite / stock | 1.09M / 1.23M | 515k / 563k | 238k / not run | 456k / 499k |
| Full scan of one table, cold: forklite / stock | 1.79 / 1.30 ms | 3.97 / 3.75 ms | 0.45 / 0.33 ms | 41.2 / 41.2 ms |
| Discard a small snapshot | 1.1 µs | 1.6 µs | 1.5 µs | 2.2 µs |
| Discard a snapshot owning about 900 pages | 387 µs | 88 µs | 70 µs | 192 µs (1,608 pages) |
| Discard the largest snapshot built | 0.95 ms (2,395 pages) | 9.45 ms (24,078) | 9.06 ms (23,619) | 34.0 ms (89,560) |

Reading the table:

- **Fork cost does not depend on database size.** 105 µs at 100 MB and
  104 µs at 1 GB with a new connection, and it equals what stock SQLite
  takes just to open a connection and parse the schema. The copy-on-write
  layer adds nothing measurable. With the pool the schema cost goes away.
- **Read cost does not depend on how deep the chain of forks is.**
- **A fork that is discarded costs almost nothing in memory.** The
  depth-first walk of 1,110 forks peaked at 86 KiB.
- **The file-system layer costs about 10% on point reads** and is within
  noise on writes and scans.
- **Discarding is proportional to what the snapshot owned**, up to about
  0.4 µs per page, because each page is freed individually.
- Not measured: a reflink file copy (NTFS has none), and stock steady state
  for the 200-table dataset.

## The same matrix on Linux

`bench/run_matrix.sh`, three passes, in a Debian 13 container (official
`rust` image, rustc 1.100.1) under Docker Desktop on WSL2, kernel 6.18, on
the same computer, with 12 logical processors and 15.6 GiB given to the
virtual machine. Raw output: `bench/results/linux/`.

| | Windows | Linux |
|---|---|---|
| Expand a node, 100 MB, p50 | 25.4 µs | 22.1 µs |
| Expand a node, 1 GB, p50 | 31.7 µs | 28.4 µs |
| Read one row of a snapshot, 1 GB, p50 | 2.3 µs | 2.1 µs |
| Fork to first query, new connection, 100 MB with 200 tables, p50 | 812 µs | 627 µs |
| Tree search, MCTS with 1,000 live, 100 MB | 24,316 /s | 27,810 /s |
| Tree search, beam of 100, 1 GB | 22,914 /s | 26,491 /s |
| Tree search, MCTS with 10,000 live, 1 GB | 19,546 /s | 20,055 /s |
| Same MCTS at 100 MB with a new connection per node | 5,268 /s | 6,734 /s |
| Depth-first, 100 MB: forklite / `SAVEPOINT` | 28,672 / 17,546 /s | 40,558 / 23,376 /s |
| Six threads, 100 MB | 109,050 /s | 137,947 /s |
| Twelve threads, 1 GB | 107,079 /s | 104,602 /s |
| serialize + deserialize, then query, 100 MB | 13.2 ms | 52.7 ms |
| serialize + deserialize, then query, 1 GB | 158 ms | 516 ms |
| Tree search by copying (memcpy), MCTS, 100 MB | 49 /s | 18 /s |

- **Every conclusion above holds on Linux.** forklite is 3 to 41% faster
  there in every row but one (twelve threads at 1 GB, 2% slower). Peak
  memory is the same to the tenth of a mebibyte.
- **Whole-database copies of 100 MB and more are 3 to 4 times slower in
  the container.** The cause was not investigated; a virtual machine
  handing out fresh memory is the likely one. The ratios against copying
  are therefore larger on Linux, and the Windows ratios are the ones to
  quote.
- This is Linux in a virtual machine on a desktop, not a server. The peer
  comparison below was not repeated on Linux.

### The other experiments on Linux

The experiments of the sections from
["Where the time of one step goes"](#where-the-time-of-one-step-goes) on,
repeated in the same container (without the peer):

| | Windows | Linux |
|---|---|---|
| Opening a connection, no schema read | 7.5 µs | 4.9 µs |
| Schema load per table (slope over 1 to 1,000 tables) | 1.38 µs | 1.05 µs |
| First query on a new connection, 300 tables with `sqlite_stat4` | 16.2 ms | 14.1 ms |
| Added per analysed index with samples | 10.4 to 10.6 µs | 9.1 to 9.2 µs |
| Schema-load model: fit error, median / largest | 2.6% / 10.3% | 1.5% / 7.8% |
| Same, leave-one-out | 4.9% / 24.8% | 2.7% / 16.1% |
| Same, held-out mixed schema | -2% | 0% |
| R squared of schema-load time on database bytes | 0.003 | 0.003 |
| Reuse with the schema reloaded, against a new connection | 0.95x to 1.24x | 0.93x to 1.22x |
| Reuse with the schema kept, against a new connection | 7.6x to 2,120x | 6.9x to 2,157x |
| Fork itself (freeze plus re-point) inside a step | 0.11 to 0.13 µs | 0.13 to 0.20 µs |
| One step with reuse, four datasets | 21 to 40 µs | 21 to 44 µs |
| Share of a new-connection step spent opening it | 53 to 89% | 54 to 83% |
| Throughput kept when 5% of steps change the schema, 20 / 200 tables | 29% / 9% | 32% / 8% |
| Rollback against a fork that is rolled back | 7 to 17% cheaper | 5 to 14% cheaper |
| Rollback against a fork that commits | 1.2x to 1.8x cheaper | 1.1x to 2.2x cheaper |
| Break-even model, new connection against reuse: largest error | under 2% | under 2% |
| Break-even model, full copy against reuse: largest error | 4.5% | 11% |

The conclusions are the same on both systems. SQLite's own work (opening,
parsing) is about a quarter faster on Linux; the storage path is about the
same. The break-even model misses the copy arm by more on Linux because the
copies themselves are slower and noisier there.

## Tree fanout

The page tree has 32 slots per node. A smaller node saves memory and is also
faster, because copying a 512-slot node means incrementing 512 reference
counts. One run per setting:

| Slots per node | Expand, 100 MB | 10-row snapshot, 100 MB | MCTS, 100 MB | MCTS, 1 GB |
|---|---|---|---|---|
| 512 | 40.2 µs | 213 KiB | 16,167 /s | 11,398 /s |
| 64 | 26.3 µs | 136 KiB | 27,493 /s | 21,498 /s |
| 32 (chosen) | 24.7 µs | 131 KiB | 30,093 /s | 22,856 /s |
| 16 | 25.2 µs | 127 KiB | 30,100 /s | 23,379 /s |

32 and 16 are within noise of each other; 32 keeps the tree one level
shorter.

## Where the time of one step goes

One step of a search (an *expansion* in the tables) forks a live node, runs a
short transaction on the fork, keeps the result as a new node and drops
another node. A second build of the benchmark, with the cargo feature
`probe`, puts timers around thirteen phases inside the library. The phase
table comes from that build; every other number comes from the build without
timers.

Frontier of 1,000 live nodes, 5 point reads and 2 single-row updates per
transaction, 10 rounds of 8,000 steps. `new` opens a connection per step,
`reload` reuses the connection and discards its parsed schema, `reuse` is the
library default of 0.1.1. Mean nanoseconds per step, 100 MB with 20 tables:

| Phase | new | reload | reuse |
|---|---|---|---|
| pick the parent | 168 | 150 | 122 |
| take a pooled connection | 34 | 55 | 45 |
| **open a connection (schema load included)** | **93,563** | 0 | 0 |
| point the connection at the snapshot | 0 | 89 | 74 |
| purge the page cache (file control variants) | 0 | 527 | 0 |
| **discard the schema** | 0 | **5,836** | 0 |
| `BEGIN` | 428 | 418 | 461 |
| **statement lookup or compile** | 6,599 | **59,873** | 4,173 |
| 5 reads | 5,800 | 37,379 | 5,628 |
| 2 writes | 9,247 | 10,274 | 7,730 |
| `COMMIT` | 10,825 | 10,871 | 9,309 |
| freeze the fork into a snapshot | 76 | 71 | 55 |
| return the connection (close it, for `new`) | 29 | 4,787 | 908 |
| keep the child, release the evicted node | 4,665 | 5,214 | 3,954 |
| **sum of the phases** | **131,434** | **135,543** | **32,459** |
| wall time, timers on | 142,510 | 137,654 | 33,423 |
| not attributed | 7.8% | 1.5% | 2.9% |
| wall time, timers off | 137,326 | 132,194 | 29,784 |
| cost of the timers | +3.8% | +4.1% | +12.2% |
| of which in storage callbacks: reads | 6,466 (20.9 calls) | 6,456 (20.9) | 5,313 (17.9) |
| of which in storage callbacks: writes | 8,245 (7.2 calls) | 8,296 (7.2) | 7,213 (7.2) |

In the `reload` column the cost moves to where SQLite redoes the work: the
first statement compiled after the discard loads the schema, and the first
read finishes it.

![Phases of one step](figures/fig3_decomposition.svg)

Wall time per step with timers off, microseconds:

| Dataset | new | reload | reuse | new / reuse | reload / reuse | Open phase share of `new` |
|---|---|---|---|---|---|---|
| 10 MB, 5 tables | 76.5 | 70.2 | 20.7 | 3.7x | 3.4x | 54% |
| 100 MB, 20 tables | 137 | 132 | 29.8 | 4.6x | 4.4x | 68% |
| 100 MB, 200 tables | 794 | 779 | 30.8 | 25.8x | 25.3x | 89% |
| 1 GB, 20 tables | 151 | 143 | 40.1 | 3.8x | 3.6x | 61% |

- **The fork is not the cost.** Freezing the fork and pointing the connection
  at it take 0.13 µs of the step above.
- **Opening the connection is.** It is 54 to 89% of a step that opens one,
  and nearly all of that is loading the schema.
- **Reuse is worth nothing unless the parsed schema is kept.** `reload` is
  within 10% of `new` in every dataset.
- **Once the schema is kept, the step is SQLite running the transaction**
  (84% of the attributed time), and between a third and 45% of it is inside
  the two storage callbacks. That is the part a different page structure could change.
- The phases account for 91 to 99% of the wall time, and the timers cost 0 to
  12%.

## Schema load

Synthetic schemas, one factor varied at a time around 30 tables of 4 columns
and 200 rows; 10 rounds, cells shuffled inside each round. Medians in
microseconds:

| What varies | Configuration | Schema text (bytes) | Database (MiB) | Schema load | New connection, first query | Expand, new | Expand, reload | Expand, reuse |
|---|---|---|---|---|---|---|---|---|
| tables | 1 | 84 | 0.0 | 9.0 | 26.6 | 37.0 | 31.2 | 4.9 |
| | 10 | 840 | 0.0 | 23.4 | 42.5 | 52.9 | 44.8 | 4.9 |
| | 30 (centre) | 2,580 | 0.1 | 49.9 | 71.5 | 82.1 | 73.5 | 5.0 |
| | 100 | 8,670 | 0.4 | 142 | 172 | 186 | 174 | 5.1 |
| | 300 | 26,670 | 1.2 | 415 | 469 | 483 | 466 | 5.2 |
| | 1,000 | 89,670 | 4.0 | 1,393 | 1,546 | 1,569 | 1,521 | 5.6 |
| columns per table | 2 | 1,950 | 0.1 | 38.6 | 59.4 | 69.9 | 61.2 | 4.9 |
| | 16 | 6,540 | 0.5 | 122 | 150 | 163 | 155 | 7.0 |
| | 64 | 23,100 | 1.7 | 467 | 513 | 531 | 523 | 9.2 |
| indexes per table | 1 | 3,800 | 0.2 | 83.5 | 108 | 123 | 113 | 6.4 |
| | 4 | 7,520 | 0.6 | 176 | 205 | 222 | 211 | 7.5 |
| one view per table | | 4,400 | 0.1 | 105 | 134 | 145 | 135 | 5.1 |
| one trigger per table | | 5,140 | 0.1 | 101 | 130 | 142 | 127 | 5.1 |
| one foreign key per table | | 3,620 | 0.1 | 65.8 | 90.3 | 102 | 92.9 | 5.1 |
| **rows per table** | 20,000 | 2,580 | 11.8 | 49.9 | 71.7 | 86.3 | 77.3 | 7.6 |
| | 400,000 | 2,580 | **260.3** | **49.8** | 72.5 | 89.6 | 80.4 | 9.9 |
| statistics (`ANALYZE`) | 30 tables, 1 index | 3,941 | 0.3 | 390 | 410 | 425 | 439 | 6.5 |
| | 30 tables, 4 indexes | 7,661 | 0.8 | 1,417 | 1,401 | 1,419 | 1,497 | 7.5 |
| | 300 tables, 4 indexes | 80,851 | 7.5 | 16,433 | 16,170 | 16,429 | 16,853 | 7.8 |
| | 300 tables, 4 indexes, no `ANALYZE` | 80,710 | 6.0 | 1,748 | 1,881 | 1,889 | 1,873 | 7.8 |
| combined | 100 tables, 16 columns, 4 indexes, view, trigger, foreign key, statistics | 57,251 | 4.1 | 5,712 | 5,700 | 5,747 | 5,959 | 8.6 |

Opening and closing a stock in-memory connection with no schema is 7.45 to
7.60 µs in all 22 configurations.

![One step against schema size](figures/fig1_schema_tables.svg)

![One step against database size](figures/fig2_database_size.svg)

- **The load follows the schema, not the size of the database.** With the
  size under 4 MiB the load goes from 9 to 1,393 µs as tables are added. With
  the schema fixed and the database grown from 0.1 to 260 MiB it stays at
  49.9, 49.9 and 49.8 µs. Over all 22 configurations, load time regressed on
  database bytes gives R2 = 0.003.
- **A count of schema objects predicts it.** An additive model (per table
  0.52 µs, per column 0.22, per index 1.08, per view 1.82, per trigger 1.70)
  fits the one-factor schemas with a median error of 2.6% (largest 10.3%) and
  predicts the mixed schema of the last row, which it never saw, within 2%.
- **Planner statistics dominate where they exist, through the
  `sqlite_stat4` samples.**

The same schemas analysed, then with the samples deleted:

| Tables | Indexes per table | Statistics | Schema load (µs) | Added per analysed index (µs) | Expand new / reuse |
|---|---|---|---|---|---|
| 30 | 1 | none | 83.2 | | 19x |
| 30 | 1 | `sqlite_stat1` only | 103 | 0.65 | 22x |
| 30 | 1 | `sqlite_stat1` + `sqlite_stat4` | 391 | 10.3 | 65x |
| 30 | 4 | none | 176 | | 28x |
| 30 | 4 | `sqlite_stat1` only | 210 | 0.29 | 33x |
| 30 | 4 | `sqlite_stat1` + `sqlite_stat4` | 1,409 | 10.3 | 182x |
| 300 | 4 | none | 1,752 | | 233x |
| 300 | 4 | `sqlite_stat1` only | 2,021 | 0.22 | 268x |
| 300 | 4 | `sqlite_stat1` + `sqlite_stat4` | 16,567 | 12.3 | 2,075x |

Each stored sample costs about 0.44 µs on every schema load, and `ANALYZE`
stores at most 24 per index, which a 200-row table already fills. Both
SQLite builds used here are compiled with `SQLITE_ENABLE_STAT4`.

## When the schema changes

Same search, one thread, pool of 16. A given share of steps also creates or
drops one of four small side tables, so branches with different schemas
accumulate in the frontier. Thousand nodes per second, median over rounds (5
for 20 tables, 3 for 200). The variants are those of
[correctness.md](correctness.md).

**100 MB, 20 tables**

| Variant | 0% | 0.1% | 1% | 5% | 25% | 100% |
|---|---|---|---|---|---|---|
| new connection per expansion | 6.5 | 6.5 | 6.6 | 6.5 | 6.3 | 5.5 |
| always reload the schema | 7.8 | 7.8 | 7.5 | 7.6 | 7.1 | 6.5 |
| lineage id (library default) | 34.8 | 31.3 | 28.6 | 10.2 | 6.4 | 5.4 |
| lineage id, reload on mismatch | 34.9 | 31.4 | 22.2 | 8.3 | 7.2 | 6.2 |
| unique cookie, reload on mismatch | 33.1 | 32.9 | 22.2 | 8.5 | 7.3 | 6.1 |
| schema content hash | 32.8 | 33.3 | 29.0 | 13.7 | 6.5 | 4.8 |

**100 MB, 200 tables**

| Variant | 0% | 0.1% | 1% | 5% | 25% | 100% |
|---|---|---|---|---|---|---|
| new connection per expansion | 1.1 | 1.1 | 1.1 | 1.1 | 1.1 | 1.1 |
| always reload the schema | 1.3 | 1.3 | 1.3 | 1.2 | 1.2 | 1.2 |
| lineage id (library default) | 34.2 | 32.9 | 20.6 | 3.2 | 1.3 | 1.1 |
| lineage id, reload on mismatch | 35.8 | 29.6 | 8.8 | 1.8 | 1.2 | 1.2 |
| unique cookie, reload on mismatch | 32.4 | 31.1 | 8.7 | 1.8 | 1.3 | 1.2 |
| schema content hash | 34.1 | 31.5 | 19.2 | 6.4 | 1.5 | 1.0 |

![Throughput against schema-changing steps](figures/fig4_ddl_100mb_200t.svg)

- **The benefit belongs to workloads that rarely change the schema.** At 5%
  the default has lost 71% (20 tables) to 91% (200 tables) of its throughput,
  and at 25% it is level with opening a connection every time. A search that
  explores schema migrations gets nothing from connection reuse.
- **An identity that recognises equal schemas wins in the middle.** At 5% the
  content hash is 1.3x to 2x the lineage id, because branches that created
  the same side table independently share connections. At 100% it is the
  slowest, because it reads the schema table after every commit.
- **At 100% the simplest correct variant is the fastest**: when every
  snapshot has a schema of its own there is nothing to recognise.

### Pool size

Each thread runs its own search (frontier of 200) on one shared database and
pool. 100 MB, 20 tables; thousand nodes per second in total; median of 3
rounds. These cells have no warm-up and last 0.1 to 0.2 s each, so the table
supports the ordering of its rows and not fine comparisons.

**No schema changes**

| Pool | 1 thread | 2 | 4 | 6 | 12 |
|---|---|---|---|---|---|
| 0 | 6.9 | 8.2 | 13.7 | 16.3 | 23.6 |
| 1 | 37.0 | 39.3 | 48.0 | 56.9 | 64.9 |
| 4 | 35.9 | 46.5 | 84.5 | 114 | 154 |
| 16 | 38.2 | 51.2 | 86.0 | 116 | 161 |
| 64 | 36.5 | 49.8 | 86.8 | 118 | 174 |

**5% of expansions change the schema, library default**

| Pool | 1 thread | 2 | 4 | 6 | 12 |
|---|---|---|---|---|---|
| 0 | 6.9 | 7.6 | 13.3 | 17.4 | 24.6 |
| 1 | 7.6 | 8.5 | 15.2 | 18.9 | 17.1 |
| 4 | 10.6 | 10.7 | 17.4 | 22.2 | 23.0 |
| 16 | 18.5 | 16.9 | 23.6 | 29.2 | 30.9 |
| 64 | 23.9 | 33.3 | 48.9 | 52.3 | 47.5 |

![Throughput against threads](figures/fig6_pool_threads.svg)

- With a stable schema, a pool at least as large as the thread count is
  enough; 16 against 64 is within noise.
- Under schema churn the pool size that matters is the number of distinct
  live schemas: 64 connections give 1.3x to 2x over 16.
- One connection shared by 12 threads under churn is slower than no pool.

## Resetting state between tests

A test suite on a preloaded database needs the initial state back after each
test. Three kinds of test on the 1 GB and 100 MB datasets, microseconds per
test including the reset, median of 5 rounds:

**1 GB, 20 tables**

| Arm | Filtered read (100 rows) | Conditional delete (20 rows) | Conditional update (20 rows) |
|---|---|---|---|
| `BEGIN ... ROLLBACK`, one stock in-memory connection | **7.8** | **28.7** | **29.0** |
| `BEGIN ... COMMIT`, same connection (resets nothing; the cost of committing) | 7.7 | 28.9 | 28.5 |
| `BEGIN ... ROLLBACK`, one connection of this library | 8.2 | 32.2 | 31.3 |
| fork per test, pooled connection, **rolled back**, no child kept | 9.0 | 33.7 | 32.5 |
| fork per test, pooled connection, **committed**, child dropped (how the library is normally used) | 9.1 | 51.5 | 49.2 |
| fork per test, new connection | 136 | 200 | 203 |
| full copy per test (`sqlite3_deserialize`) | 126,259 | 126,838 | 126,835 |

**100 MB, 20 tables**

| Arm | Filtered read | Conditional delete | Conditional update |
|---|---|---|---|
| `BEGIN ... ROLLBACK`, one stock in-memory connection | **7.5** | **23.8** | **17.6** |
| `BEGIN ... COMMIT`, same connection | 7.5 | 19.5 | 14.7 |
| fork per test, pooled connection, rolled back | 8.7 | 26.3 | 18.9 |
| fork per test, pooled connection, committed | 8.8 | 37.2 | 26.5 |
| fork per test, new connection | 122 | 156 | 147 |
| full copy per test | 13,002 | 13,054 | 13,145 |

- **A plain rollback is the cheapest reset, by a small margin.** Against a
  fork that is also rolled back, which is all a reset needs, it is 7 to 17%
  cheaper.
- **Committing into a fork is what costs more**: 1.5x to 1.8x a rollback on
  the writes. That is the copy of the written pages into the tree, the freeze
  and the release of a child nobody uses.
- **A fork is 350 to 13,900 times cheaper than copying the database.**
- So tests that run on one connection inside one transaction do not need a
  fork. A fork adds what a rollback cannot do: tests that commit, tests that
  use several connections, and tests in parallel against one copy of the
  data.

## When the work outside the database dominates

A node of a real search also costs time outside the database: scoring, a
simulation, a model call. With `S` and `F` the database cost per node of a
slow and a fast mechanism and `E` the external time, the gain from switching
is `(S + E) / (F + E) - 1`.

Throughput ratio against `reuse` with external work added to every node, as
a busy wait and as a loop over a 16 MiB buffer that evicts the processor
caches. Measured, with the model's prediction in parentheses; `copy` is a
full `sqlite3_deserialize` of the parent and `sqlite3_serialize` of the
child. Five rounds.

**100 MB, 20 tables**

| Pair | External work | 0 µs | 1 µs | 10 µs | 100 µs | 1 ms | 10 ms |
|---|---|---|---|---|---|---|---|
| new / reuse | busy wait | 5.47 | 5.25 (5.30) | 4.15 (4.19) | 1.88 (1.90) | 1.11 (1.11) | 1.01 (1.01) |
| new / reuse | cache-hostile | | | | 1.87 (1.90) | 1.11 (1.11) | 1.01 (1.01) |
| copy / reuse | busy wait | 1,134 | 1,083 (1,091) | 807 (811) | 226 (228) | 28.1 (28.7) | 3.77 (3.84) |
| copy / reuse | cache-hostile | | | | 218 (228) | 28.0 (28.7) | 3.80 (3.84) |

The largest disagreement over both datasets is 4.5%. Largest external time
per node at which the replacement still raises throughput by the stated
amount, computed from the measured costs:

| Replacement | Costs per node (µs) | > 1% | > 5% | > 10% | > 25% | > 50% | > 100% |
|---|---|---|---|---|---|---|---|
| new connection → reuse, 10 MB, 5 tables | 70.3 → 15.3 | 5.5 ms | 1.1 ms | 0.54 ms | 0.21 ms | 95 µs | 40 µs |
| new connection → reuse, 100 MB, 20 tables | 137 → 25.1 | 11 ms | 2.2 ms | 1.1 ms | 0.42 ms | 0.20 ms | 87 µs |
| new connection → reuse, 100 MB, 200 tables | 794 → 30.8 | 76 ms | 15 ms | 7.6 ms | 3.0 ms | 1.5 ms | 0.73 ms |
| new connection → reuse, 300 tables, 4 indexes each, `sqlite_stat4` | 16,429 → 7.8 | 1.6 s | 0.33 s | 0.16 s | 66 ms | 33 ms | 16 ms |
| copy in and copy out → fork, 10 MB | 2,774 → 15.3 | 0.28 s | 55 ms | 28 ms | 11 ms | 5.5 ms | 2.7 ms |
| copy in and copy out → fork, 100 MB | 28,462 → 25.1 | 2.8 s | 0.57 s | 0.28 s | 0.11 s | 57 ms | 28 ms |
| one-way copy → fork, 100 MB (reset experiment) | 13,054 → 37.2 | 1.3 s | 0.26 s | 0.13 s | 52 ms | 26 ms | 13 ms |
| one-way copy → fork, 1 GB (reset experiment) | 126,838 → 51.5 | 13 s | 2.6 s | 1.3 s | 0.52 s | 0.26 s | 0.13 s |

![Throughput gained against external work](figures/fig5_breakeven.svg)

If a node spends 10 ms outside the database, reusing connections instead of
opening them is worth about 1% on a 20-table schema. External work above
10 ms was not measured; thresholds beyond it are the model's.

## Comparison with `vfs/mvcc` of ncruces/go-sqlite3

`vfs/mvcc` in `github.com/ncruces/go-sqlite3` ships the same idea in Go: an
in-memory SQLite file system over a persistent tree, where a snapshot and a
writable fork are pointer copies.

As shipped, it is 10 to 70 times slower on the search workload, and nearly
all of the gap is that it opens a connection for every fork. With an
experimental 11-line patch that reuses one connection, it matches forklite on
speed and on memory for this workload, whose schema never changes. The patch
returns wrong data once sibling branches change the schema
([correctness.md](correctness.md)); it exists to isolate the
cost of opening connections and is not a proposal for that package.

### What was compared

| Engine | What it is |
|---|---|
| forklite | This crate, pooled connections, cache purged by the forged change-counter read (the default of 0.1.1) |
| forklite, pool 0 | A new connection for every expansion |
| forklite, fcntl | Pooled; the page cache is purged with SQLite's own `SQLITE_FCNTL_RESET_CACHE` instead of the forged change-counter read (the default since) |
| ncruces | `go-sqlite3` v0.39.0 `vfs/mvcc` as shipped. One expansion: create a database from the parent snapshot, open a connection, run the transaction, take a snapshot, close |
| ncruces + reuse | A copy of that file system with one added function, `Reset`, that swaps the contents of an open database. One connection serves every expansion and purges its cache with `SQLITE_FCNTL_RESET_CACHE`. **Not the peer as shipped** |

Same datasets, same workload, same random sequence. Every search line
prints the sum of all node scores; all five engines print the same value
in each scenario, so they ran the same reads and writes and read the same
data back. Three passes, median shown. One thread. Raw output is in
`bench/results/peers_run1.txt` to `peers_run3.txt`, merged in
`peers_summary.txt`; `bench/run_peers.sh` reruns it.

### Search throughput, nodes per second

| Scenario | forklite | forklite, pool 0 | forklite, fcntl | ncruces | ncruces + reuse |
|---|---|---|---|---|---|
| 10 MB, beam 100 | 57,390 | 11,729 | 57,755 | 3,568 | 37,351 |
| 10 MB, MCTS 1,000 live | 48,900 | 11,637 | 50,046 | 3,551 | 32,481 |
| 100 MB, beam 100 | 37,712 | 6,320 | 35,721 | 2,706 | 29,994 |
| 100 MB, MCTS 1,000 live | 32,169 | 6,121 | 32,725 | 2,610 | 28,090 |
| 100 MB, 200 tables, beam 100 | 38,008 | 1,008 | 36,237 | 545 | 34,324 |
| 100 MB, 200 tables, MCTS 1,000 live | 34,027 | 1,008 | 34,589 | 545 | 31,477 |
| 1 GB, beam 100 | 28,658 | 5,945 | 28,850 | 2,433 | 27,200 |
| 1 GB, MCTS 1,000 live | 24,500 | 5,755 | 25,359 | 2,429 | 27,609 |
| 1 GB, MCTS 10,000 live | 23,064 | not run | not run | 2,402 | 27,162 |

### One operation, p50

| | 10 MB | 100 MB | 100 MB, 200 tables | 1 GB |
|---|---|---|---|---|
| Expand a node: forklite | 13.5 µs | 24.6 µs | 23.5 µs | 32.8 µs |
| Expand a node: forklite, fcntl | 13.3 µs | 24.9 µs | 23.5 µs | 30.4 µs |
| Expand a node: ncruces | 260 µs | 360 µs | 1.76 ms | 389 µs |
| Expand a node: ncruces + reuse | 20.8 µs | 24.9 µs | 23.3 µs | 28.0 µs |
| Read one row of a snapshot: forklite | 1.6 µs | 2.0 µs | 4.7 µs | 2.2 µs |
| Read one row of a snapshot: ncruces + reuse | 2.0 µs | 2.4 µs | 2.3 µs | 2.5 µs |
| Fork to first query, new connection: forklite | 42.4 µs | 99.5 µs | 777 µs | 101 µs |
| Fork to first query, new connection: ncruces | 168 µs | 253 µs | 1.57 ms | 290 µs |
| The fork alone, no connection: forklite `head()` | 16 ns | 16 ns | 16 ns | 16 ns |
| The fork alone: ncruces create + snapshot + delete | 235 ns | 231 ns | 226 ns | 269 ns |

### Memory and steady state

| | 10 MB | 100 MB | 100 MB, 200 tables | 1 GB |
|---|---|---|---|---|
| Snapshot after 10 row updates: forklite | 112 KiB | 131 KiB | 78 KiB | 147 KiB |
| Snapshot after 10 row updates: ncruces | 107 KiB | 121 KiB | 71 KiB | 130 KiB |
| Snapshot after 1,000 row updates: forklite | 1.7 MiB | 2.9 MiB | 516 KiB | 6.7 MiB |
| Snapshot after 1,000 row updates: ncruces | 1.7 MiB | 2.9 MiB | 486 KiB | 6.7 MiB |
| Point reads/s on one connection: forklite | 1,229k | 600k | 266k | 512k |
| Point reads/s on one connection: ncruces | 733k | 576k | 575k | 496k |
| Update transactions/s on one connection: forklite | 239k | 154k | 117k | 139k |
| Update transactions/s on one connection: ncruces | 95k | 75k | 77k | 51k |

10,000 live versions of the 1 GB database: forklite holds 1.55 GiB; the
peer holds 1.49 GiB of live heap after a collection, and its process took
2.0 to 2.66 GiB from the operating system, because a garbage-collected
heap keeps headroom.

### Transaction size

The same SQL on both systems, with a statement cache that never evicts on
either side (64 entries for 60 statements here, an unbounded map in the
peer), 100 MB with 20 tables, frontier of 100. Three arms each:
`stock` is SQLite's own in-memory database with neither project's storage
code, `no fork` is the project's storage layer with transactions committed
one after another, `fork` forks a random node per transaction and keeps the
child. Microseconds per transaction, median of 5 passes, the two programs
run alternately:

| Transaction | forklite stock | peer stock | ratio | forklite no fork | peer no fork | ratio | forklite fork | peer fork | ratio |
|---|---|---|---|---|---|---|---|---|---|
| 1 update | 4.9 | 7.0 | 1.43 | 5.4 | 14.5 | 2.69 | 9.8 | 15.3 | 1.56 |
| 5 reads + 2 updates | 11.4 | 17.6 | 1.54 | 12.8 | 30.2 | 2.36 | 20.6 | 30.4 | 1.48 |
| 4 updates | 14.1 | 22.0 | 1.56 | 15.7 | 43.1 | 2.75 | 28.9 | 44.9 | 1.55 |
| 16 updates | 51.7 | 79.0 | 1.53 | 58.3 | 140 | 2.40 | 105 | 160 | 1.53 |
| 64 updates | 179 | 282 | 1.57 | 196 | 452 | 2.31 | 304 | 511 | 1.68 |
| 256 updates | 567 | 1,007 | 1.78 | 627 | 1,420 | 2.27 | 1,016 | 1,523 | 1.50 |
| 1,024 updates | 2,104 | 3,488 | 1.66 | 2,314 | 5,567 | 2.41 | 3,344 | 6,484 | 1.94 |
| 1 point read | 1.6 | 2.6 | 1.62 | 1.6 | 3.1 | 1.94 | 2.8 | 3.9 | 1.39 |
| 16 point reads | 10.1 | 15.2 | 1.50 | 11.1 | 17.7 | 1.59 | 11.9 | 18.2 | 1.53 |
| 256 point reads | 137 | 205 | 1.49 | 150 | 235 | 1.57 | 177 | 256 | 1.45 |
| 4,096 point reads | 1,810 | 2,981 | 1.65 | 1,960 | 3,387 | 1.73 | 1,994 | 3,398 | 1.70 |
| scan of 1,000 rows | 44.7 | 99.1 | 2.22 | 48.4 | 97.2 | 2.01 | 50.4 | 98.9 | 1.96 |
| scan of 20,000 rows | 854 | 1,933 | 2.26 | 932 | 1,869 | 2.01 | 954 | 1,889 | 1.98 |

![One transaction against rows updated](figures/fig7_write_size.svg)

- **The gap between the two systems is the gap between the two builds of
  SQLite.** With neither storage layer the peer's build is 1.4x to 1.8x
  slower on point reads and writes and 2.2x on scans; with a fork per
  transaction it is 1.4x to 1.9x and 2.0x.
- **Without forks forklite's layer is the cheaper one.** It adds 8 to 13% to
  stock, because a fork nobody else references updates its pages in place.
  The peer's adds 41 to 107% on writes.
- **forklite's own fork path is not small**: 38% of the benchmark's
  transaction, 31 to 46% of a write transaction in general.
- This does not rank a radix tree of pages against a tree of byte extents.
  That needs both structures under one runtime, which was not done.

### What this shows

- **The fork is not the difference.** Both engines fork in well under a
  microsecond and store a snapshot in the same space, to within 13%, the
  peer's being the smaller.
- **Connection reuse is nearly the whole difference**, and it is worth 4 to
  38 times inside forklite itself (pool 16 against pool 0). The more tables,
  the more it is worth, because what is saved is the schema load.
- **The forged change-counter read buys nothing over
  `SQLITE_FCNTL_RESET_CACHE`.** Both give the same speed and pass the same
  tests. The library has used the file control by default since.
- **The remaining gap on writes belongs to the two builds of SQLite**
  (native C against SQLite translated to Go), not to the storage layers:
  stock in-memory SQLite shows the same gap with neither layer (table
  above).
- **The 200-table read numbers are skewed against forklite by the harness.**
  The Rust harness keeps 16 prepared statements per connection and prepares
  again beyond that; the Go harness keeps all 200.

### Not covered by this comparison

- **One machine, in use, Windows only, one thread.** Scaling across
  threads was not compared.
- **The patched peer is a few lines written for this test**, not a design
  its author endorsed. It was checked only by the checksum.
- **Not run:** DoltLite, `fork()` of the process, reflink copies, no-copy
  `sqlite3_deserialize`, the BranchBench MCTS workload, a layered design
  such as forkdb.
- The peer's memory is Go heap after a collection; forklite's is allocator
  accounting. Both exclude process overhead.
- Versions: `go-sqlite3` v0.39.0, Go 1.26.7; SQLite 3.55.0 on the forklite
  side and inside the peer (`bench/results/build_info.txt`, with the compile options of both builds).

## Measured from Python: tests, diffs, states and memory

Recorded on 2026-12-25 in `bench/results/python/`: 12 logical processors, 32 GiB of
memory, Windows 11, Python 3.14.6 with its SQLite 3.50.4, and a wheel built from the
repository on the way from 0.1.1 to 0.2.0, with SQLite 3.55.0. Its name says 0.1.1,
which was never a release of the package. Each record begins with these, with what
else was running, and with the commit of the library. That of the processes has the
memory that was free in the place of what the computer has, and not the commit of
the scripts, which is that of the others.

In short:

- **Against a copy of the base for each test or state** forklite is faster at every
  size measured, and by more the larger the base: for a test that reads, a fork
  takes 173 µs at 1 MB and 210 µs at 1 GB, where the fastest copy takes 277 µs and
  156 ms.
- **Against one connection that is rolled back**, which is what stock SQLite does
  best, it is not faster in general. A pooled transaction is faster for a test that
  reads and slower for a small base that is written to. For a test that reads or
  commits a `Fork` for each is slower: 1.5 to 4 times at 20 tables, and 8 to 16
  times at 200.
- **What forklite has there is what a rollback cannot do**: many states alive at
  once, for 0.3 to 0.7 MiB each where a test committed to a base of 100 MB.
- **In a suite that pytest runs** much of this is hidden by pytest, which takes 1.1
  s for 1,000 tests with nothing in them. A suite of 1,000 tests that commit to a
  base of 10 MB takes 1.6 s with a fork for each test, 1.4 s with savepoints on one
  stock connection or with pooled transactions, and 3.7 to 6.4 s with a copy for
  each; one of the copies is much slower there than in the loop, and would take 2.7
  s. At 1 MB the fork gains nothing on the copies in memory.
- **With states made one from another** a pooled transaction on a snapshot of each
  is beside the fastest stock way or ahead of it, and eight states of a base of 100
  MB add 2 MiB. As a connection each they add 812, and as savepoints on one
  connection 37. A `Fork` for each test there takes 1.5 to 3.1 times as long as the
  stock ways that copy nothing, at 1 and 10 MB.
- **A diff costs by the size of the base and not by what changed**, as the same
  comparison in stock SQLite does. It is slower than that with many tables, with a
  small base and with long rows.
- **More threads give fewer states a second**, on forklite and on stock SQLite, but
  where each state is a copy.
- **Processes that only read a base** are better served by the file itself, opened
  by each: forklite shares nothing between processes, takes up to twice as long as
  `deserialize` to load, and 9% more memory.

The rest of this page was measured in Rust. The scripts of `bench/python/`
measure from Python, on a release wheel, with Python's own `sqlite3` as the other
side. Each part has a record of its own: what one test costs for each way of giving
it its state, what `Snapshot.diff` costs, how many states a second can be made, what
the ways hold in memory, and what many processes cost that each load one base. The
same ways are then seen in whole suites that pytest runs, alone and with workers, in
a chain of states made one from another, and under a state machine of Hypothesis.
The last two parts are what an expectation adds to a diff and what keeping a failure
costs. Runs that are timed and runs that read memory are different runs.

A cell with words has no figure, and the words say why.

### The ways a test gets its state

Each is written as someone who uses it well would write it. Two ways are set
side by side only where both hold the same thing.

| Way | Holds when a test commits | Several states at once | A second connection, opened before the commit, sees it |
|---|---|---|---|
| Stock, one connection in memory, `BEGIN` and `ROLLBACK` | no | no | no |
| Stock, the same, with the transaction of the test as a `SAVEPOINT` in it | yes, by the call | no | no |
| Stock, `deserialize` of the image for each test | yes | yes, a copy each | no |
| Stock, the backup API from a connection kept as a template | yes | yes, a copy each | yes, if the copy is a named database in memory (`vfs=memdb`) |
| Stock, a copy of a template file | yes | yes, a copy each | yes |
| Stock, the schema and the rows written again | yes | yes, a copy each | yes, as with the backup |
| forklite, a `Fork` for each test | yes | yes | no: a fork of the fork is another database |
| forklite, a pooled transaction for each test, under `"trusted"` | yes, by the call | yes | no |
| forklite, an `Episode` for each test | yes, by the call | yes | no |
| Stock, a cloning copy of a template file | not run: NTFS has none | | |
| forkdb, a branch for each test | not run: not installed | | |
| Offshoot, a branch for each test | not run: not installed | | |

- "By the call" means that the SQL of the test cannot say `BEGIN` or `COMMIT`.
  With savepoints the transaction of the test is `SAVEPOINT`, its statements and
  `RELEASE`, inside a transaction that is rolled back after the test: the recipe
  of many test suites. On the pooled ways of forklite a commit is the end of a
  call, and a write committed twice is two calls.
- An episode has the deadline and the page quota of `Environment.load`, and the
  policy `"dml"`. For the test that changes the schema it has `"dml_ddl"`.
- Foreign keys are enforced on every way. The stock connections turn them on.
- The copy of a file is made by `shutil.copy2`, and opened with
  `synchronous=OFF` and `journal_mode=MEMORY`, as nobody keeps it.
- The rows that are written again wait as Python objects, whose making is not in
  the time, and the foreign keys are turned on after them.

### How the time is taken

- **One test** is its state made, the test run, and what it made let go, timed as
  one with `time.perf_counter_ns` in a loop. There is no pytest in it.
- **Before anything is measured a checker runs the same tests on every way**, at
  every run, on a base of 1 MB. By a dump of the schema and of every row, each
  test has to find the base, and to leave what the same statements leave on a
  fresh copy of the file. What it reads has to be the same too, and a row without
  its parent has to be refused. `bench/python/test_checker.py` plants ways that
  leak, that commit nothing, that forget to release a savepoint, that lose a row,
  that leave the foreign keys off, or that give a fork of the fork as a second
  connection, and each is caught. Around each timed cell the schema, the number of
  rows and the sums of the columns the tests write are compared with those of the
  file, on the base that was timed, and after the last test the answer of one more
  is compared with that of its twin.
- A way that cannot run a test is marked "cannot" and is not timed on it.
- **The bases** are made again at every run from a fixed seed: tables of equal
  length with an integer key, two secondary indexes, a foreign key and a text.
  The record has the digest of each. Another version of SQLite can write the same
  rows as other bytes.
- **Counts.** 10,000 tests to a cell where 1,000 take under a second, and else
  1,000. Where those would take over 90 seconds it is 100, and where 100 would the
  cell is marked as not run, with what one test took.
- **Rounds.** Three, with the cells in an order that a seed shuffles. A figure is
  the median of the rounds, with `[least .. most]`. Nothing is removed as an
  outlier, and a difference under about 15% is not called one.
- A record says what share of the processors was in use before each round, and what
  other processes used during it. It has the commit of the scripts and that of the
  library in the wheel. Two differ. Where memory is read the measured processes are
  among the others. The record of the processes that each load one base has what was
  in use before and after each round and not during it, and of the two commits that
  of the library: the scripts are at the commit of the records of the same run.
- Python's collector of cycles is off while a cell is timed, as in `timeit`.

### One test

p50 of one test, with p99 in parentheses. 20 tables, rows of about 200 bytes.

**By size**, for a test that reads 100 rows and for one that writes 20 rows in one
transaction and commits it:

| Way | Read, 1 MB | 10 MB | 100 MB | 1 GB | Commit, 1 MB | 10 MB | 100 MB | 1 GB |
|---|---|---|---|---|---|---|---|---|
| Stock, `BEGIN` and `ROLLBACK` | 51.5 µs (66.0) | 61.0 µs (92.3) | 61.6 µs (91.7) | 62.6 µs (80.7) | cannot | cannot | cannot | cannot |
| Stock, the same, commits as savepoints | 51.4 µs (71.3) | 56.0 µs (80.6) | 61.2 µs (81.0) | 63.1 µs (86.0) | 59.1 µs (97.8) | 86.2 µs (136) | 150 µs (257) | 322 µs (478) |
| Stock, `deserialize` | 397 µs (561) | 1.73 ms (2.16) | 15.5 ms (18.3) | 156 ms (175) | 455 µs (740) | 1.85 ms (3.49) | 30.3 ms (34.9) | 312 ms (338) |
| Stock, backup from a template | 277 µs (418) | 1.29 ms (1.96) | 26.8 ms (35.9) | 727 ms (804) | 309 µs (465) | 1.37 ms (1.85) | 26.4 ms (35.4) | 728 ms (797) |
| Stock, copy of a file | 2.18 ms (2.63) | 4.48 ms (5.64) | 29.1 ms (36.3) | 296 ms (336) | 2.41 ms (2.90) | 4.91 ms (5.99) | 30.3 ms (35.8) | 297 ms (346) |
| Stock, schema and rows written again | 5.59 ms (6.29) | 49.7 ms (53.0) | 521 ms (549) | not run | 5.62 ms (6.17) | 49.8 ms (54.0) | 521 ms (551) | not run |
| forklite, a fork | 173 µs (281) | 177 µs (277) | 185 µs (281) | 210 µs (347) | 227 µs (347) | 263 µs (389) | 325 µs (503) | 483 µs (670) |
| forklite, a pooled transaction | 34.5 µs (56.2) | 37.8 µs (55.1) | 39.3 µs (58.5) | 40.0 µs (64.6) | 84.9 µs (119) | 115 µs (174) | 168 µs (255) | 261 µs (400) |
| forklite, an episode | 38.1 µs (58.8) | 41.4 µs (66.7) | 43.3 µs (72.0) | 43.3 µs (71.1) | 99.9 µs (146) | 132 µs (212) | 206 µs (300) | 395 µs (560) |

- **A read**: a pooled transaction takes 34.5 to 40.0 µs and one stock connection
  51.5 to 62.6 µs, so forklite is about 1.5 times faster. A fork takes three times
  as long as that connection.
- **A commit**: at 1 and 10 MB savepoints on a stock connection are faster than a
  pooled transaction, by 1.4 and 1.3 times. At 100 MB there is no difference to
  speak of. At 1 GB the pooled transaction is 1.2 times faster, and an episode takes
  1.5 times as long as it. An episode is slower than savepoints at every size, by
  1.7 times at 1 MB and 1.2 at 1 GB.
- **The ways that copy** grow with the base, and forklite nearly does not for a
  read. From 1 MB to 1 GB a commit grows three times on a pooled transaction, four
  on an episode, and five with savepoints.
- At 1 MB a fork is 1.6 times faster than the fastest copy for a read and 1.4 times
  for a commit. At 100 MB it is 80 times faster.

**By schema**, at 100 MB:

| Way | Read, 20 tables | Read, 200 tables | Commit, 20 tables | Commit, 200 tables |
|---|---|---|---|---|
| Stock, `BEGIN` and `ROLLBACK` | 61.6 µs (91.7) | 64.3 µs (99.0) | cannot | cannot |
| Stock, the same, commits as savepoints | 61.2 µs (81.0) | 63.2 µs (89.5) | 150 µs (257) | 146 µs (227) |
| Stock, `deserialize` | 15.5 ms (18.3) | 16.3 ms (17.4) | 30.3 ms (34.9) | 16.8 ms (35.3) |
| Stock, backup from a template | 26.8 ms (35.9) | 28.2 ms (37.2) | 26.4 ms (35.4) | 27.9 ms (36.6) |
| Stock, copy of a file | 29.1 ms (36.3) | 30.8 ms (37.1) | 30.3 ms (35.8) | 31.5 ms (37.9) |
| Stock, schema and rows written again | 521 ms (549) | 520 ms (556) | 521 ms (551) | 520 ms (559) |
| forklite, a fork | 185 µs (281) | 1.06 ms (1.32) | 325 µs (503) | 1.15 ms (1.39) |
| forklite, a pooled transaction | 39.3 µs (58.5) | 47.3 µs (67.3) | 168 µs (255) | 127 µs (201) |
| forklite, an episode | 43.3 µs (72.0) | 51.8 µs (88.9) | 206 µs (300) | 156 µs (253) |

- **A fork reads the schema**, so ten times the tables make it 5.7 times slower for
  a read. It stays 15 times faster than the fastest copy, and is 16 times slower
  than the stock connection that is rolled back for a read, and 8 times for a
  commit. The pooled transaction and the episode keep a connection that has read it.

**By what the test does**, at 100 MB with 20 tables. "Write" is the write of 20
rows with no commit by the test, "schema" is a column added and written in 20 rows,
and in "second connection" the test opens another connection, commits on the first
and reads on the other:

| Way | Nothing | Write | Commit | Commit twice | Schema | Second connection |
|---|---|---|---|---|---|---|
| Stock, `BEGIN` and `ROLLBACK` | 1.4 µs (3.8) | 146 µs (234) | cannot | cannot | 359 µs (543) | cannot |
| Stock, the same, commits as savepoints | 1.4 µs (3.8) | 145 µs (258) | 150 µs (257) | 214 µs (326) | 358 µs (514) | cannot |
| Stock, `deserialize` | 15.2 ms (16.2) | 30.3 ms (35.2) | 30.3 ms (34.9) | 30.4 ms (35.3) | 15.6 ms (30.8) | cannot |
| Stock, backup from a template | 26.4 ms (35.2) | 26.7 ms (36.3) | 26.4 ms (35.4) | 26.4 ms (36.0) | 26.8 ms (35.2) | 58.9 ms (66.9) |
| Stock, copy of a file | 29.0 ms (35.5) | 30.8 ms (37.2) | 30.3 ms (35.8) | 31.3 ms (37.9) | 30.3 ms (36.8) | 31.1 ms (37.6) |
| Stock, schema and rows written again | not run | not run | 521 ms (551) | not run | not run | not run |
| forklite, a fork | 130 µs (190) | 322 µs (480) | 325 µs (503) | 396 µs (583) | 375 µs (565) | cannot |
| forklite, a pooled transaction | 1.9 µs (3.4) | 150 µs (228) | 168 µs (255) | 258 µs (396) | 345 µs (476) | cannot |
| forklite, an episode | 500 ns (600) | 207 µs (329) | 206 µs (300) | 308 µs (469) | 469 µs (654) | cannot |

- **"Nothing" is not the same work on each way.** Opening a fork opens a
  connection and reads the schema. `deserialize` copies the image and reads nothing
  of it, so the schema is read by the first statement of a test, and is in every
  column but this one. An episode does nothing at all until its first statement.
- **"Write" is committed on an episode**, where each statement is a transaction, as
  it is on a connection in autocommit: `deserialize`, the backup, the copy of a file
  and a fork. It stays open, and is rolled back, on the two ways with `ROLLBACK` and
  on the pooled transaction.

- **Two commits** take a pooled transaction 1.2 times as long as savepoints, and an
  episode 1.4 times.
- **A change of the schema** takes the pooled transaction, the fork and the stock
  connection about the same, and an episode 1.3 times as long.
- **A second connection** that sees the commit is had from the copy of a file and
  from the backup alone. No way of forklite gives one.

**One connection kept for all tests**, `BEGIN` and `ROLLBACK`, on each side. This is
no way to use forklite. It is here because a cell above holds more than the cost
of a fork, and this is what the two sides cost with none:

| Base | Read, `sqlite3` | `sqlite3`, 16 statements | One `Fork` | Write, `sqlite3` | `sqlite3`, 16 statements | One `Fork` |
|---|---|---|---|---|---|---|
| 1 MB, 20 tables | 51.5 µs (66.0) | 51.6 µs (71.5) | 32.1 µs (56.4) | 56.9 µs (86.7) | 78.2 µs (130) | 73.8 µs (111) |
| 10 MB, 20 tables | 61.0 µs (92.3) | 55.6 µs (75.5) | 36.2 µs (73.2) | 84.3 µs (131) | 106 µs (160) | 102 µs (161) |
| 100 MB, 20 tables | 61.6 µs (91.7) | 63.6 µs (108) | 37.2 µs (57.8) | 146 µs (234) | 166 µs (266) | 143 µs (203) |
| 100 MB, 200 tables | 64.3 µs (99.0) | 67.9 µs (98.7) | 45.5 µs (66.6) | 142 µs (221) | 136 µs (214) | 109 µs (177) |
| 1 GB, 20 tables | 62.6 µs (80.7) | 63.0 µs (87.3) | 38.1 µs (59.6) | 324 µs (519) | 314 µs (517) | 200 µs (304) |

Between the first column and the third several things differ, and the table tells
what one of them does to `sqlite3`:

- **The statements kept compiled**: 128 on a connection of Python's `sqlite3`, 16
  on one of forklite. The column in the middle is stock SQLite with 16. A test takes
  its table at random, and a read is one text for each table and a write two. So at
  20 tables `sqlite3` keeps all of them. `BEGIN` and `ROLLBACK` take two of the 16
  places, so forklite keeps about 14 of the 20 for a read, and for a write compiles
  most of the 40 again. At 200 tables neither keeps more than a
  part. The same 16 hold for the pooled transaction and the episode in the tables
  above.
- **What holds the pages**: SQLite's own database in memory, against forklite's file
  system and its tree of pages.
- **The page cache**: 256 pages in front of that tree. In a database in memory the
  cache of SQLite is the database.
- **The build of SQLite and the binding.**

What the figures tell of them:

- **For a read** one fork is 1.4 to 1.7 times faster than `sqlite3`, and the number
  of statements kept makes no difference. Which of the other three it comes from is
  not told apart.
- **For a write at 1 and 10 MB** `sqlite3` is 1.3 and 1.2 times faster, and with 16
  statements it is no faster than a fork. So the statements kept can be what
  forklite loses there. It was not run with more of them.
- **For a write from 100 MB up** one fork is as fast at 20 tables, and 1.3 times
  faster at 200 tables and 1.6 times at 1 GB.

### A diff

From Python a diff is one call, so what is timed is the whole call. Its parts are
told by moving one thing at a time from one middle pair: 10 MB in ten tables, rows
of about 200 bytes, three rows changed in one table. Beside each pair:

- `SELECT name, pageno FROM dbstat` on a `Fork` of the first snapshot, which says
  which table owns each page. Opening the fork is not in the time.
- A `Fork` opened and closed, because a diff opens a connection and reads the
  schema too.
- The same comparison in Python's `sqlite3`, with the three queries a diff runs on
  a table and a clock around each table. Its connection holds both images and
  stays open.

p50 of one call:

| Pair | `Snapshot.diff` | `dbstat` | Fork opened | Stock, all tables | Of which tables that did not change |
|---|---|---|---|---|---|
| The middle pair | 26.4 ms | 2.64 ms | 76.5 µs | 24.0 ms | 21.6 ms |
| 1 MB | 3.53 ms | 282 µs | 74.2 µs | 2.31 ms | 2.08 ms |
| 100 MB | 281 ms | 31.0 ms | 75.0 µs | 280 ms | 252 ms |
| 1 table | 29.0 ms | 2.62 ms | 32.4 µs | 27.1 ms | none |
| 100 tables | 33.6 ms | 2.57 ms | 497 µs | 24.3 ms | 24.0 ms |
| 1,000 tables, which are 12 MiB: each is three pages at least | 112 ms | 3.15 ms | 5.08 ms | 33.3 ms | 33.3 ms |
| Three rows in each of 3 tables | 26.5 ms | as the middle | as the middle | 24.2 ms | 16.9 ms |
| Three rows in each of all 10 | 26.5 ms | as the middle | as the middle | 24.1 ms | none |
| One row in a hundred of the table | 26.5 ms | as the middle | as the middle | 24.1 ms | 21.7 ms |
| As many rows as one in a hundred of the base, in one table | 26.7 ms | as the middle | as the middle | 24.4 ms | 21.7 ms |
| Rows of 20 characters | 99.4 ms | 5.19 ms | 76.5 µs | 94.0 ms | 84.6 ms |
| Rows of 1,000 | 8.82 ms | 2.22 ms | 76.5 µs | 7.47 ms | 6.71 ms |
| Rows of 3,000 | 4.91 ms | 1.92 ms | 76.0 µs | 4.08 ms | 3.66 ms |
| Rows of 10,000, longer than a page | 3.46 ms | 1.43 ms | 76.7 µs | 2.52 ms | 2.27 ms |
| Every page shared | 300 ns | as the middle | as the middle | 24.1 ms | all |
| One page written, and written back | 26.6 ms | as the middle | as the middle | 24.1 ms | all |

- **The time follows the rows of the base**, not those that changed: 3 rows or 410,
  in one table or in ten, take the same. Rows that are shorter are more rows, and
  take longer.
- **It is no faster than stock SQLite.** At the middle pair and at 100 MB the two
  are the same within what this page calls a difference. A diff is 1.5 times slower
  at 1 MB, 1.4 times at 100 tables and 3.4 times at 1,000, and 1.2 to 1.4 times
  slower with rows of 1,000 characters and more. It opens a connection and reads the
  schema at each call, which the stock side does not, but the table has what opening
  one of the two snapshots takes, and it is a tenth of the gap at most. The rest is
  not told apart.
- **Nine tenths of the time are tables that did not change**, in the comparison in
  stock SQLite, where one table of ten did. `Snapshot.diff` was not taken apart.
  What owns each page is known by `dbstat` in a tenth of the time of a diff at the
  middle pair, and in 3% to 41% of it over the shapes, the most with the longest
  rows. forklite does not use it: no diff here is shorter for the pages the two
  snapshots share.
- **The one exception is when all are shared.** Then the answer takes 300 ns. A page
  that was written and written back is no longer shared, and costs a whole diff.

#### With the tables that did not change left alone

`Snapshot::diff_narrow`, a call of its own beside `Snapshot::diff`, asks SQLite
once which table owns which page (`dbstat`), and does not read a table none of
whose pages changed ([architecture](architecture.md#db-snapshot-fork)). The same pairs,
made again in Rust by `bench/src/bin/diff_narrow.rs` and so not byte for byte
those above: each is compared both ways in one process, in turns, and the two
answers are held to be equal. This is not the machine of the tables above, but
a container of four cores with other work on it; the two columns of one row
are from the same minutes, and that is what can be read from it. Median of 31
calls, of 9 at 100 MB:

| Pair | Size | `diff` | `diff_narrow` | Times faster | `dbstat` alone | Tables read | Left alone |
|---|---|---|---|---|---|---|---|
| The middle pair | 10.1 MiB | 34.479 ms | 8.625 ms | 4.0 | 3.758 ms | 1 | 9 |
| 1 MB | 1.1 MiB | 4.030 ms | 1.755 ms | 2.3 | 460 µs | 1 | 9 |
| 100 MB | 100.1 MiB | 357.679 ms | 75.122 ms | 4.8 | 36.361 ms | 1 | 9 |
| 1 table | 10.0 MiB | 35.622 ms | 39.429 ms | 0.9 | 3.812 ms | 1 | 0 |
| 100 tables | 11.4 MiB | 39.728 ms | 12.841 ms | 3.1 | 4.320 ms | 1 | 99 |
| 1,000 tables | 23.7 MiB | 115.206 ms | 88.558 ms | 1.3 | 8.159 ms | 1 | 999 |
| Three rows in each of 3 tables | 10.1 MiB | 34.609 ms | 15.011 ms | 2.3 | 3.812 ms | 3 | 7 |
| Three rows in each of all 10 | 10.1 MiB | 33.796 ms | 37.805 ms | 0.9 | 3.798 ms | 10 | 0 |
| One row in a hundred of the table | 10.1 MiB | 33.942 ms | 8.343 ms | 4.1 | 3.751 ms | 1 | 9 |
| As many rows as one in a hundred of the base, in one table | 10.1 MiB | 34.538 ms | 8.606 ms | 4.0 | 3.754 ms | 1 | 9 |
| Rows of 20 characters | 10.1 MiB | 116.377 ms | 19.838 ms | 5.9 | 7.243 ms | 1 | 9 |
| Rows of 1,000 | 10.2 MiB | 12.448 ms | 5.338 ms | 2.3 | 2.974 ms | 1 | 9 |
| Rows of 3,000 | 10.1 MiB | 9.164 ms | 4.514 ms | 2.0 | 2.537 ms | 1 | 9 |
| Rows of 10,000, longer than a page | 11.1 MiB | 5.621 ms | 3.620 ms | 1.6 | 1.944 ms | 1 | 9 |

- **Where one table of ten changed it is 4 to 6 times faster than a diff** at
  10 and 100 MiB with short rows, and about 2 times at 1 MiB and with rows of
  1,000 characters and more, which are fewer rows to compare.
- **It still follows the size of the base.** About half of what is left at the
  middle pair is `dbstat`, which reads every page of the first snapshot. Only a
  map kept with a snapshot would take that away.
- **Where nothing can be left alone it costs a tenth more**: one table, or every
  table changed. That is `dbstat`, asked for nothing.
- **With 1,000 tables little is gained.** A table that is left alone is still
  described and has its three queries compiled, so that a diff fails where it
  failed; for 999 small tables that is nearly all of the time.

### States a second

A tree of three levels of four children, 84 states, from one base. Each state is
one transaction of 5 reads and 2 updates of one row, on eight rows of one table, so
that a state often reads what those above it wrote. What a search reads has to add
up to what a model with no database in it says, for each search that is timed. On
several threads each searches the whole tree, and the figure is what all did
together.

**Depth first.** Only the states above the one that is searched have to be there:

| | 10 MB, 1 thread | 12 threads | 100 MB, 1 thread | 12 threads | 1 GB, 1 thread | 12 threads |
|---|---|---|---|---|---|---|
| Stock, savepoints on one connection | 66,600 | 8,490 | 63,400 | 8,370 | 47,700 | not run: 12 copies of the base |
| Stock, a copy of the image for each state | 426 | 706 | 49 | 84 | 5 | not run: 48 copies at one time |
| forklite, a `Fork` for each state | 5,740 | 2,960 | 5,370 | 2,420 | 3,530 | 1,900 |
| forklite, a pooled transaction for each | 55,200 | 26,200 | 50,600 | 25,200 | 37,200 | 23,700 |

**Breadth first, with every state kept to the end**, as a search does that goes back
to the best state it has seen. One arm keeps the decisions that lead to each in its
place:

| | 10 MB, 1 thread | 12 threads | 100 MB, 1 thread | 12 threads | 1 GB, 1 thread | 12 threads |
|---|---|---|---|---|---|---|
| Stock, savepoints on one connection | cannot | cannot | cannot | cannot | cannot | cannot |
| Stock, the decisions kept and no state alive | 54,000 | 7,280 | 52,100 | 7,280 | 39,400 | not run: 12 copies of the base |
| Stock, a copy of the image for each state | 268 | not run | 32 | not run | not run | not run |
| forklite, a `Fork` for each state | 5,760 | 3,260 | 5,400 | 2,480 | 3,660 | 1,940 |
| forklite, a pooled transaction for each | 55,600 | 25,800 | 50,500 | 23,900 | 38,200 | 23,600 |

- **Depth first, on one thread, savepoints are the fastest**: 1.2 to 1.3 times the
  states of a pooled transaction, and 12 to 14 times those of a `Fork` for each
  state. A copy for each state makes 426 a second at 10 MB and 5 at 1 GB.
- **Breadth first, on one thread, a pooled transaction and the decisions kept do the
  same**, at every size. forklite has every state alive at the end, and the other
  one. A `Fork` for each state is 9 to 11 times slower than either.
- **Twelve threads do less than one** on every arm but the copies. A pooled
  transaction keeps about half to two thirds of its states and savepoints an eighth,
  so on twelve threads the pooled transaction makes 3 to 3.5 times the states of the
  stock arms on one connection. A `Fork` for each state makes 2.2 to 3.5 times fewer
  than those arms, there too. These are threads of one interpreter with its lock.
  What the lock has to do with it was not measured. A search from Rust is [another
  matter](#scaling-across-threads).
- **Savepoints hold one line of states**: the one the connection is at and those it
  came from. To go to another branch is to roll the first back, and it is gone. That
  is all a depth-first search asks. It rules out a frontier, two states compared side
  by side, and a state handed to another thread; nothing is committed either.
- **Decisions kept are no states kept.** That arm is
  [replay](#keeping-decisions-instead-of-states) on one connection: it keeps the
  steps that lead to each state, and to go to one it rolls back to what the two
  share and writes the rest again. Every state can be had again and one is alive at a
  time. So it can keep a frontier, and what it rules out is two states alive side by
  side, and a state handed to another thread. A tree this shallow favours it:
  at most two steps are written again, and none for a child of the same parent. The
  deeper searches of that section repeat 6 to 15.
- **On several threads each has a connection of its own**, with a copy of the base of
  its own. The forks of forklite share one.
- A `Fork` opens a connection for each state. A pooled transaction does not, and is
  the better way where the search needs no connection of its own.
- Copies that would take more than 9 GiB together are not run, nor those that do not
  fit in the memory that is free with 1 GiB left over.

**A fork, and an episode:**

| | 10 MB, 1 thread | 12 threads | 100 MB, 1 thread | 12 threads | 1 GB, 1 thread | 12 threads |
|---|---|---|---|---|---|---|
| Forks opened and closed, a second | 7,760 | 3,390 | 7,330 | 2,640 | 4,900 | 2,040 |
| `branch()` of an episode and one read on it, a second | 185,800 | 64,600 | 174,400 | 63,200 | 175,200 | 63,300 |

**`branch()` and `rewind()` alone make no state.** They move a reference to a snapshot
that is there, so these are calls of Python a second and stand in no comparison:

| | 10 MB, 1 thread | 12 threads | 100 MB, 1 thread | 12 threads | 1 GB, 1 thread | 12 threads |
|---|---|---|---|---|---|---|
| `branch()` | 3.31 million | 3.32 million | 3.33 million | 3.32 million | 3.32 million | 3.31 million |
| `rewind()` | 7.29 million | 7.29 million | 7.27 million | 7.23 million | 7.30 million | 7.26 million |

### How the memory of a process is read

With the standard library alone, by `bench/python/memory.py`, from what the
system says of a process. These are different things and are not put in one
column:

| Word | Windows | Linux |
|---|---|---|
| allocated | the pages forklite counts, from `stats()`, for its arms alone | the same |
| resident | the working set | `VmRSS` |
| private | the private working set | `RssAnon` |
| committed | `PrivateUsage`: promised to the process, resident or not | not read |
| in proportion | the system has no such figure | `Pss`: a shared page divided among those that have it |

- **What a base costs** is what the load added to the process, its memory after
  the load less that after the imports, next to what the stock arms added. It is
  not the library's count, which has the pages alone. The private memory is more
  than that count by the interpreter, by what the allocator has not given back,
  and by what the library holds beside each page: two counters, and what the heap
  rounds the block up by.
- **The peak of the load** is the highest of the life of the process, read right
  after the load. Where it is no higher than the imports had been, the cell says so.
- **The peak of a phase**, such as a run of tests, needs a count that starts with
  it: a new job object on Windows, whose peak is of what is committed, and
  `clear_refs` on Linux, after which `VmHWM` starts again. Where the system
  refuses that, the peak is given only if it rose above the one before, and is
  otherwise "not above the load peak".
- **Each process is a new interpreter**, and no copy of the one that started it.
- **Nothing samples from a thread.**
- **A self-test** comes before every run of `processes.py` and is in its record. It
  tells a phase of 300 MiB from one of 100 MiB after it, and reads 100 MiB that are
  asked for, written to, given back, and shared by two processes. A figure that is
  more than 10 MiB off stops the run.

### What the ways hold in memory

Each cell is a process that loads the base and runs 50 tests, once with one state at
a time and once with all 50 held at once, as tests in parallel or a search would
hold them. It is read at four points: after the imports, after the load, after the
tests with the last state or all of them still held, and after those are dropped
with the base still loaded. 20 tables. The cells are the private memory, in MiB; the
record has the peaks of the load and of the tests as well, and the pages forklite
counts. "After the load" and "dropped" are of the process that held 50, and for a
way that cannot, of the one that held one.

After the imports, before there is any base, a process has 18.9 to 19.7 MiB. That is
in every cell below.

Two ways stand here that are not timed above, as they are the same work from another
place: `deserialize` from a mapping of the file, with no image in the memory of the
process, and the backup from a connection to the file, with no template in memory.

A test that reads 100 rows:

| Way | 10 MB, after the load | One state held | 50 held | Dropped | 100 MB, after the load | One state held | 50 held | Dropped |
|---|---|---|---|---|---|---|---|---|
| Stock, `BEGIN` and `ROLLBACK` | 32.9 | 32.9 | cannot | 32.9 | 135 | 135 | cannot | 135 |
| Stock, the same, commits as savepoints | 33.0 | 33.0 | cannot | 33.0 | 135 | 135 | cannot | 135 |
| Stock, `deserialize` from `bytes` | 29.3 | 39.3 | 534 | 29.4 | 119 | 218 | 5,081 | 119 |
| Stock, `deserialize` from a mapping of the file | 19.5 | 29.6 | 524 | 19.3 | 19.3 | 118 | 4,981 | 19.7 |
| Stock, backup from a template | 32.6 | 42.1 | 603 | 34.3 | 135 | 247 | 5,803 | 145 |
| Stock, backup from the file | 19.4 | 33.0 | 594 | 25.8 | 19.4 | 136 | 5,691 | 31.5 |
| Stock, copy of a file | 19.2 | 19.6 | 27.4 | 19.4 | 19.3 | 19.6 | 27.4 | 19.3 |
| Stock, schema and rows written again | 36.3 | 48.2 | 619 | 40.0 | not run | not run | not run | not run |
| forklite, a fork | 29.6 | 30.3 | 38.4 | 30.8 | 127 | 127 | 136 | 128 |
| forklite, a pooled transaction | 29.8 | 30.3 | 38.4 | 34.0 | 127 | 127 | 136 | 136 |
| forklite, an episode | 29.9 | 30.3 | 30.3 | 30.3 | 127 | 127 | 127 | 127 |

A test that writes 20 rows and commits:

| Way | 10 MB, after the load | One state held | 50 held | Dropped | 100 MB, after the load | One state held | 50 held | Dropped |
|---|---|---|---|---|---|---|---|---|
| Stock, `BEGIN` and `ROLLBACK` | cannot | cannot | cannot | cannot | cannot | cannot | cannot | cannot |
| Stock, the same, commits as savepoints | 32.8 | 33.1 | cannot | 33.1 | 135 | 135 | cannot | 135 |
| Stock, `deserialize` from `bytes` | 28.9 | 39.7 | 540 | 29.3 | 119 | 218 | 5,094 | 119 |
| Stock, `deserialize` from a mapping of the file | 19.4 | 29.8 | 530 | 19.5 | 19.1 | 119 | 4,995 | 19.4 |
| Stock, backup from a template | 32.9 | 42.6 | 604 | 35.1 | 135 | 247 | 5,804 | 144 |
| Stock, backup from the file | 19.6 | 33.3 | 595 | 25.8 | 19.5 | 136 | 5,692 | 31.3 |
| Stock, copy of a file | 19.4 | 19.8 | 32.4 | 19.6 | 19.4 | 19.8 | 39.7 | 19.8 |
| Stock, schema and rows written again | 36.0 | 48.4 | 620 | 39.8 | not run | not run | not run | not run |
| forklite, a fork | 29.9 | 30.7 | 50.2 | 30.9 | 127 | 128 | 160 | 131 |
| forklite, a pooled transaction | 29.9 | 30.8 | 37.3 | 30.5 | 127 | 128 | 140 | 130 |
| forklite, an episode | 29.8 | 31.2 | 37.5 | 31.2 | 127 | 128 | 141 | 130 |

- **50 states held at 100 MB** take 4,981 to 5,804 MiB on the ways that copy in
  memory, and 127 to 160 MiB on forklite, where the base alone is 127. After a
  commit each state adds 0.7 MiB as a `Fork`, which has a connection of its own, and
  0.3 as a pooled transaction or an episode.
- **The copy of a file takes the least memory of all**, 27 to 40 MiB with 50 held.
  What it takes is disk.
- **With one state at a time** forklite and a stock connection that is rolled back
  hold about the same, one base each. When 50 reads held at once on pooled
  transactions are dropped, at 100 MB the process stays at 136 MiB, and does not go
  back to the 127 of the load.
- What a way holds after the load is not the same thing on each: the image as
  `bytes` for `deserialize`, a database in memory for the backup from a template, the
  rows as Python objects where they are written again, and next to nothing for the two
  from the file and for the copy of a file. Those copies are on the disk: 50 of them
  take 50 times the base there.
- The pages of a mapping are of the cache of the system, so they are in the resident
  memory of the process and not in the private one.
- The rows written again are not run at 100 MB to keep the run short, and not because
  they would not fit.
- With one state at a time a copy can lie in memory the one before gave back, so
  what a state takes is read from the 50, and from the peak.
- An episode that only reads has no state of its own, and holds the snapshot of the
  base.
- A cell whose copies might not fit in what is free, each counted as twice the base
  because SQLite can double the buffer of one that gains a page, is not run, and says
  so. The same holds for the copies of a file and what is free on the disk.

### Processes that each load one base

1, 4 and 12 processes, started fresh, import the same modules. Then each loads the
base, all at once, and when the last has it each does the same reads, all at once:
1,000 rows by rowid over all tables, and one table read whole. Every arm reads on
one connection that is kept, which with forklite is a `Fork`, as someone who reads
many rows would; a query of the snapshot takes one from the pool each time. Between
two steps they wait, and the process that started them reads the memory of all in
one sweep.

| Arm | What it does |
|---|---|
| `forklite.load` | loads the file |
| `forklite.loads` | reads the file into `bytes` and loads those, which are dropped after. It takes nothing but `bytes` |
| `deserialize`, mapping | the standard `sqlite3` module, which copies from a mapping of the file |
| `deserialize`, bytes | the same from `bytes` the file was read into |
| stock on the file | the standard module on the file itself, opened as immutable and mapped. For reads alone: nothing can be written |

- The reads are timed beside the load because the mapped file is not loaded: what
  it costs is in the reads. In every arm the schema has been read when the load
  ends: a `Fork` reads it as it opens, and the stock arms are asked for one row of
  `sqlite_schema` at the end of theirs.
- The rows each process read, in the runs of time too, are held to those of the
  file by a checksum. In the timed runs it is made when the clock has stopped. A
  cell with other rows, with a process that died, or with one that did not answer
  in ten minutes has no figure and says why. An arm that did not answer once is
  not started again in that run.
- The share of the processors that was in use is written down before each round and
  after it, when no process of the run is there.
- **The total** on Linux is the sum of `Pss`. Windows has no such figure: the
  total is the sum of the private working sets, and the sum of the working sets,
  which counts a shared page once in each process, is the bound above it.
- `each` is the median of the processes of a round, `the last` the slowest of them.
  `all` is the sum. The record has the peak and what was allocated for 4 and 12
  processes too.
- **A cell that would not fit** is not started. What one process takes is measured
  first, without the pages of a mapped file, which are of the cache of the system,
  and as many of them have to fit in the memory that is free with 1 GiB left over.
  On Windows "free" is also held to what may still be committed.

- **What the figures say of the arms.** On one process a load by forklite takes 1.2
  times as long as `deserialize` from a mapping, and 1.5 to 1.8 times as long as
  from `bytes`. On 4 and 12 processes it falls further behind the mapping, 1.6 to 2
  times. The reads take 1.3 to 1.4 times as long at 10 MB on one process and about
  1.1 times at 100 MB, and at 1 GB there is no difference. Each process has the
  whole base for itself in all four, and forklite takes 8 to 9% more for it than
  `deserialize`: 1,078 MiB against 992 at 1 GB. `loads` holds the file and the pages
  at once, and its peak is about twice the base.
- **The file itself** opens in 2 ms or less and adds next to nothing to the private
  memory of a process. Its reads are slower than those of forklite at 1 GB, by 1.5
  times on one process and 1.3 on twelve, and the time to load is never earned back
  in these reads. For processes that only read, it is the better way.
- **The rounds of some cells are far apart.** For the reads and the loads of 4 and
  12 processes up to two thirds of the median lie between the least and the most,
  and the record has both. No difference between two cells whose rounds overlap is
  called one here.

Time, milliseconds:

| Base | Processes | | `forklite.load` | `forklite.loads` | `deserialize`, mapping | `deserialize`, bytes | stock on the file |
|---|---|---|---|---|---|---|---|
| 10 MB | 1 | load | 6.9 | 6.9 | 5.9 | 4.5 | 0.6 |
| | | the reads | 5.3 | 5.3 | 3.9 | 4.0 | 4.2 |
| | 4 | load, the last | 10.7 | 10.5 | 6.4 | 6.9 | 1.0 |
| | | the reads, the last | 6.9 | 6.0 | 4.7 | 4.6 | 4.6 |
| | 12 | load, the last | 20.0 | 20.2 | 12.6 | 16.0 | 2.0 |
| | | the reads, the last | 11.0 | 11.0 | 8.5 | 8.2 | 7.8 |
| 100 MB | 1 | load | 65.2 | 66.8 | 54.9 | 37.0 | 0.6 |
| | | the reads | 8.2 | 8.7 | 7.3 | 7.2 | 9.5 |
| | 4 | load, the last | 93.9 | 97.3 | 56.0 | 64.0 | 1.0 |
| | | the reads, the last | 9.1 | 9.6 | 7.9 | 8.2 | 10.5 |
| | 12 | load, the last | 195 | 197 | 99.4 | 166 | 1.9 |
| | | the reads, the last | 17.7 | 17.7 | 15.6 | 15.2 | 18.2 |
| 1 GB | 1 | load | 651 | 674 | 542 | 357 | 0.7 |
| | | the reads | 37.8 | 38.0 | 36.6 | 36.7 | 56.4 |
| | 4 | load, the last | 970 | 865 | 567 | 641 | 1.0 |
| | | the reads, the last | 39.6 | 39.7 | 37.8 | 40.6 | 59.3 |
| | 12 | load, the last | 2,200 | not run | 1,288 | not run | 2.0 |
| | | the reads, the last | 81.5 | not run | 80.1 | not run | 105 |

Memory, MiB:

| Base | Processes | | `forklite.load` | `forklite.loads` | `deserialize`, mapping | `deserialize`, bytes | stock on the file |
|---|---|---|---|---|---|---|---|
| 10 MB | 1 | after the imports, private | 15.4 | 15.2 | 15.1 | 15.4 | 15.4 |
| | | peak of the load, committed | 29.3 | 37.8 | 27.3 | 37.4 | 17.7 |
| | | added by the load, private | 10.9 | 10.7 | 10.1 | 10.1 | 0.0 |
| | | added by the load, allocated | 9.9 | 9.9 | - | - | - |
| | | after the reads, private | 27.4 | 27.0 | 27.4 | 27.4 | 15.5 |
| | 4 | added by the load, private, each | 10.8 | 10.8 | 10.1 | 10.1 | 0.2 |
| | | after the reads, private, each | 27.2 | 27.2 | 27.4 | 27.4 | 15.4 |
| | | after the reads, private, all | 109 | 109 | 110 | 110 | 61.6 |
| | | after the reads, resident, all: the bound above | 159 | 159 | 158 | 158 | 124 |
| | 12 | added by the load, private, each | 10.8 | 10.8 | 10.1 | 10.1 | 0.2 |
| | | after the reads, private, each | 27.3 | 27.3 | 27.3 | 27.3 | 15.5 |
| | | after the reads, private, all | 327 | 327 | 328 | 328 | 186 |
| | | after the reads, resident, all: the bound above | 476 | 476 | 474 | 473 | 373 |
| 100 MB | 1 | after the imports, private | 15.4 | 15.2 | 15.3 | 15.2 | 15.3 |
| | | peak of the load, committed | 134 | 228 | 117 | 216 | 17.7 |
| | | added by the load, private | 108 | 108 | 99.3 | 99.3 | 0.2 |
| | | added by the load, allocated | 99.1 | 99.1 | - | - | - |
| | | after the reads, private | 124 | 124 | 117 | 116 | 15.5 |
| | 4 | added by the load, private, each | 108 | 108 | 99.3 | 99.2 | 0.2 |
| | | after the reads, private, each | 124 | 124 | 116 | 117 | 15.4 |
| | | after the reads, private, all | 497 | 496 | 466 | 466 | 61.8 |
| | | after the reads, resident, all: the bound above | 547 | 546 | 514 | 515 | 144 |
| | 12 | added by the load, private, each | 108 | 108 | 99.3 | 99.3 | 0.2 |
| | | after the reads, private, each | 124 | 124 | 117 | 117 | 15.4 |
| | | after the reads, private, all | 1,490 | 1,491 | 1,398 | 1,398 | 186 |
| | | after the reads, resident, all: the bound above | 1,640 | 1,640 | 1,544 | 1,544 | 432 |
| 1 GB | 1 | after the imports, private | 15.1 | 15.4 | 15.1 | 15.1 | 15.3 |
| | | peak of the load, committed | 1,193 | 2,123 | 1,013 | 2,005 | 19.3 |
| | | added by the load, private | 1,078 | 1,078 | 992 | 992 | 0.2 |
| | | added by the load, allocated | 992 | 992 | - | - | - |
| | | after the reads, private | 1,094 | 1,094 | 1,009 | 1,010 | 15.4 |
| | 4 | added by the load, private, each | 1,078 | 1,078 | 992 | 992 | 0.2 |
| | | after the reads, private, each | 1,094 | 1,094 | 1,010 | 1,010 | 15.5 |
| | | after the reads, private, all | 4,378 | 4,377 | 4,038 | 4,038 | 62.0 |
| | | after the reads, resident, all: the bound above | 4,428 | 4,427 | 4,087 | 4,087 | 312 |
| | 12 | added by the load, private, each | 1,078 | not run | 992 | not run | 0.2 |
| | | after the reads, private, each | 1,094 | not run | 1,010 | not run | 15.4 |
| | | after the reads, private, all | 13,133 | not run | 12,115 | not run | 185 |
| | | after the reads, resident, all: the bound above | 13,282 | not run | 12,260 | not run | 936 |

### A suite that pytest runs

The figures above are of the mechanism in a loop. These are of whole suites, run by
pytest in a process of its own, and the two are never in one table. A suite has 1,000
tests in files of fifty, made from the tests and the ways of the loop. It is run on a
base of 10 MB with 20 tables where nothing else is said.

- **Each way is a pair of fixtures**: the base is one of the session, and the state one
  of each test. For a fork it is the plugin of the package, where a test asks for
  `forklite_fork` and the suite defines `forklite_base`. A fork is measured a second
  time by a pair written by hand, only to tell what the plugin adds to it.
- **What is timed.** The process, from outside, from its start to its end. Setup, call
  and teardown are what pytest's own reports say of each test, with what pytest itself
  does in each phase. The base is loaded in the setup of the first test. What is left
  of the process is Python and pytest starting, the tests collected, and what pytest
  does between two phases.
- **The floor.** A suite with nothing in its tests stands first, on every way, and
  above it two with no database: pytest alone, and with the modules every other suite
  here imports. A suite imports all the ways, forklite among them, whichever it uses.
  To take one suite from another, take the times of the process: tests a second do not
  subtract. A suite whose tests are not empty also reads, once, the rows they should
  answer, which is in that difference.
- **The tests hold what they read.** Each compares its rows with those the same
  statements read on a copy of the base of its own. After the last test one more state
  is looked at: its schema, the number of rows and two sums of each table, as around
  each cell of the loop, and that it refuses a row without its parent. The time of the
  look is taken off that of the process. A leak that changes none of these, such as one
  of a text no test reads, is not found by the suite that is timed. Before it, the
  fixtures of each way run six tests under pytest on the base of 1 MB that compare
  dumps of all of it. A suite in which something did not pass, or in which another
  number of tests ran, has no figure and ends the run.
  `bench/python/test_suites.py` plants a fork shared by all tests, fixtures that leak a
  row from the first test on or from the seventh, that lose one, that commit nothing or
  that turn the foreign keys off, and each is found.
- pytest runs as it comes, with the files it compiled in an earlier run, and with no
  other plugin than those named here.

**Nothing in the tests**, the floor under every table below:

| Suite | The process | Tests a second | The base loaded | Setup, p50 | Call, p50 | Teardown, p50 | All phases of all tests |
|---|---|---|---|---|---|---|---|
| No database, pytest alone | 1.05 s | 948 | none | 76.7 µs | 76.8 µs | 76.9 µs | 237 ms |
| No database, the imports of the others | 1.13 s | 885 | none | 78.1 µs | 78.5 µs | 78.1 µs | 242 ms |
| Stock, `BEGIN` and `ROLLBACK` | 1.18 s | 846 | 12.8 ms | 118 µs | 79.2 µs | 90.2 µs | 307 ms |
| Stock, the same, commits as savepoints | 1.17 s | 858 | 12.8 ms | 116 µs | 79.2 µs | 90.3 µs | 308 ms |
| Stock, `deserialize` | 2.90 s | 345 | 4.29 ms | 1.29 ms | 87.9 µs | 436 µs | 1.85 s |
| Stock, backup from a template | 4.91 s | 204 | 17.2 ms | 3.80 ms | 90.8 µs | 813 µs | 3.98 s |
| Stock, copy of a file | 5.83 s | 172 | 7.53 ms | 3.94 ms | 103 µs | 677 µs | 4.82 s |
| Stock, schema and rows written again | 50.0 s | 20 | 71.6 ms | 47.5 ms | 112 µs | 421 µs | 49.1 s |
| forklite, a fork, by its plugin | 1.44 s | 695 | 7.18 ms | 313 µs | 86.6 µs | 113 µs | 531 ms |
| forklite, a fork, by a fixture written by hand | 1.38 s | 727 | 7.27 ms | 263 µs | 85.1 µs | 112 µs | 477 ms |
| forklite, a pooled transaction | 1.20 s | 836 | 7.24 ms | 119 µs | 79.6 µs | 95.2 µs | 310 ms |
| forklite, an episode | 1.17 s | 858 | 6.80 ms | 116 µs | 79.2 µs | 86.4 µs | 296 ms |

"The base loaded" is the whole setup of the first test, with its state in it.

**By what the test does.** Tests a second, with the time of the process in parentheses:

| Suite | Nothing | Read | Write | Commit |
|---|---|---|---|---|
| Stock, `BEGIN` and `ROLLBACK` | 846 (1.18 s) | 792 (1.26 s) | 741 (1.35 s) | cannot |
| Stock, the same, commits as savepoints | 858 (1.17 s) | 792 (1.26 s) | 753 (1.33 s) | 723 (1.38 s) |
| Stock, `deserialize` | 345 (2.90 s) | 325 (3.07 s) | 282 (3.55 s) | 269 (3.72 s) |
| Stock, backup from a template | 204 (4.91 s) | 200 (5.00 s) | 213 (4.69 s) | 207 (4.84 s) |
| Stock, copy of a file | 172 (5.83 s) | not run | not run | 157 (6.38 s) |
| Stock, schema and rows written again | 20 (50.0 s) | not run | not run | not run |
| forklite, a fork, by its plugin | 695 (1.44 s) | 656 (1.52 s) | 596 (1.68 s) | 613 (1.63 s) |
| forklite, a fork, by a fixture written by hand | 727 (1.38 s) | 684 (1.46 s) | 634 (1.58 s) | 634 (1.58 s) |
| forklite, a pooled transaction | 836 (1.20 s) | 787 (1.27 s) | 723 (1.38 s) | 725 (1.38 s) |
| forklite, an episode | 858 (1.17 s) | 777 (1.29 s) | 710 (1.41 s) | 711 (1.41 s) |

**The test with a second connection**, which forklite cannot run, on the base of 1 MB.
Three ways can:

| Suite | The process | Tests a second | Setup, p50 | Call, p50 | Teardown, p50 |
|---|---|---|---|---|---|
| Stock, backup from a template | 2.42 s | 413 | 704 µs | 522 µs | 182 µs |
| Stock, copy of a file | 4.48 s | 223 | 2.03 ms | 965 µs | 414 µs |
| Stock, schema and rows written again | 7.88 s | 127 | 6.22 ms | 414 µs | 276 µs |
| All the others, forklite among them | cannot | | | | |

**By size**, for the test that commits. Tests a second, with setup, call and teardown
of one test in parentheses, each a p50:

| Suite | 1 MB | 10 MB | 100 MB |
|---|---|---|---|
| Stock, `BEGIN` and `ROLLBACK` | cannot | cannot | cannot |
| Stock, the same, commits as savepoints | 783 (121 µs, 163 µs, 101 µs) | 723 (124 µs, 208 µs, 114 µs) | 663 (124 µs, 220 µs, 124 µs) |
| Stock, `deserialize` | 557 (335 µs, 314 µs, 162 µs) | 269 (1.31 ms, 361 µs, 468 µs) | 35 (13.0 ms, 14.2 ms, 3.16 ms) |
| Stock, backup from a template | 618 (232 µs, 313 µs, 141 µs) | 207 (2.61 ms, 431 µs, 599 µs) | 31 (22.0 ms, 496 µs, 4.11 ms) |
| Stock, copy of a file | 257 (1.96 ms, 495 µs, 405 µs) | 157 (3.92 ms, 673 µs, 764 µs) | not run |
| Stock, schema and rows written again | 141 (5.66 ms, 236 µs, 184 µs) | not run | not run |
| forklite, a fork, by its plugin | 632 (316 µs, 209 µs, 122 µs) | 613 (321 µs, 246 µs, 126 µs) | 566 (322 µs, 292 µs, 135 µs) |
| forklite, a pooled transaction | 755 (126 µs, 212 µs, 93.3 µs) | 725 (129 µs, 247 µs, 95.0 µs) | 656 (132 µs, 298 µs, 96.4 µs) |
| forklite, an episode | 750 (122 µs, 230 µs, 94.2 µs) | 711 (123 µs, 264 µs, 94.3 µs) | 650 (125 µs, 317 µs, 95.4 µs) |

- **pytest is most of a suite of short tests.** With nothing in them 1,000 tests
  take 1.05 s with no database, and 1.13 s with the imports the others make.
- **One stock connection that is rolled back, a pooled transaction and an episode
  are not told apart by the time of the process**, which for each test is within 7%.
  By the phases the call of a test that commits is 19 to 44% longer on forklite than
  with savepoints. Its teardown is 17 to 23% shorter at 10 and 100 MB, and at 1 MB
  not told apart.
- **A fork for each test takes 17 to 26% longer than savepoints on one connection**,
  from 0.25 to 0.35 s for the 1,000 tests. What the plugin has over a fixture
  written by hand is 0.05 to 0.1 ms of a test, in that time.
- **Against a copy for each test it depends on the size.** With the commit at 10 MB
  the copies take 2.3 to 3.9 times as long as a fork, and at 100 MB 16 and 18 times.
  At 1 MB the two copies in memory are not told apart from it: 1.62 and 1.80 s, and
  1.58 s for the fork.
- **The backup at 10 MB costs more here than in the loop**, and why was not looked
  for. Its suite that commits takes 3.7 ms a test beyond that with no database, and
  the loop 1.4, by its mean. On the same basis the other ways take 0.1 to 0.4 ms
  more than in the loop, which is the part of pytest in the two fixtures, and at 100
  MB both copies are within 12% of it. At its cost in the loop the backup would take
  about 2.7 s for this suite, 1.7 times what the fork does, and that is the figure
  to judge it by. Its rounds are far apart as well: 4.3 to 5.1 s at 10 MB, and 31 to
  43 s at 100 MB.

### Workers

The same suites under pytest-xdist, with 1, 2, 4 and 8 workers and with none, where
xdist is not loaded. Every worker is a process that loads a base of its own, 10 MB
here. Two suites of 1,000 tests that wait on nothing: in one a test writes twenty rows,
commits and ends, and in the other it also computes for about 8 ms in Python,
as a test does that calls its application. With no database that work is all a test
does, which says what the workers themselves can give on this computer. The ways are
the cheapest of the stock ones that hold a commit, one that copies the base for each
test, and the fork.

Tests a second:

| Tests | Suite | No workers | 1 | 2 | 4 | 8 |
|---|---|---|---|---|---|---|
| A commit | No database, and nothing in the tests | 932 | 514 | 577 | 507 | 386 |
| | Stock, commits as savepoints | 750 | 453 | 521 | 488 | 371 |
| | Stock, `deserialize` | 271 | 216 | 301 | 318 | 277 |
| | forklite, a fork, by its plugin | 606 | 395 | 487 | 472 | 349 |
| A commit and some work | No database, the work alone | 110 | 101 | 173 | 231 | 244 |
| | Stock, commits as savepoints | 108 | 99 | 166 | 238 | 235 |
| | Stock, `deserialize` | 85 | 78 | 138 | 192 | 208 |
| | forklite, a fork, by its plugin | 103 | 95 | 164 | 233 | 233 |

What it takes before the first test, on the suite of the fork that commits:

| | No workers | 1 | 2 | 4 | 8 |
|---|---|---|---|---|---|
| The process | 1.65 s | 2.53 s | 2.06 s | 2.12 s | 2.87 s |
| From the first worker started to the last ready | none | 549 ms | 664 ms | 971 ms | 1.63 s |
| and to the last that has collected the tests | none | 697 ms | 811 ms | 1.12 s | 1.78 s |
| The base loaded, the slowest worker | 7.19 ms | 7.27 ms | 8.57 ms | 11.2 ms | 16.7 ms |

- The two times of the start are read in the process that starts the workers, at the
  hooks xdist calls there. They are inside the time of the process. A worker is ready
  when it has imported `conftest.py` and with it all the ways, so forklite is in that
  time in the stock suites too.
- A run in which a worker died has no figure, though xdist starts another in its place
  and every test then passes. Each worker looks at one more state after its last test,
  all at one time, and the longest look is taken off the time of the process.
- One worker against none is what xdist costs and gains nothing by.
- The tests are handed out as xdist does when it is told nothing else.
- What each worker holds in memory is [below](#processes-that-each-load-one-base), of
  processes that import less than a worker does.
- **With tests this short workers cost more than they give.** No workers is the
  fastest for the fork and for savepoints: with two, the best of the others, the
  suite takes 25% and 44% longer. Only `deserialize`, whose tests take longest,
  gains: 17%, with four.
- **With 8 ms of work in each test** four workers do 2.1 to 2.3 times as many tests
  a second as none, and eight no more than four. There the fork, the savepoints and
  the suite with no database are not told apart. `deserialize` is 11 to 18% behind
  the fork.
- One round of the savepoints that commit, with one worker, took 3.4 s, and the two
  others 2.2 s. No other cell of these tables is so far apart.

### A chain of states

Eight states, each made from the one before it, as fixtures make them that start
from other fixtures. A state adds rows to a table of its own and writes its number
in one row. On each come the tests: a test reads which state it is at, writes 20
rows in one transaction, commits, and reads them back. The time is of the whole of
it: the base loaded from its file, the states made, and every test with the state
it was given made and let go. What each test read is held to what the same
statements read on a copy of the file, and a test that reads other rows ends the run.
Before that a checker holds every way, on 1 MB and by dumps, to what a test finds and to
what it leaves committed, and to refusing a row with no parent. When the tests are over,
with the clock stopped, the number of rows and the sums of the columns of each state are
held to those it had. For savepoints on one connection that rolls the states back before
the end, which is then not in its total: about 5% of it at 10 MB, by a trial that is not
in the record.

| Way | What it keeps for a state | What it rules out |
|---|---|---|
| Stock, the state made again for each test | nothing: a copy of the base, and all steps up to the state, for each test | a second connection to the state |
| Stock, a template file for each state | a file, copied for each test | |
| Stock, an image of each state, `deserialize` | the bytes of `serialize()` | a second connection to the state |
| Stock, a connection for each state, backup | a database in memory | |
| Stock, a connection for each state, each test rolled back on it, its commit a savepoint | a database in memory | a second connection, `BEGIN` or `COMMIT` in the SQL of the test, two tests at once on one state |
| Stock, one connection, savepoints for states and commits | the way back to it | the same, and two states at once |
| forklite, a snapshot for each state, a `Fork` for each test | the pages it does not share with the one before | a second connection |
| forklite, the same, a pooled transaction for each test, under `"trusted"` | the same | a second connection, and `BEGIN` or `COMMIT` in the SQL of the test |

- **Savepoints hold one line of states**, which is all that tests in the order of the
  states ask. A state is made when a test first asks for it. To go back to an earlier
  one the later are rolled back, and made again when they are next asked for: so the
  order of the tests is a cost there and nowhere else, and it is measured on its own.
- **A connection kept for each state copies nothing for a test**, and the order is nothing
  to it. It pays in memory, with a whole database for each state. Where no test says
  `BEGIN` or `COMMIT` and that memory is there, it is the stock way to beat.
- **The template files have fewer tests**, 3 on each state and 1 at 100 MB, to spare the
  disk: a run of `scenarios.py` writes about 24 GB as it is. So the time of each test is
  given for them and no total.

Milliseconds for all of it, and in parentheses microseconds for each test. That of
each test is without what came before the first and without letting go of the base
and the states at the end. The end is in the total, and is most for a connection for
each state: 15% of it at 100 MB, where the tests are rolled back. The template files
have no total, and by a trial that is not in the record their end would be up to a
fifth more on each of their few tests. 20 tables, 100 tests on each state and, at
100 MB, 20:

| Way | 10 MB, 100 rows more in each state | 1 MB | 100 MB, 160 tests in all | 10 MB, 1,000 rows more |
|---|---|---|---|---|
| Stock, the state made again | 3,495 (4,366) | 1,057 (1,321) | 5,362 (33,360) | 8,822 (11,020) |
| Stock, a template file for each state | - (4,929) | - (2,597) | - (28,100) | - (5,209) |
| Stock, an image of each state | 1,869 (2,285) | 413 (508) | 4,720 (27,190) | 2,026 (2,466) |
| Stock, a connection for each state, backup | 1,098 (1,326) | 271 (329) | 4,063 (21,460) | 1,290 (1,547) |
| Stock, a connection for each state, tests rolled back | 123 (115) | 62.2 (71.7) | 625 (205) | 140 (116) |
| Stock, savepoints on one connection | 115 (128) | 125 (154) | 133 (212) | 141 (147) |
| forklite, a fork | 226 (275) | 191 (236) | 95.8 (333) | 237 (274) |
| forklite, a pooled transaction | 99.5 (117) | 66.5 (80.6) | 70.5 (172) | 112 (116) |

The same at 10 MB with the 800 tests in a mixed order. Of the stock ways these are the two
that copy nothing for a test:

| Way | In the order of the states | Mixed |
|---|---|---|
| Stock, a connection for each state, tests rolled back | 123 | 129 |
| Stock, savepoints on one connection | 115 | 390 |
| forklite, a fork | 226 | 228 |
| forklite, a pooled transaction | 99.5 | 101 |

- **A pooled transaction on a snapshot is the fastest or beside it.** At 1 MB it is
  not told apart from a connection for each state. At 10 MB it takes a fifth less
  than that, and is not told apart from savepoints on one connection. With 1,000
  rows more it takes a fifth less than both.
- **At 100 MB what counts is making the states.** Before the first test forklite
  takes 40 ms, savepoints 85 and a connection for each state 499. With 160 tests in
  all the pooled transaction then takes half the time of the savepoints, and a ninth
  of that of the connections. One of its three rounds took 95 ms, and the two others
  70.
- **A fork for each test is slower than the stock ways that copy nothing**: against
  a connection for each state it takes 1.8 times as long at 10 MB and 3.1 at 1 MB,
  and against savepoints on one connection 2 and 1.5 times. At 100 MB it is ahead of
  both, but only by the states: each of its tests takes 1.6 times as long, and by
  these figures a few hundred tests more would turn that round against the
  savepoints.
- **Against a copy for each test** it is faster at every size: the fastest copy
  takes 1.4 times as long as the fork at 1 MB, 4.9 times at 10 MB and 42 times at
  100 MB.
- **The order is nothing to a snapshot or to a connection for each state.** To
  savepoints on one connection the mixed order costs 3.4 times what the other does.

**What the eight states hold together**, in a process of its own that makes them and
runs 20 tests on each, one for the template files. Private memory, MiB, and beside it what
is not in it:

| Way | 10 MB: with the base | With the states | 100 MB: with the base | With the states | 10 MB, 1,000 rows more: with the states | Elsewhere |
|---|---|---|---|---|---|---|
| Stock, the state made again | 38.1 | 38.2 | 127 | 128 | 39.3 | no state is kept |
| Stock, a template file for each state | 28.0 | 28.6 | not run | not run | 28.8 | on the disk 80.6 and, with 1,000 rows more, 88.3 |
| Stock, an image of each state | 41.7 | 109 | 144 | 823 | 118 | |
| Stock, a connection for each state, backup | 41.8 | 134 | 144 | 1,052 | 144 | |
| Stock, the same, tests rolled back | 41.9 | 132 | 144 | 956 | 138 | |
| Stock, savepoints on one connection | 41.3 | 61.1 | 144 | 181 | 62.2 | one can be used at a time |
| forklite, a fork | 38.9 | 40.5 | 136 | 138 | 43.6 | allocated 10.6, 99.7 and 12.4 |
| forklite, a pooled transaction | 38.9 | 40.3 | 136 | 138 | 43.4 | allocated 10.6, 99.7 and 12.4 |

What savepoints on one connection hold grows with the tests that run on it, so more
tests than these hold more there. The record has the peak from the base to the last
test as well. Before there is any base a process has 28 MiB, which is in every cell.

The eight states add 2.3 MiB to the process at 100 MB on forklite, and 812 MiB as a
connection each. That is what a connection for each state pays for the times above.
Savepoints add 37 MiB there.

### A state machine under Hypothesis

A machine with three rules, which change, remove and add a row, each in a transaction,
and an invariant that reads the rows and holds them to a model after every step. Each
example starts at the base. The rows it touches are a few of one table, so that a rule
often meets what another did.

- **The examples are the same on every way.** The seed is one, the only phase of
  Hypothesis is the one that generates, and it remembers no example. What each example
  draws is kept, and a digest of it is held to that of the machine with no database: a
  way that drew others ends the run. The record has the digest, the examples and the
  steps.
- **The floor is the machine with a `dict` in the place of the database**: Hypothesis,
  the rules and the model. No way can be faster but by noise.
- Before anything is timed each example is held by dumps, on 1 MB: it finds the base, and it
  leaves committed what the same transactions leave on a stock copy. After each timed run the
  number of rows and the sums of the columns are those of the file.
- The health checks of Hypothesis are off, as they go by time and would end the run of a
  slow way alone. So is its deadline.

Each figure is of a run of about a hundred examples. Examples a second, and steps a
second in parentheses:

| Way | 10 MB, 20 steps at the most | 100 MB | 10 MB, 100 steps |
|---|---|---|---|
| No database, the machine alone | 393 (7,332) | 395 (7,377) | 93 (9,327) |
| Stock, `ROLLBACK`, commits as savepoints | 356 (6,647) | 354 (6,602) | 85 (8,504) |
| Stock, `deserialize` | 178 (3,321) | 34 (632) | 67 (6,749) |
| Stock, backup from a template | 236 (4,406) | 42 (784) | 74 (7,435) |
| Stock, copy of a file | 95 (1,781) | not run | not run |
| forklite, a fork | 326 (6,079) | 321 (5,988) | 83 (8,300) |
| forklite, a pooled transaction | 335 (6,245) | 333 (6,223) | 79 (7,928) |
| forklite, an episode | 315 (5,884) | 314 (5,855) | 74 (7,378) |

`BEGIN` and `ROLLBACK` alone cannot run it, as the machine commits. The recipe with
savepoints can, as long as neither the rules nor the code under test say `BEGIN` or
`COMMIT`. To write the schema and the rows again for each example is not run, to keep the
run short: it is [above](#one-test) for one test. The copy of a file is run in one cell
alone, to spare the disk.

- **No way of forklite is faster than savepoints on one connection.** At 20 steps
  the pooled transaction is 6% behind, the fork 8 to 9% and the episode 11 to 12%:
  less than what this page calls a difference, but the same at both sizes. With 100
  steps they are 7, 2 and 13% behind.
- **Against a copy for each example** the fork does 1.4 to 3.4 times as many at 10
  MB, and 7.6 and 9.5 times as many at 100 MB. With examples of 100 steps at 10 MB
  only 1.1 and 1.2 times: each example then spreads the cost of its state over more
  steps.

### What an expectation adds to a diff

A test says which rows changed and that no other did. What `forklite.testing` takes for
that is the diff, the coverage of the diff, and its own work for each row that is named.
10 MB in ten tables, the middle pair of the [diffs](#a-diff), with the rows that changed
in one table. The two states are there before the clock starts, on every side. p50.
The record is that of `bench/results/python/changes/`:

| | 1 row | 10 rows | 100 rows | 1,000 rows |
|---|---|---|---|---|
| `Snapshot.diff` alone | 26.6 ms | 26.1 ms | 26.1 ms | 26.6 ms |
| `Snapshot.diff_preview`, with its default limits | 38.6 ms | 40.3 ms | 36.0 ms | 34.9 ms |
| `Snapshot.diff_coverage` alone | 1.00 ms | 1.00 ms | 1.01 ms | 1.01 ms |
| **The check holds** | | | | |
| `Changes`, each row named, and `no_other` | 27.1 ms | 27.4 ms | 28.9 ms | 43.1 ms |
| `Snapshot.diff`, its rows compared by hand | 26.1 ms | 26.0 ms | 26.2 ms | 26.8 ms |
| Stock, a `FULL JOIN` of each table | 17.6 ms | 17.6 ms | 17.8 ms | 18.5 ms |
| Stock, `EXCEPT` both ways | 56.7 ms | 57.6 ms | 55.9 ms | 56.9 ms |
| Stock, the rows read, and `total_changes` | 3.20 µs | 19.9 µs | 189 µs | 1.85 ms |
| **One row is not named, and it fails** | | | | |
| `Changes` | 27.2 ms | 27.4 ms | 29.3 ms | 42.9 ms |
| `Snapshot.diff`, by hand | 26.7 ms | 26.2 ms | 26.3 ms | 28.3 ms |
| Stock, a `FULL JOIN` | 17.6 ms | 17.6 ms | 17.9 ms | 19.7 ms |
| Stock, `EXCEPT` | 57.5 ms | 57.9 ms | 57.6 ms | 59.9 ms |
| Stock, `total_changes` | 1.70 µs | 18.4 µs | 187 µs | 1.86 ms |

- **`total_changes` reads no table, and is not the same check.** It is SQLite's count of
  the rows a connection wrote. It needs the connection the code ran on, and says neither
  which other row was written nor whether it differs now: a row written with the value it
  had counts, and so does what a trigger or a foreign key wrote. Where that is enough it
  is by far the cheapest.
- **The two that compare in stock SQL need the state before**, as a copy of the database
  attached to the connection. That copy is not in the time. They take `1` and `1.0` for
  one value, and need the names of the columns or a table with the same columns in both.
- **Each check is held to three cases before it is timed**: the rows that changed, for
  which it has to hold, and one row left out and one row with another value, for which it
  has to fail; with 1,000 rows, on 100 of them. That each timed call holds or fails as it
  should is checked at every number of rows. The time of one that fails has the making of
  its message in it.
- **`Changes` adds 5% to the diff at 10 rows, 11% at 100 and 62% at 1,000.** It looks each
  row up by its content, so its own work grows with the rows that are named and not with
  their square. In `bench/results/python/expectations.txt`, the record before this one, it
  compared each row it was told of with all that changed: 37.6 ms with 100 rows, and 951 ms
  with 1,000.
- **The `FULL JOIN` is the faster comparison**: at each number of rows it takes
  about two thirds of the time of `Snapshot.diff`. `EXCEPT` takes twice as long as
  the diff.
- **`diff_preview` takes longer than the diff**, 1.3 to 1.5 times. It bounds what
  comes back, and not the time.

A cell has 10 to 1,000 samples in a round, by what one takes, and the record says how many.

### What keeping a failure costs

Each figure is of a process of pytest on a suite written for it, with
`forklite.pytest_plugin` and no other plugin. The time of a test is taken around all that
pytest and the plugin do for it, the report of its failure and the writing of the files
included. Three tests that take the base and open no fork come first, so the load of the
base is in no test that is timed. A round has two processes, each with 5 tests that fail. A
run keeps 256 MiB at the most, so at 100 MB a process has one, and that figure is of two
tests a round. After each run the files are held to the base and to the rows the test wrote.
The median test, in milliseconds:

| Base, and the rows a test changed | Without `--forklite-keep` | With it |
|---|---|---|
| 10 MB, 20 rows | 1.96 | 18.6 |
| 1 MB, 20 rows | 2.08 | 8.79 |
| 100 MB, 20 rows | 2.29 | 117 |
| 10 MB, none | 2.02 | 19.5 |
| 10 MB, 1,000 rows | 3.10 | 19.6 |

A suite of 500 tests in which nothing fails, at 10 MB:

| | The median test | The tests together | The process |
|---|---|---|---|
| A fixture of the suite that opens a fork, no plugin | 766 µs | 391 ms | 882 ms |
| The plugin, without the option | 809 µs | 415 ms | 910 ms |
| With `--forklite-keep` | 820 µs | 423 ms | 930 ms |

With the option the plugin takes a snapshot of every fork as its test ends, because
nobody knows yet whether pytest will report a failure.

- **What a kept failure costs goes by the size of the base** and not by what the
  test changed, as the files hold all of it: 7 ms more at 1 MB, 17 at 10 MB and 115
  at 100 MB.
- **A test that passes pays little**: the plugin adds 43 µs to the median test of
  766, and the option 11 more. Both are under what this page calls a difference.

### What this section does not cover

- **Suites of one shape.** 1,000 short tests of one kind, in files of fifty, with no
  class, no parameter, no mark and no fixture but the two. What starts once weighs less
  in a longer suite, and more in a shorter one.
- **A suite at 1 GB, or with 200 tables**, was not run, nor one that commits twice or
  changes the schema: those two are in the loop alone. The rows are written again for
  1,000 tests on 1 MB, and at 10 MB only with nothing in the tests.
- **The copy of a file at 100 MB**: a thousand of them are 104 GB written to the disk.
  The loop has it. At 10 MB it is run with nothing in the tests and with the commit.
- **The first run of a suite**, where pytest compiles its files, and the plugins of
  other packages, which are turned off here.
- **Tests that wait**, on a clock or a network, which gain the most from workers. Other
  bases under workers than 10 MB, and other ways of handing out the tests.
- **What writes the figures down** is a plugin of the scripts, which adds a few calls
  to each test, the same in every suite.
- **A chain that branches**, a state that needs a query to be made, and states made by
  slow code. A step here is one transaction of rows: where a step takes a second, making
  the states again costs that second for each test, and the other ways once.
- **The chain at 100 MB has 20 tests on each state** and not 100, to keep the run
  short, so its total is not to be read beside the others. The time of each test is. The
  template files have one sample a round there and at every size.
- **The chain on several threads or processes.** Each state is used by one test at a time.
- **pytest**: the chain and the state machine are called in a loop. Its fixtures are not in
  them.
- **An example that fails.** Hypothesis then shrinks it, which runs many more examples, and
  this is not measured. Nor are its other phases, or a machine whose rules draw more.
- **The rate of a state machine is mostly that of Hypothesis** where the rules are as short
  as these. With longer SQL the share of the database grows.
- **An expectation by the size of the base**: what grows with it is the diff, which is
  [above](#a-diff). So are rows of other lengths. Only updated rows are named, and in one
  table; inserted and deleted rows are not timed.
- **A stock way to keep a failure.** None is measured, and the tables compare the plugin with
  itself alone. A suite in which each test has a copy of a file keeps its failure by not
  deleting it, at almost no cost: what it pays is the copy, for every test.
- **The disk.** The files are written to the disk the run is on and not waited for beyond
  what `save` does; a virus scanner that looks at each new file is in the time.
- **One computer, under Windows.** The copy of a file has in it what the file
  system and a virus scanner do to a new file. Nothing is read on macOS.
- **A cloning copy, forkdb and Offshoot** were not run.
- **The loading of the base** is before the clock where a test or a state is timed.
  It is timed for the processes, with the file in the cache of the system: a first
  load from the disk was not measured.
- **Few statements, all short.** The tests are a handful of statements on the tables
  of the base, and no test runs a long query. How many of them a connection still has
  compiled is said above, and is another number in a suite with other SQL.
- **What of the gap between the two sides is the storage, the page cache, the
  binding or the build** is not told apart. What the number of statements kept does
  to `sqlite3` is, for one read and one write.
- **At 1 GB a copy has 100 tests** and not 1,000, so its p99 is the second longest
  of a hundred. So has the way that writes the rows again at 100 MB, and there it
  has only the read and the commit, to keep the run short. At 1 GB it is
  not run: its rows would wait as millions of Python objects.
- **What a diff spends inside.** The sweeps tell its parts, and no clock does. The
  comparison in stock SQLite is on another build and keeps its connection.
- **The tree is small.** 84 states of one shape say nothing of what thousands of
  states hold. The searches [above](#tree-search) are larger, in Rust.
- **The checker** dumps whole databases on the base of 1 MB alone.
- **The memory of the cache of the system** is in no figure as such. The pages of a
  mapped file are in the resident memory of each process that touched them, and the
  mapped arm holds what the reads touched: other reads give it another figure.
- **Processes whose tests write**, and so what forks add to each.
- **Other allocators.** What a page takes beside its bytes is the rounding of the
  heap of Windows, and is another on another system.
- **Peaks of several processes have no sum**: they need not be of one moment.
- **Swapped memory** is not told apart, and the system can take pages from the
  working set of a process that waits. Committed memory does not change by that.

## Experiment: a diff applied onto another database

An experiment, not part of the library: `bench/src/apply.rs` takes what
`Snapshot::diff` answered for a base and a branch and writes it, row by row
and in one transaction, through any SQLite connection, one of another
snapshot or one of a file. Its head says what it refuses, and
`bench/tests/apply.rs` holds it to the branch itself: 120 random branches
applied to a copy of their base, on disk and as a snapshot, leave the rows
of the branch and no other, and 80 pairs of branches that wrote other rows
come to one database whichever is applied onto the other.

The question it was written for is what it costs to bring a branch to a file
that holds its base. One table of entities, about 256 bytes a row with its
index entry, and nine small tables that are not written; of the rows a branch
changes, eight in ten are updated, one in ten deleted and as many inserted.
Medians of nine runs, in milliseconds, in a shared Linux container of four
cores, which is not the computer of the other sections. The file is on the
container's disk, written with SQLite's default journal and `synchronous`.

| size | rows changed | diff | apply to a file | apply to a snapshot | export the whole file |
|---|---:|---:|---:|---:|---:|
| 10 MiB | 10 | 51.24 | 5.12 | 0.32 | 7.81 |
| 10 MiB | 100 | 54.95 | 8.16 | 1.17 | 8.16 |
| 10 MiB | 1,000 | 48.25 | 27.30 | 7.35 | 8.26 |
| 10 MiB | 10,000 | 56.89 | 64.40 | 37.17 | 9.11 |
| 100 MiB | 10 | 472.76 | 6.14 | 0.47 | 73.60 |
| 100 MiB | 100 | 441.66 | 16.77 | 1.48 | 65.64 |
| 100 MiB | 1,000 | 430.34 | 66.09 | 15.86 | 67.29 |
| 100 MiB | 10,000 | 471.95 | 298.60 | 96.97 | 76.08 |
| 100 MiB | 100,000 | 459.99 | 918.64 | 477.85 | 72.91 |

- **Applying follows the change.** From a thousand rows on it is 4 to 16
  microseconds a row in memory and 6 to 66 on disk. Below that a fixed cost
  shows: a third of a millisecond in memory, and on disk a commit of some
  5 milliseconds.
- **The diff does not.** It reads the table that changed whole, and is most of
  the time until a tenth of the rows change. A diff that leaves alone the
  tables that cannot have changed does not help when the large table is the
  one that changed.
- **For a file that still holds the base, writing the branch out whole is
  faster at every size measured.** `Snapshot::export_file` takes less than the
  diff alone, and it replaces the file by a rename. It is not an answer when
  the file was written to meanwhile, or is open elsewhere, and that is where
  applying a diff has its place: onto another branch, or onto a file that
  moved on.

## A game that looks ahead

What the example [`game`](../forklite/examples/game.rs) costs. A character
plays each of the 100 turns open to it, and a pet walks 100 paths of 50 steps.
A future is one `apply`, with a transaction, a score by a query and a snapshot
that is kept until all hundred are there. A turn runs about ten statements. The
world is made up: rooms, exits and monsters, at two sizes.

This section has its own conditions, and its times do not compare with those of
the others: 2026-12-30, the library as of 0.2.0, a shared virtual machine with
4 processors (Intel Xeon at 2.1 GHz, 15 GiB) under Ubuntu 24.04, rustc 1.100.1,
release profile. The program ran three times. In each run a time is the median
of 21 rounds and includes dropping the futures; below is the median of the
three, with `[min .. max]`, in milliseconds for all hundred futures. "Rollback"
is one connection of stock SQLite in memory that plays the same futures under
the same rules and undoes each. The ways were timed one after another and not in
turns, so a machine that slowed down in between favours one. The last column counts the 4 KiB pages the
hundred futures hold beside the world, without the nodes of their trees.

| World | Futures | forklite, one thread | forklite, four threads | Rollback | Pages held |
|---|---|---|---|---|---|
| 3.6 MiB | 100 turns | 2.24 [2.21 .. 2.30] | 3.65 [3.19 .. 3.85] | 1.74 [1.73 .. 1.77] | 1.4 MiB |
| 3.6 MiB | 100 paths of 50 steps | 12.20 [11.72 .. 12.52] | 6.90 [5.71 .. 7.40] | 10.12 [9.95 .. 10.25] | 4.8 MiB |
| 63.5 MiB | 100 turns | 2.66 [2.62 .. 3.01] | 3.81 [3.47 .. 4.26] | 1.75 [1.73 .. 2.03] | 1.4 MiB |
| 63.5 MiB | 100 paths of 50 steps | 14.20 [14.08 .. 15.18] | 8.75 [7.99 .. 8.87] | 10.87 [10.81 .. 10.99] | 5.1 MiB |

- **On one thread the rollback was faster in every row.** For a character that
  only wants to know which turn to take, it is enough. It holds one future at a
  time, keeps the world busy while it plays, and has to play the chosen one
  again.
- **Threads paid for the paths and not for the turns.** Four took about 0.6
  of the time of one on the paths, of more than 0.1 ms each. On the turns, of about
  25 µs, they took longer than one. Why was not looked into.
- **What the futures hold follows what they write.** It was the same for the
  turns, and nearly the same for the paths, in a world 16 times as large. The
  time of a future grew by a fifth or less on one thread, by up to 27% on four,
  and with the rollback by less than a tenth.

## What was not measured

- In the sections measured in Rust, but the one on a game, the computer was a
  desktop with other applications open during every run. A record from Python
  says what was running.
- Linux was measured in a container on the same computer, not on a
  separate machine or a server. On macOS only the test suite ran (in CI);
  nothing was measured there.
- In the sections measured in Rust memory is allocator accounting, not process
  resident size.
- A reflink file copy (NTFS has none) and a process `fork()`.

## What is held automatically

None of the numbers above is checked by a machine: a time measured on one
computer says nothing on another. Four of the shapes are, as ratios measured
within one run and held to the thresholds of `bench/gate.toml` by
`cargo xtask bench-gate`, every week on a hosted runner and on any pull
request that changes `bench/`:

| Ratio | Threshold | Value |
|---|---|---|
| One expansion on a new connection over one on a pooled connection | at least 2 | 4.6 recorded above |
| Fork to first query at 100 MB over 10 MB, the same 20 tables | at most 1.5 | 1.0 when the check was written; not in the tables above, which compare 5 tables with 20 |
| A point read 1,000 versions down a chain over one version down | at most 1.3 | 1.0 recorded above |
| Expansions per second over replay, MCTS shape, 10 MB | at least 2 | 5.8 to 7.8 recorded above |

The thresholds are loose on purpose. The check does not notice a step that
got 20% slower; it notices a pool that stopped being used or a fork that
started to cost by the size of the database.

## Reproducing

New runs go to `bench/out/`, which git ignores. `bench/results/` holds the
recorded runs this page quotes and is not written to: the scripts refuse to
overwrite a file or to add rows to one that already has them. To keep
several runs, set `STUDY_OUT` to another empty directory for each.

```sh
cargo build --release -p forklite-bench
for spec in "10 5" "100 20" "100 200" "1000 20"; do
  target/release/forklite-bench gen $spec
done

# The matrix of the first sections: three runs, then their medians
for i in 1 2 3; do bench/run_matrix.sh bench/out/run$i.txt; done
python bench/summarize.py bench/out/run*.txt > bench/out/summary.txt

# The comparison with replay
for i in 1 2 3; do bench/run_replay.sh bench/out/replay_run$i.txt; done
python bench/summarize.py bench/out/replay_run*.txt > bench/out/replay_summary.txt
bench/run_verify.sh bench/out/replay_verify.txt   # the states read back, not timed
cargo test --release -p forklite-bench -- --ignored --nocapture   # the defective replay

# The comparison with the Go implementation; needs Go, builds it first
for i in 1 2 3; do bench/run_peers.sh bench/out/peers_run$i.txt; done
python bench/summarize.py bench/out/peers_run*.txt > bench/out/peers_summary.txt

# The experiments from "Where the time of one step goes" on (about 40 minutes)
bash bench/study/run_study.sh
bash bench/study/run_peer_work.sh     # needs Go
python bench/study/analyze.py         # tables and figures in bench/out/

# What is measured from Python (the environment is made by the first line, which
# names its Python). `--only PART` runs one part of a script, and `--estimate` says what
# a run would take. The last two write about 95 GB to the disk
python bench/python/make_wheel.py
target/bench-python/venv/Scripts/python bench/python/run.py --out bench/out/python --note "nothing else running"
target/bench-python/venv/Scripts/python bench/python/run_suites.py --out bench/out/python --note "nothing else running"
target/bench-python/venv/Scripts/python bench/python/scenarios.py --out bench/out/python --note "nothing else running"

# The game, one run (seconds)
cargo run --release -p forklite --example game

# The correctness matrix of docs/correctness.md (under a minute)
bash bench/study/run_correctness.sh
python bench/study/correctness_matrix.py
```

The scripts are bash; on Windows they run under Git Bash. Run them from the
repository root. The tables and figures of the recorded runs are rebuilt
from their raw rows with
`STUDY_OUT=bench/results python bench/study/analyze.py` (Windows) and
`STUDY_OUT=bench/results/linux python bench/study/analyze.py` (Linux).

The recorded files:

| Path | Content |
|---|---|
| `bench/results/run*.txt`, `peers_run*.txt`, `summary.txt` | the matrix and the peer comparison, Windows |
| `bench/results/replay_run*.txt`, `replay_summary.txt` | forklite against replay, Windows |
| `bench/results/replay_verify.txt` | the states of both engines read back in the same searches |
| `bench/results/study/` | raw rows of the experiments, Windows |
| `bench/results/correctness/` | output of the correctness matrix and the minimal programs |
| `bench/results/tables/` | every generated table, with the interval of each cell |
| `bench/results/environment.txt`, `build_info.txt` | machine, toolchain, compile options |
| `bench/results/linux/` | the same raw files for the Linux run |
| `bench/results/python/` | what was measured from Python: one record for each part |
| `bench/results/python/changes/` | the part on expectations again, after the search of `Changes` was changed |
| `bench/results/game/` | the three runs of the example `game` |
| `docs/figures/` | generated figures |

The Windows files `run1.txt` to `run3.txt` were recorded before the harness
printed a checksum at the end of each search line; the Linux files and the
peer files have it. `summarize.py` needs runs with the same lines, so the
recorded Windows runs cannot be merged with new ones.

How to read the numbers:

- A cell is the median over rounds of the per-round median. The interval in
  the generated tables is a bootstrap interval of that median; with 3 or 5
  rounds it is the range of the rounds.
- Cells run in a shuffled order inside each round, from a fixed seed.
- Every round replays the same seeded sequence of operations, so the spread
  between rounds is the machine's noise only.
- Compare numbers inside one experiment. The same nominal step (100 MB, 20
  tables, pooled) costs 20 to 30 µs in four experiments that differ in
  frontier size, statement cache and loop structure.
- Nothing was removed as an outlier.
- Differences of 2x and more are safe; differences under about 15% are not.
