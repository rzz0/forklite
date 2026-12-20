# Where one expansion's time goes

Mean nanoseconds per expansion inside each phase; the cell is the median over rounds. The workload is
the search workload of docs/benchmarks.md: pick a random live node of up to 1,000, fork it, 5 point reads and
2 single-row updates in one transaction, keep the child, evict a random node. `VfsRead` and
`VfsWrite` are nested inside the other phases. `Checkin` includes `Reusable` and, for `new`, closing
the connection.


## 10mb_5t.db

| phase | new (ns) | reload (ns) | fcntl (ns) | reuse (ns) |
|---|---|---|---|---|
| pick the parent | 137 | 109 | 86 | 90 |
| take a pooled connection | 33 | 46 | 40 | 41 |
| open a connection, schema load included | 41,066 | 0 | 0 | 0 |
| point the connection at the snapshot | 0 | 84 | 65 | 66 |
| purge the page cache (file control) | 0 | 416 | 342 | 0 |
| discard the schema | 0 | 2,454 | 0 | 0 |
| BEGIN | 409 | 393 | 399 | 395 |
| statement lookup or compile | 6,132 | 459 | 376 | 363 |
| 5 reads | 4,240 | 41,631 | 3,668 | 4,042 |
| 2 writes | 7,824 | 10,788 | 6,312 | 6,405 |
| COMMIT | 8,188 | 7,880 | 6,854 | 6,731 |
| freeze into a snapshot | 69 | 71 | 48 | 47 |
| return the connection (close it, for new) | 28 | 4,315 | 727 | 743 |
| keep the child, release the evicted node | 2,841 | 3,077 | 2,555 | 2,671 |
| **sum of the phases** | **70,968** | **71,722** | **21,470** | **21,593** |
| wall time per expansion, timers on | 77,937 | 72,914 | 22,190 | 22,497 |
| not attributed | 6,970 (8.9%) | 1,192 (1.6%) | 720 (3.2%) | 904 (4.0%) |
| wall time per expansion, timers off | 76,523 | 70,194 | 21,254 | 20,676 |
| cost of the timers | +1.8% | +3.9% | +4.4% | +8.8% |
| of which inside the VFS: reads | 4,086 (15.9 calls) | 4,340 (15.9 calls) | 3,679 (14.9 calls) | 3,819 (14.9 calls) |
| of which inside the VFS: writes | 6,047 (7.0 calls) | 5,784 (7.0 calls) | 5,168 (7.0 calls) | 5,102 (7.0 calls) |

## 100mb_200t.db

| phase | new (ns) | reload (ns) | fcntl (ns) | reuse (ns) |
|---|---|---|---|---|
| pick the parent | 195 | 184 | 98 | 99 |
| take a pooled connection | 34 | 52 | 44 | 40 |
| open a connection, schema load included | 709,900 | 0 | 0 | 0 |
| point the connection at the snapshot | 0 | 94 | 70 | 71 |
| purge the page cache (file control) | 0 | 1,003 | 361 | 0 |
| discard the schema | 0 | 43,228 | 0 | 0 |
| BEGIN | 500 | 516 | 432 | 440 |
| statement lookup or compile | 7,883 | 685,690 | 5,870 | 5,827 |
| 5 reads | 5,717 | 30,922 | 4,410 | 4,702 |
| 2 writes | 9,651 | 9,334 | 6,612 | 6,623 |
| COMMIT | 10,888 | 10,666 | 7,890 | 7,736 |
| freeze into a snapshot | 89 | 85 | 49 | 50 |
| return the connection (close it, for new) | 29 | 5,339 | 864 | 871 |
| keep the child, release the evicted node | 4,574 | 5,366 | 3,319 | 3,184 |
| **sum of the phases** | **749,461** | **792,479** | **30,018** | **29,642** |
| wall time per expansion, timers on | 798,414 | 793,556 | 31,706 | 31,272 |
| not attributed | 48,953 (6.1%) | 1,077 (0.1%) | 1,687 (5.3%) | 1,630 (5.2%) |
| wall time per expansion, timers off | 794,263 | 779,097 | 30,752 | 30,806 |
| cost of the timers | +0.5% | +1.9% | +3.1% | +1.5% |
| of which inside the VFS: reads | 8,070 (30.1 calls) | 8,009 (30.1 calls) | 4,513 (14.1 calls) | 4,507 (14.1 calls) |
| of which inside the VFS: writes | 8,164 (6.3 calls) | 7,989 (6.3 calls) | 6,044 (6.3 calls) | 5,879 (6.3 calls) |

## 100mb_20t.db

| phase | new (ns) | reload (ns) | fcntl (ns) | reuse (ns) |
|---|---|---|---|---|
| pick the parent | 168 | 150 | 120 | 122 |
| take a pooled connection | 34 | 55 | 44 | 45 |
| open a connection, schema load included | 93,563 | 0 | 0 | 0 |
| point the connection at the snapshot | 0 | 89 | 73 | 74 |
| purge the page cache (file control) | 0 | 527 | 424 | 0 |
| discard the schema | 0 | 5,836 | 0 | 0 |
| BEGIN | 428 | 418 | 456 | 461 |
| statement lookup or compile | 6,599 | 59,873 | 4,152 | 4,173 |
| 5 reads | 5,800 | 37,379 | 5,326 | 5,628 |
| 2 writes | 9,247 | 10,274 | 7,736 | 7,730 |
| COMMIT | 10,825 | 10,871 | 9,346 | 9,309 |
| freeze into a snapshot | 76 | 71 | 56 | 55 |
| return the connection (close it, for new) | 29 | 4,787 | 878 | 908 |
| keep the child, release the evicted node | 4,665 | 5,214 | 4,262 | 3,954 |
| **sum of the phases** | **131,434** | **135,543** | **32,872** | **32,459** |
| wall time per expansion, timers on | 142,510 | 137,654 | 33,942 | 33,423 |
| not attributed | 11,076 (7.8%) | 2,111 (1.5%) | 1,071 (3.2%) | 964 (2.9%) |
| wall time per expansion, timers off | 137,326 | 132,194 | 30,225 | 29,784 |
| cost of the timers | +3.8% | +4.1% | +12.3% | +12.2% |
| of which inside the VFS: reads | 6,466 (20.9 calls) | 6,456 (20.9 calls) | 5,520 (17.9 calls) | 5,313 (17.9 calls) |
| of which inside the VFS: writes | 8,245 (7.2 calls) | 8,296 (7.2 calls) | 7,218 (7.2 calls) | 7,213 (7.2 calls) |

## 1000mb_20t.db

| phase | new (ns) | reload (ns) | fcntl (ns) | reuse (ns) |
|---|---|---|---|---|
| pick the parent | 174 | 164 | 124 | 139 |
| take a pooled connection | 34 | 48 | 41 | 47 |
| open a connection, schema load included | 91,725 | 0 | 0 | 0 |
| point the connection at the snapshot | 0 | 89 | 68 | 74 |
| purge the page cache (file control) | 0 | 800 | 621 | 0 |
| discard the schema | 0 | 5,817 | 0 | 0 |
| BEGIN | 413 | 410 | 467 | 454 |
| statement lookup or compile | 6,393 | 57,931 | 4,156 | 4,074 |
| 5 reads | 7,657 | 38,416 | 6,889 | 7,610 |
| 2 writes | 11,934 | 12,812 | 10,060 | 10,096 |
| COMMIT | 13,551 | 13,411 | 11,915 | 12,048 |
| freeze into a snapshot | 79 | 71 | 55 | 60 |
| return the connection (close it, for new) | 29 | 4,670 | 890 | 853 |
| keep the child, release the evicted node | 6,332 | 7,243 | 6,347 | 6,476 |
| **sum of the phases** | **138,321** | **141,882** | **41,634** | **41,932** |
| wall time per expansion, timers on | 150,384 | 143,164 | 42,882 | 42,963 |
| not attributed | 12,063 (8.0%) | 1,282 (0.9%) | 1,249 (2.9%) | 1,031 (2.4%) |
| wall time per expansion, timers off | 150,860 | 142,966 | 40,424 | 40,089 |
| cost of the timers | -0.3% | +0.1% | +6.1% | +7.2% |
| of which inside the VFS: reads | 10,115 (26.9 calls) | 10,177 (26.8 calls) | 8,617 (23.8 calls) | 8,789 (23.8 calls) |
| of which inside the VFS: writes | 10,869 (7.2 calls) | 10,877 (7.2 calls) | 9,847 (7.2 calls) | 9,973 (7.2 calls) |
