# Transaction size against the storage layer

One transaction on a reused connection, 100 MB database with 20 tables, 5 passes with the two
programs run alternately. Microseconds per transaction, median [95% interval] over passes.

- `A` is this library: a radix tree of 4 KiB pages under SQLite compiled from C.
- `B` is the Go peer with the reuse patch: a weight-balanced tree of byte extents under the same
  SQLite version translated to Go.
- `fork` forks a random node of a frontier of 100, runs the transaction and keeps the child.
- `no fork` runs the same transactions one after another on one connection and one database, with
  no snapshot taken: what the two builds cost with the fork machinery out of the picture.

A and B differ in runtime as well as in structure, so `B / A` alone says nothing about the data
structures. The last column is the part of the gap the fork path adds: the difference between
`fork` and `no fork` in B, divided by the same difference in A.

| reads | writes | rows scanned | A fork | B fork | B / A | A no fork | B no fork | B / A, no fork | A: fork minus no fork | B: fork minus no fork | ratio of those |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 0 | 1 | 0 | 9.80 [9.60, 9.90] | 15.3 [15.0, 15.5] | 1.56 | 5.40 [5.30, 5.50] | 14.5 [13.9, 15.3] | 2.69 | 4.40 | 0.80 | 0.18 |
| 5 | 2 | 0 | 20.6 [20.0, 22.4] | 30.4 [30.0, 31.1] | 1.48 | 12.8 [12.5, 13.6] | 30.2 [29.2, 36.6] | 2.36 | 7.80 | 0.20 | 0.03 |
| 0 | 4 | 0 | 28.9 [28.2, 29.6] | 44.9 [42.9, 58.2] | 1.55 | 15.7 [15.5, 15.9] | 43.1 [40.2, 55.7] | 2.75 | 13.2 | 1.80 | 0.14 |
| 0 | 16 | 0 | 105 [101, 108] | 160 [153, 166] | 1.53 | 58.3 [57.4, 59.1] | 140 [136, 141] | 2.40 | 46.5 | 19.7 | 0.42 |
| 0 | 64 | 0 | 304 [293, 329] | 511 [488, 618] | 1.68 | 196 [188, 205] | 452 [435, 483] | 2.31 | 109 | 59.6 | 0.55 |
| 0 | 256 | 0 | 1,016 [998, 1,106] | 1,523 [1,485, 1,736] | 1.50 | 627 [610, 638] | 1,420 [1,371, 1,508] | 2.27 | 389 | 102 | 0.26 |
| 0 | 1024 | 0 | 3,344 [3,289, 3,441] | 6,484 [5,735, 7,437] | 1.94 | 2,314 [2,198, 2,569] | 5,567 [5,524, 6,312] | 2.41 | 1,030 | 918 | 0.89 |
| 1 | 0 | 0 | 2.80 [2.70, 2.80] | 3.90 [3.80, 3.90] | 1.39 | 1.60 [1.60, 1.70] | 3.10 [3.00, 3.10] | 1.94 | 1.20 | 0.80 | 0.67 |
| 16 | 0 | 0 | 11.9 [11.6, 12.0] | 18.2 [18.2, 19.3] | 1.53 | 11.1 [11.0, 11.4] | 17.7 [17.5, 18.5] | 1.59 | 0.80 | 0.50 | 0.62 |
| 256 | 0 | 0 | 177 [173, 180] | 256 [251, 261] | 1.45 | 150 [148, 157] | 235 [231, 247] | 1.57 | 26.8 | 21.2 | 0.79 |
| 4096 | 0 | 0 | 1,994 [1,986, 2,008] | 3,398 [3,330, 3,404] | 1.70 | 1,960 [1,947, 2,001] | 3,387 [3,380, 3,487] | 1.73 | 34.5 | 11.1 | 0.32 |
| 0 | 0 | 1000 | 50.4 [50.0, 51.2] | 98.9 [98.4, 99.2] | 1.96 | 48.4 [48.0, 51.0] | 97.2 [96.7, 99.5] | 2.01 | 2.00 | 1.70 | 0.85 |
| 0 | 0 | 20000 | 954 [943, 973] | 1,889 [1,883, 1,920] | 1.98 | 932 [913, 941] | 1,869 [1,854, 1,996] | 2.01 | 22.1 | 19.4 | 0.88 |

## The two builds with neither storage layer

`stock` runs the same transactions on SQLite's own in-memory database (a copy of the dataset
loaded with `sqlite3_deserialize`), same pragmas, statements kept prepared: no fork, no snapshot,
none of either project's storage code. `B / A, stock` is what the two builds of SQLite and their
bindings cost against each other. `layer` is what each project's storage layer adds to its own
stock time with no fork (`no fork` divided by `stock`), and `fork` what the whole fork path adds
(`fork` divided by `stock`).

| reads | writes | rows scanned | A stock | B stock | B / A, stock | A layer | B layer | A fork | B fork | A: fork minus stock (us) | B: fork minus stock (us) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 0 | 1 | 0 | 4.90 [4.80, 4.90] | 7.00 [6.80, 7.50] | 1.43 | 1.10 | 2.07 | 2.00 | 2.19 | 4.90 | 8.30 |
| 5 | 2 | 0 | 11.4 [11.4, 11.7] | 17.6 [17.4, 19.1] | 1.54 | 1.12 | 1.72 | 1.81 | 1.73 | 9.20 | 12.8 |
| 0 | 4 | 0 | 14.1 [14.0, 14.2] | 22.0 [21.2, 22.4] | 1.56 | 1.11 | 1.96 | 2.05 | 2.04 | 14.8 | 22.9 |
| 0 | 16 | 0 | 51.7 [51.0, 52.5] | 79.0 [76.5, 89.2] | 1.53 | 1.13 | 1.77 | 2.03 | 2.02 | 53.1 | 80.9 |
| 0 | 64 | 0 | 179 [178, 181] | 282 [276, 285] | 1.57 | 1.09 | 1.60 | 1.70 | 1.82 | 125 | 230 |
| 0 | 256 | 0 | 567 [562, 577] | 1,007 [996, 1,210] | 1.78 | 1.11 | 1.41 | 1.79 | 1.51 | 449 | 516 |
| 0 | 1024 | 0 | 2,104 [2,058, 2,174] | 3,488 [3,411, 3,798] | 1.66 | 1.10 | 1.60 | 1.59 | 1.86 | 1,240 | 2,997 |
| 1 | 0 | 0 | 1.60 [1.60, 1.60] | 2.60 [2.50, 2.60] | 1.62 | 1.00 | 1.19 | 1.75 | 1.50 | 1.20 | 1.30 |
| 16 | 0 | 0 | 10.1 [9.90, 10.8] | 15.2 [14.4, 16.5] | 1.50 | 1.10 | 1.16 | 1.18 | 1.20 | 1.80 | 3.00 |
| 256 | 0 | 0 | 137 [136, 138] | 205 [192, 214] | 1.49 | 1.09 | 1.15 | 1.29 | 1.25 | 39.5 | 51.8 |
| 4096 | 0 | 0 | 1,810 [1,798, 1,897] | 2,981 [2,877, 3,111] | 1.65 | 1.08 | 1.14 | 1.10 | 1.14 | 184 | 416 |
| 0 | 0 | 1000 | 44.7 [44.0, 44.9] | 99.1 [98.2, 104] | 2.22 | 1.08 | 0.98 | 1.13 | 1.00 | 5.70 | -0.20 |
| 0 | 0 | 20000 | 854 [850, 859] | 1,933 [1,924, 2,153] | 2.26 | 1.09 | 0.97 | 1.12 | 0.98 | 100 | -44.10 |

## Inside A: storage callbacks and a new connection

`new connection` is A with a pool of zero. The callback columns are from the build with phase
timers: calls per transaction and their share of the transaction's time.

| reads | writes | rows scanned | A fork, new connection (us) | fork: read / write calls | fork: read / write share | no fork: read / write calls | no fork: read / write share |
|---|---|---|---|---|---|---|---|
| 0 | 1 | 0 | 116 [114, 124] | 8 / 4 | 12% / 22% | 4 / 4 | 13% / 22% |
| 5 | 2 | 0 | 131 [130, 132] | 18 / 7 | 18% / 22% | 14 / 7 | 23% / 15% |
| 0 | 4 | 0 | 140 [135, 147] | 18 / 13 | 14% / 28% | 14 / 13 | 17% / 20% |
| 0 | 16 | 0 | 212 [211, 232] | 49 / 44 | 13% / 29% | 44 / 43 | 15% / 20% |
| 0 | 64 | 0 | 432 [418, 439] | 130 / 124 | 12% / 30% | 124 / 124 | 16% / 18% |
| 0 | 256 | 0 | 1,158 [1,124, 1,175] | 310 / 307 | 10% / 31% | 305 / 307 | 13% / 15% |
| 0 | 1024 | 0 | 3,488 [3,434, 3,604] | 1405 / 1411 | 10% / 28% | 1402 / 1410 | 13% / 11% |
| 1 | 0 | 0 | 100 [99.7, 103] | 5 / 0 | 19% / 0% | 2 / 0 | 20% / 0% |
| 16 | 0 | 0 | 114 [112, 181] | 22 / 0 | 38% / 0% | 19 / 0 | 41% / 0% |
| 256 | 0 | 0 | 284 [273, 287] | 235 / 0 | 35% / 0% | 232 / 0 | 43% / 0% |
| 4096 | 0 | 0 | 2,120 [2,102, 2,260] | 3226 / 0 | 30% / 0% | 3223 / 0 | 31% / 0% |
| 0 | 0 | 1000 | 156 [155, 202] | 47 / 0 | 21% / 0% | 45 / 0 | 23% / 0% |
| 0 | 0 | 20000 | 1,066 [1,056, 1,078] | 840 / 0 | 21% / 0% | 839 / 0 | 23% / 0% |
