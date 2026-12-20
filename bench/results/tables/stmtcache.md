# Statement cache of a reused connection

Search workload; each expansion picks one table at random and uses two statements on it, so a
database with more tables than the cache holds compiles statements again and again. Thousand nodes
per second, median [95% interval].

| database | tables | variant | statement cache | thousand nodes/s |
|---|---|---|---|---|
| 100mb_200t.db | 200 | new | 16 | 1.1 [1.1, 1.1] |
| 100mb_200t.db | 200 | reuse | 0 | 32.0 [31.4, 32.5] |
| 100mb_200t.db | 200 | reuse | 16 | 35.3 [32.9, 35.6] |
| 100mb_200t.db | 200 | reuse | 64 | 35.1 [34.6, 35.7] |
| 100mb_200t.db | 200 | reuse | 1024 | 40.5 [39.0, 41.4] |
| 10mb_5t.db | 5 | new | 16 | 12.1 [9.9, 12.7] |
| 10mb_5t.db | 5 | reuse | 0 | 33.2 [32.5, 34.7] |
| 10mb_5t.db | 5 | reuse | 16 | 51.0 [49.5, 51.4] |
| 10mb_5t.db | 5 | reuse | 64 | 50.6 [49.4, 51.4] |
| 10mb_5t.db | 5 | reuse | 1024 | 50.5 [49.9, 50.8] |
