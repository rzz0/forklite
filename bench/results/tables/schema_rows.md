# Statistics against rows per table (10 rounds, microseconds, median [95% interval])

30 tables, 4 columns and 4 indexes per table (120 indexes). `ANALYZE` stores up to 24 samples per
index in `sqlite_stat4`; the question is whether the cost per analysed index measured at 200 rows
per table holds for larger tables.

| rows per table | schema load, no statistics | schema load, with statistics | samples per index | added per analysed index (us) | added per sample (ns) |
|---|---|---|---|---|---|
| 20 | 179 [177, 182] | 1,252 [1,246, 1,268] | 20 | 8.94 | 447 |
| 200 | 178 [176, 181] | 1,430 [1,422, 1,437] | 24 | 10.43 | 435 |
| 2,000 | 180 [179, 241] | 1,443 [1,430, 1,457] | 24 | 10.53 | 439 |
| 20,000 | 181 [179, 181] | 1,447 [1,436, 1,454] | 24 | 10.55 | 440 |
