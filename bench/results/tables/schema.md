# Cost against schema complexity (10 rounds, microseconds, median [95% interval])

`bare open` opens and closes a stock in-memory connection with no schema. `new, first query` opens a
connection on a snapshot and reads one row. `expand` is one fork plus a 7-statement transaction:
`new` on a new connection, `reload` on a reused connection whose schema is discarded first, `reuse`
on a reused connection that keeps its schema. `parse` is the schema load alone on an open connection
with a warm page cache. `prepare x2` compiles the two workload statements. `SQL only` is the same
transaction on one dedicated connection with no fork at all.

| factor | tables | cols | idx | view | trig | fk | rows | analyze | schema bytes | db MiB | bare open | new, first query | expand new | expand reload | expand reuse | parse | prepare x2 | SQL only |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| analyze | 30 | 4 | 1 | 0 | 0 | 0 | 200 | 1 | 3,941 | 0.3 | 7.45 [7.40, 7.60] | 410 [405, 412] | 425 [424, 427] | 439 [437, 441] | 6.50 [6.40, 6.60] | 390 [386, 394] | 2.50 [2.45, 2.50] | 5.10 [5.10, 5.30] |
| analyze | 30 | 4 | 4 | 0 | 0 | 0 | 200 | 1 | 7,661 | 0.8 | 7.55 [7.30, 7.65] | 1,401 [1,398, 1,414] | 1,419 [1,414, 1,431] | 1,497 [1,491, 1,505] | 7.50 [7.50, 7.70] | 1,417 [1,394, 1,447] | 2.60 [2.60, 2.70] | 6.15 [6.10, 6.20] |
| analyze | 300 | 4 | 4 | 0 | 0 | 0 | 200 | 0 | 80,710 | 6.0 | 7.50 [7.35, 7.60] | 1,881 [1,849, 1,891] | 1,889 [1,879, 1,904] | 1,873 [1,858, 1,899] | 7.80 [7.70, 7.80] | 1,748 [1,732, 1,762] | 2.60 [2.60, 2.60] | 6.20 [6.10, 6.20] |
| analyze | 300 | 4 | 4 | 0 | 0 | 0 | 200 | 1 | 80,851 | 7.5 | 7.50 [7.35, 7.60] | 16,170 [16,081, 16,316] | 16,429 [16,174, 16,996] | 16,853 [16,689, 17,086] | 7.75 [7.70, 7.80] | 16,433 [16,284, 16,552] | 2.60 [2.60, 2.60] | 6.15 [6.05, 6.20] |
| columns | 30 | 2 | 0 | 0 | 0 | 0 | 200 | 0 | 1,950 | 0.1 | 7.55 [7.35, 7.60] | 59.4 [59.1, 59.8] | 69.9 [67.7, 70.4] | 61.2 [61.0, 61.6] | 4.90 [4.80, 4.95] | 38.6 [38.5, 38.8] | 2.30 [2.30, 2.30] | 3.60 [3.60, 3.70] |
| columns | 30 | 16 | 0 | 0 | 0 | 0 | 200 | 0 | 6,540 | 0.5 | 7.50 [7.40, 7.60] | 150 [149, 150] | 163 [163, 164] | 155 [154, 156] | 7.00 [7.00, 7.10] | 122 [121, 123] | 2.50 [2.50, 2.50] | 4.90 [4.80, 4.90] |
| columns | 30 | 64 | 0 | 0 | 0 | 0 | 200 | 0 | 23,100 | 1.7 | 7.60 [7.50, 7.65] | 513 [510, 520] | 531 [529, 546] | 523 [520, 536] | 9.20 [9.05, 9.20] | 467 [463, 475] | 3.20 [3.20, 3.20] | 6.50 [6.50, 6.60] |
| combined | 100 | 16 | 4 | 1 | 1 | 1 | 200 | 1 | 57,251 | 4.1 | 7.50 [7.40, 7.65] | 5,700 [5,667, 5,941] | 5,747 [5,675, 5,800] | 5,959 [5,901, 6,056] | 8.60 [8.55, 8.60] | 5,712 [5,671, 5,806] | 2.80 [2.80, 2.80] | 6.30 [6.15, 6.35] |
| foreign_keys | 30 | 4 | 0 | 0 | 0 | 1 | 200 | 0 | 3,620 | 0.1 | 7.50 [7.40, 7.60] | 90.3 [88.5, 91.3] | 102 [101, 102] | 92.9 [91.8, 93.3] | 5.10 [5.10, 5.20] | 65.8 [65.3, 66.2] | 2.40 [2.35, 2.40] | 3.85 [3.80, 3.90] |
| indexes | 30 | 4 | 1 | 0 | 0 | 0 | 200 | 0 | 3,800 | 0.2 | 7.50 [7.40, 7.60] | 108 [108, 109] | 123 [122, 124] | 113 [112, 113] | 6.40 [6.40, 6.50] | 83.5 [81.6, 84.5] | 2.40 [2.40, 2.45] | 5.20 [5.10, 5.30] |
| indexes | 30 | 4 | 4 | 0 | 0 | 0 | 200 | 0 | 7,520 | 0.6 | 7.50 [7.45, 7.60] | 205 [202, 206] | 222 [221, 223] | 211 [210, 213] | 7.50 [7.50, 7.55] | 176 [174, 180] | 2.60 [2.60, 2.60] | 6.20 [6.15, 6.30] |
| rows | 30 | 4 | 0 | 0 | 0 | 0 | 20000 | 0 | 2,580 | 11.8 | 7.50 [7.40, 7.60] | 71.7 [70.3, 72.3] | 86.3 [84.4, 86.7] | 77.3 [76.7, 77.5] | 7.60 [7.60, 7.70] | 49.9 [48.4, 50.1] | 2.30 [2.30, 2.30] | 4.95 [4.90, 5.05] |
| rows | 30 | 4 | 0 | 0 | 0 | 0 | 400000 | 0 | 2,580 | 260.3 | 7.50 [7.40, 7.60] | 72.5 [71.3, 72.8] | 89.6 [87.8, 90.3] | 80.4 [79.7, 80.8] | 9.90 [9.80, 10.1] | 49.8 [49.5, 50.1] | 2.30 [2.30, 2.35] | 6.80 [6.70, 7.00] |
| tables | 1 | 4 | 0 | 0 | 0 | 0 | 200 | 0 | 84 | 0.0 | 7.55 [7.35, 7.60] | 26.6 [26.4, 27.0] | 37.0 [36.8, 37.3] | 31.2 [30.9, 32.1] | 4.90 [4.90, 4.90] | 9.00 [8.95, 9.10] | 2.30 [2.30, 2.30] | 3.80 [3.80, 3.80] |
| tables | 3 | 4 | 0 | 0 | 0 | 0 | 200 | 0 | 252 | 0.0 | 7.45 [7.35, 7.60] | 32.4 [32.2, 32.6] | 42.5 [41.1, 43.2] | 34.4 [33.7, 34.9] | 4.90 [4.90, 4.90] | 14.0 [13.8, 14.3] | 2.30 [2.30, 2.35] | 3.80 [3.80, 3.80] |
| tables | 10 | 4 | 0 | 0 | 0 | 0 | 200 | 0 | 840 | 0.0 | 7.55 [7.40, 7.60] | 42.5 [40.8, 43.0] | 52.9 [52.5, 53.4] | 44.8 [44.2, 45.1] | 4.90 [4.90, 5.05] | 23.4 [23.2, 23.6] | 2.30 [2.30, 2.30] | 3.80 [3.80, 3.80] |
| tables | 30 | 4 | 0 | 0 | 0 | 0 | 200 | 0 | 2,580 | 0.1 | 7.55 [7.50, 7.70] | 71.5 [69.5, 71.5] | 82.1 [80.5, 82.8] | 73.5 [72.8, 73.9] | 5.00 [5.00, 5.10] | 49.9 [49.7, 50.1] | 2.30 [2.30, 2.30] | 3.80 [3.80, 3.90] |
| tables | 100 | 4 | 0 | 0 | 0 | 0 | 200 | 0 | 8,670 | 0.4 | 7.50 [7.35, 7.60] | 172 [171, 187] | 186 [183, 188] | 174 [173, 175] | 5.10 [5.10, 5.15] | 142 [141, 143] | 2.30 [2.30, 2.35] | 3.80 [3.80, 3.80] |
| tables | 300 | 4 | 0 | 0 | 0 | 0 | 200 | 0 | 26,670 | 1.2 | 7.45 [7.40, 7.60] | 469 [466, 470] | 483 [481, 486] | 466 [463, 467] | 5.20 [5.20, 5.25] | 415 [410, 418] | 2.30 [2.30, 2.30] | 3.80 [3.80, 3.85] |
| tables | 1000 | 4 | 0 | 0 | 0 | 0 | 200 | 0 | 89,670 | 4.0 | 7.50 [7.40, 7.60] | 1,546 [1,538, 1,555] | 1,569 [1,562, 1,575] | 1,521 [1,508, 1,534] | 5.60 [5.50, 6.85] | 1,393 [1,380, 1,442] | 2.40 [2.40, 2.40] | 3.80 [3.80, 3.90] |
| triggers | 30 | 4 | 0 | 0 | 1 | 0 | 200 | 0 | 5,140 | 0.1 | 7.45 [7.35, 7.60] | 130 [127, 131] | 142 [138, 143] | 127 [126, 128] | 5.10 [5.10, 5.20] | 101 [99.7, 101] | 2.30 [2.30, 2.30] | 3.80 [3.80, 3.80] |
| views | 30 | 4 | 0 | 1 | 0 | 0 | 200 | 0 | 4,400 | 0.1 | 7.50 [7.35, 7.60] | 134 [132, 135] | 145 [144, 146] | 135 [134, 136] | 5.10 [5.10, 5.15] | 105 [104, 106] | 2.30 [2.30, 2.30] | 3.80 [3.80, 5.10] |

## What the schema load is made of

Least squares on relative error (each configuration weighted by the inverse of its measured value,
so that the 1,000-table point does not decide the fit) over the one-factor configurations above. The
`combined` configuration is held out and predicted, as a check that the terms add up. The per-column
term counts every column of every table, so `per table` is the cost of a table beyond its columns.
The view, trigger and foreign-key terms each rest on a single configuration: they are point
estimates. `fit error` is the median and the largest absolute relative error over the fitted
configurations.

| target (us) | intercept | per table | per column | per index | per view | per trigger | per foreign key (with its column) | per analysed index (statistics) | fit error, median / max |
|---|---|---|---|---|---|---|---|---|---|
| parse_warm | 8.38 | 0.52 | 0.22 | 1.08 | 1.82 | 1.70 | 0.52 | 10.86 | 2.6% / 10.3% |
| open_first | 26.52 | 0.57 | 0.23 | 1.15 | 2.08 | 1.93 | 0.62 | 10.59 | 2.2% / 9.9% |
| expand_reload | 30.20 | 0.53 | 0.24 | 1.16 | 2.00 | 1.74 | 0.60 | 11.34 | 1.9% / 8.2% |

Held-out `combined` configuration (100 tables, 16 columns, 4 indexes, a view, a trigger and a
foreign key per table, statistics):

| target | predicted (us) | measured (us) | error |
|---|---|---|---|
| parse_warm | 5,589 | 5,712 | -2% |
| open_first | 5,618 | 5,700 | -1% |
| expand_reload | 5,900 | 5,959 | -1% |

## How much the fit can be trusted

Leave-one-out: each fitted configuration is predicted by a model fitted without it. A configuration
that is the only one in which a feature is non-zero cannot be left out (its coefficient would be
undetermined), so it is skipped and counted. `counts` is the eight-term model above; `bytes` is a
three-term rival: intercept, bytes of schema text, analysed indexes.

| target | model | fit error, median / max | leave-one-out error, median / max | configurations left out in turn | skipped | held-out `combined` |
|---|---|---|---|---|---|---|
| parse_warm | counts (8 terms) | 2.6% / 10.3% | 4.9% / 24.8% | 18 of 21 | 3 | -2% |
| parse_warm | bytes (3 terms) | 8.5% / 21.4% | 11.9% / 22.4% | 21 of 21 | 0 | -5% |
| open_first | counts (8 terms) | 2.2% / 9.9% | 3.4% / 14.2% | 18 of 21 | 3 | -1% |
| open_first | bytes (3 terms) | 5.4% / 18.2% | 7.4% / 19.0% | 21 of 21 | 0 | -4% |

`expand reuse` over all 22 configurations: 4.90 to 9.90 us.

## One predictor at a time

| target | predictor | configurations | intercept (us) | slope (ns per unit) | R2 |
|---|---|---|---|---|---|
| parse_warm | schema bytes, configurations without statistics | 18 | 8.5 | 18.10 | 0.9647 |
| parse_warm | schema bytes, all configurations | 22 | -181.3 | 78.48 | 0.4058 |
| parse_warm | number of tables, `tables` factor only | 7 | 6.9 | 1383.67 | 0.9999 |
| parse_warm | database bytes, all configurations | 22 | 1364.5 | -0.00 | 0.0027 |
| open_first | schema bytes, configurations without statistics | 18 | 26.7 | 19.55 | 0.9702 |
| open_first | schema bytes, all configurations | 22 | -158.5 | 78.35 | 0.4181 |
| open_first | number of tables, `tables` factor only | 7 | 23.9 | 1518.45 | 0.9999 |
| open_first | database bytes, all configurations | 22 | 1385.0 | -0.00 | 0.0028 |

## Share of a new connection's first query that is schema load

| factor | tables | idx | analyze | parse / new first query | expand new / expand reuse | expand new / expand reload |
|---|---|---|---|---|---|---|
| analyze | 30 | 1 | 1 | 95% | 65.4x | 0.97x |
| analyze | 30 | 4 | 1 | 101% | 189.2x | 0.95x |
| analyze | 300 | 4 | 0 | 93% | 242.2x | 1.01x |
| analyze | 300 | 4 | 1 | 102% | 2119.8x | 0.97x |
| combined | 100 | 4 | 1 | 100% | 668.2x | 0.96x |
| tables | 1 | 0 | 0 | 34% | 7.6x | 1.18x |
| tables | 3 | 0 | 0 | 43% | 8.7x | 1.24x |
| tables | 10 | 0 | 0 | 55% | 10.8x | 1.18x |
| tables | 30 | 0 | 0 | 70% | 16.4x | 1.12x |
| tables | 100 | 0 | 0 | 82% | 36.4x | 1.07x |
| tables | 300 | 0 | 0 | 88% | 92.9x | 1.04x |
| tables | 1000 | 0 | 0 | 90% | 280.2x | 1.03x |
