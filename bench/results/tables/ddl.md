# Schema-changing expansions against connection reuse

Search workload with a frontier of 1,000 nodes; the given share of expansions also creates or drops
one of four small side tables. Thousand nodes per second, median [95% interval] over rounds, timers
off. The second table is from the runs with timers on: connections opened and schema reloads per
expansion.


## 100mb_200t.db (3 rounds)

| variant | 0% | 0.1% | 1% | 5% | 25% | 100% |
|---|---|---|---|---|---|---|
| new connection per expansion | 1.1 [1.1, 1.2] | 1.1 [1.1, 1.2] | 1.1 [1.0, 1.1] | 1.1 [1.1, 1.2] | 1.1 [1.1, 1.1] | 1.1 [1.0, 1.1] |
| schema id (library default) | 34.2 [32.9, 34.3] | 32.9 [32.5, 33.4] | 20.6 [20.6, 21.8] | 3.2 [3.1, 3.4] | 1.3 [1.3, 1.3] | 1.1 [1.1, 1.1] |
| always reload the schema | 1.3 [1.3, 1.3] | 1.3 [1.3, 1.3] | 1.3 [1.3, 1.3] | 1.2 [1.2, 1.3] | 1.2 [1.2, 1.2] | 1.2 [1.2, 1.2] |
| schema id, reload on mismatch | 35.8 [32.2, 36.4] | 29.6 [29.2, 30.5] | 8.8 [8.6, 9.0] | 1.8 [1.8, 1.8] | 1.2 [1.2, 1.3] | 1.2 [1.2, 1.2] |
| schema content hash | 34.1 [32.6, 35.1] | 31.5 [30.1, 34.2] | 19.2 [18.8, 19.4] | 6.4 [6.3, 6.5] | 1.5 [1.5, 1.6] | 1.0 [0.9, 1.0] |
| unique cookie, reload on mismatch | 32.4 [31.9, 33.8] | 31.1 [29.6, 31.3] | 8.7 [8.5, 8.9] | 1.8 [1.7, 1.8] | 1.3 [1.2, 1.3] | 1.2 [1.2, 1.2] |

## 100mb_20t.db (5 rounds)

| variant | 0% | 0.1% | 1% | 5% | 25% | 100% |
|---|---|---|---|---|---|---|
| new connection per expansion | 6.5 [6.1, 6.8] | 6.5 [6.2, 6.7] | 6.6 [6.4, 6.8] | 6.5 [3.9, 6.8] | 6.3 [6.0, 6.5] | 5.5 [5.4, 5.7] |
| schema id (library default) | 34.8 [33.1, 36.1] | 31.3 [28.1, 33.4] | 28.6 [25.4, 30.0] | 10.2 [9.8, 10.3] | 6.4 [6.3, 6.5] | 5.4 [5.2, 5.6] |
| always reload the schema | 7.8 [7.0, 7.9] | 7.8 [7.8, 7.8] | 7.5 [6.2, 7.8] | 7.6 [7.0, 7.7] | 7.1 [6.9, 7.3] | 6.5 [6.0, 6.5] |
| schema id, reload on mismatch | 34.9 [30.5, 35.6] | 31.4 [29.5, 32.8] | 22.2 [20.2, 22.7] | 8.3 [6.7, 8.4] | 7.2 [7.1, 7.3] | 6.2 [6.0, 6.4] |
| schema content hash | 32.8 [30.9, 34.5] | 33.3 [27.2, 34.8] | 29.0 [28.6, 30.7] | 13.7 [13.4, 14.1] | 6.5 [6.2, 6.7] | 4.8 [4.6, 4.9] |
| unique cookie, reload on mismatch | 33.1 [31.0, 34.8] | 32.9 [32.5, 33.1] | 22.2 [20.7, 22.6] | 8.5 [8.0, 8.6] | 7.3 [7.0, 7.3] | 6.1 [5.7, 6.4] |

Connections opened / schema reloads, per expansion:

| variant | 0% | 0.1% | 1% | 5% | 25% | 100% |
|---|---|---|---|---|---|---|
| new connection per expansion | 1.000 / 0.000 | 1.000 / 0.000 | 1.000 / 0.000 | 1.000 / 0.000 | 1.000 / 0.000 | 1.000 / 0.000 |
| schema id (library default) | 0.000 / 0.000 | 0.001 / 0.000 | 0.019 / 0.000 | 0.489 / 0.000 | 0.927 / 0.000 | 0.984 / 0.000 |
| always reload the schema | 0.000 / 1.000 | 0.000 / 1.000 | 0.000 / 1.000 | 0.000 / 1.000 | 0.000 / 1.000 | 0.000 / 1.000 |
| schema id, reload on mismatch | 0.000 / 0.000 | 0.000 / 0.012 | 0.000 / 0.142 | 0.000 / 0.857 | 0.000 / 0.995 | 0.000 / 0.999 |
| schema content hash | 0.000 / 0.000 | 0.001 / 0.000 | 0.009 / 0.000 | 0.172 / 0.000 | 0.670 / 0.000 | 0.862 / 0.000 |
| unique cookie, reload on mismatch | 0.000 / 0.000 | 0.000 / 0.012 | 0.000 / 0.142 | 0.000 / 0.857 | 0.000 / 0.995 | 0.000 / 1.000 |
