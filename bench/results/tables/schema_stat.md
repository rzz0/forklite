# Planner statistics and the schema load (10 rounds, microseconds, median [95% interval])

Same schemas with no statistics, with `ANALYZE` followed by `DELETE FROM sqlite_stat4` (what a build
without `SQLITE_ENABLE_STAT4` loads), and with `ANALYZE` as this build leaves it. Four columns and 200
rows per table. `per index` is the added schema-load time divided by the number of analysed indexes
(explicit indexes plus one primary key per table is not counted: the tables are rowid tables).

| tables | indexes per table | statistics | schema load | new connection, first query | expand new | expand reuse | added per index (us) | new / reuse |
|---|---|---|---|---|---|---|---|---|
| 30 | 1 | none | 83.2 [82.1, 83.5] | 107 [105, 108] | 122 [122, 123] | 6.60 [6.60, 6.70] |  | 19x |
| 30 | 1 | sqlite_stat1 only | 103 [102, 104] | 132 [130, 132] | 148 [146, 149] | 6.60 [6.55, 6.65] | 0.65 | 22x |
| 30 | 1 | sqlite_stat1 and sqlite_stat4 | 391 [390, 393] | 410 [409, 413] | 430 [428, 433] | 6.60 [6.60, 6.70] | 10.26 | 65x |
| 30 | 4 | none | 176 [174, 177] | 204 [204, 206] | 220 [218, 221] | 7.85 [7.80, 7.90] |  | 28x |
| 30 | 4 | sqlite_stat1 only | 210 [208, 211] | 244 [241, 245] | 260 [258, 261] | 7.80 [7.75, 7.90] | 0.29 | 33x |
| 30 | 4 | sqlite_stat1 and sqlite_stat4 | 1,409 [1,398, 1,428] | 1,418 [1,408, 1,431] | 1,435 [1,423, 1,438] | 7.90 [7.80, 7.90] | 10.27 | 182x |
| 300 | 4 | none | 1,752 [1,741, 1,760] | 1,873 [1,860, 1,883] | 1,891 [1,886, 1,905] | 8.10 [8.00, 8.10] |  | 233x |
| 300 | 4 | sqlite_stat1 only | 2,021 [1,994, 2,059] | 2,148 [2,134, 2,162] | 2,172 [2,156, 2,180] | 8.10 [8.05, 8.25] | 0.22 | 268x |
| 300 | 4 | sqlite_stat1 and sqlite_stat4 | 16,567 [16,384, 16,766] | 16,940 [16,574, 17,874] | 16,808 [16,404, 17,097] | 8.10 [8.00, 8.15] | 12.35 | 2,075x |
