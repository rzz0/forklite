# State reset between tests on a preloaded database

Every test starts from the same preloaded state. Three kinds of test, after the published workload
this experiment imitates: a filtered read of 100 rows, a conditional delete over 20 rows, a
conditional update over 20 rows. Microseconds per test including the reset, median [95% interval]
over rounds.


## 1000mb_20t.db

| arm | filtered read | conditional delete | conditional update |
|---|---|---|---|
| fork per test, pooled connection (this library, default) | 9.10 [9.00, 9.20] | 51.5 [51.1, 53.3] | 49.2 [48.6, 49.8] |
| fork per test, pooled connection, rolled back instead of committed | 9.00 [8.90, 12.4] | 33.7 [33.2, 34.0] | 32.5 [32.1, 32.8] |
| fork per test, new connection | 136 [122, 151] | 200 [167, 221] | 203 [171, 236] |
| `BEGIN ... ROLLBACK` on one stock in-memory connection | 7.80 [7.70, 7.80] | 28.7 [28.5, 31.4] | 29.0 [28.9, 32.2] |
| `BEGIN ... ROLLBACK` on one connection of this library | 8.20 [8.10, 8.40] | 32.2 [31.5, 42.4] | 31.3 [30.9, 31.4] |
| `BEGIN ... COMMIT` on one stock in-memory connection (no reset: the cost of a commit alone) | 7.70 [7.70, 7.80] | 28.9 [28.4, 30.0] | 28.5 [27.7, 29.0] |
| full copy of the database per test (`sqlite3_deserialize`) | 126,259 [125,452, 127,421] | 126,838 [126,189, 127,241] | 126,835 [126,551, 128,419] |

## 100mb_20t.db

| arm | filtered read | conditional delete | conditional update |
|---|---|---|---|
| fork per test, pooled connection (this library, default) | 8.80 [8.70, 8.90] | 37.2 [36.2, 38.0] | 26.5 [26.2, 27.7] |
| fork per test, pooled connection, rolled back instead of committed | 8.70 [8.70, 8.80] | 26.3 [24.9, 34.7] | 18.9 [18.7, 21.6] |
| fork per test, new connection | 122 [120, 123] | 156 [156, 158] | 147 [144, 150] |
| `BEGIN ... ROLLBACK` on one stock in-memory connection | 7.50 [7.40, 7.70] | 23.8 [22.3, 35.2] | 17.6 [17.4, 26.2] |
| `BEGIN ... ROLLBACK` on one connection of this library | 7.90 [7.90, 8.00] | 23.5 [23.4, 24.3] | 18.2 [17.8, 18.6] |
| `BEGIN ... COMMIT` on one stock in-memory connection (no reset: the cost of a commit alone) | 7.50 [7.50, 7.50] | 19.5 [18.9, 22.6] | 14.7 [14.4, 17.6] |
| full copy of the database per test (`sqlite3_deserialize`) | 13,002 [12,821, 14,983] | 13,054 [12,808, 13,316] | 13,145 [12,969, 14,525] |
