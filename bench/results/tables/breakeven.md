# State management against work done outside the database

One node costs its database work plus `external` microseconds of other work (a busy wait, or a loop
over a 16 MiB buffer in the `cache-hostile` rows). `reuse` and `new` are this library with and without
connection reuse; `copy` deserializes a full copy of the parent and serializes the child.


## 10mb_5t.db: microseconds per node, median [95% interval]

| engine | external work | 0 us | 1 us | 10 us | 100 us | 1,000 us | 10,000 us |
|---|---|---|---|---|---|---|---|
| reuse | busy wait | 15.3 [14.8, 15.8] | 16.1 [15.8, 16.6] | 25.6 [25.2, 26.9] | 116 [116, 117] | 1,020 [1,019, 1,021] | 10,036 [10,034, 10,042] |
| reuse | cache-hostile |  |  |  | 120 [120, 121] | 1,025 [1,024, 1,028] | 10,047 [10,043, 10,055] |
| new | busy wait | 70.3 [70.1, 70.8] | 70.6 [69.9, 71.3] | 80.2 [79.4, 80.3] | 171 [170, 171] | 1,076 [1,076, 1,079] | 10,114 [10,109, 10,130] |
| new | cache-hostile |  |  |  | 175 [174, 177] | 1,085 [1,084, 1,091] | 10,139 [10,128, 10,176] |
| copy | busy wait | 2,774 [2,729, 2,991] | 2,735 [2,720, 2,799] | 2,761 [2,751, 2,840] | 2,850 [2,824, 3,058] | 3,768 [3,755, 3,965] | 12,794 [12,726, 13,033] |
| copy | cache-hostile |  |  |  | 2,874 [2,844, 2,934] | 3,836 [3,799, 3,895] | 12,924 [12,831, 12,995] |

Throughput ratio against `reuse`: measured, and predicted by adding the external time to the
cost measured with no external work.

| pair | external work | 0 us | 1 us | 10 us | 100 us | 1,000 us | 10,000 us |
|---|---|---|---|---|---|---|---|
| new / reuse | busy wait | 4.59 (4.59) | 4.39 (4.37) | 3.13 (3.17) | 1.48 (1.48) | 1.05 (1.05) | 1.01 (1.01) |
| new / reuse | cache-hostile |  |  |  | 1.46 (1.48) | 1.06 (1.05) | 1.01 (1.01) |
| copy / reuse | busy wait | 181.31 (181.31) | 169.88 (170.25) | 107.85 (110.04) | 24.54 (24.93) | 3.69 (3.72) | 1.27 (1.28) |
| copy / reuse | cache-hostile |  |  |  | 24.03 (24.93) | 3.74 (3.72) | 1.29 (1.28) |

Largest external time per node at which replacing the slower engine still raises throughput by
the given amount (from the costs with no external work):

| replacement | cost per node (us) | >1% | >5% | >10% | >25% | >50% | >100% |
|---|---|---|---|---|---|---|---|
| new -> reuse | 70.3 -> 15.3 | 5,485 us | 1,085 us | 535 us | 205 us | 95 us | 40 us |
| copy -> reuse | 2,774 -> 15.3 | 275,855 us | 55,159 us | 27,572 us | 11,020 us | 5,502 us | 2,743 us |

## 100mb_20t.db: microseconds per node, median [95% interval]

| engine | external work | 0 us | 1 us | 10 us | 100 us | 1,000 us | 10,000 us |
|---|---|---|---|---|---|---|---|
| reuse | busy wait | 25.1 [24.9, 25.6] | 26.3 [26.0, 26.7] | 35.5 [35.3, 36.2] | 127 [127, 127] | 1,033 [1,032, 1,044] | 10,051 [10,048, 10,058] |
| reuse | cache-hostile |  |  |  | 131 [130, 131] | 1,040 [1,038, 1,056] | 10,074 [10,068, 10,092] |
| new | busy wait | 137 [136, 145] | 138 [137, 141] | 147 [146, 155] | 238 [236, 244] | 1,146 [1,143, 1,151] | 10,183 [10,174, 10,192] |
| new | cache-hostile |  |  |  | 244 [239, 247] | 1,157 [1,154, 1,161] | 10,222 [10,202, 10,295] |
| copy | busy wait | 28,462 [28,441, 28,718] | 28,483 [28,349, 28,626] | 28,631 [28,350, 29,970] | 28,600 [28,435, 29,030] | 29,059 [28,986, 29,180] | 37,865 [37,734, 37,948] |
| copy | cache-hostile |  |  |  | 28,573 [28,525, 28,763] | 29,106 [28,901, 29,316] | 38,330 [38,282, 38,419] |

Throughput ratio against `reuse`: measured, and predicted by adding the external time to the
cost measured with no external work.

| pair | external work | 0 us | 1 us | 10 us | 100 us | 1,000 us | 10,000 us |
|---|---|---|---|---|---|---|---|
| new / reuse | busy wait | 5.47 (5.47) | 5.25 (5.30) | 4.15 (4.19) | 1.88 (1.90) | 1.11 (1.11) | 1.01 (1.01) |
| new / reuse | cache-hostile |  |  |  | 1.87 (1.90) | 1.11 (1.11) | 1.01 (1.01) |
| copy / reuse | busy wait | 1133.93 (1133.93) | 1083.00 (1090.52) | 806.51 (811.16) | 225.56 (228.31) | 28.14 (28.74) | 3.77 (3.84) |
| copy / reuse | cache-hostile |  |  |  | 218.11 (228.31) | 27.99 (28.74) | 3.80 (3.84) |

Largest external time per node at which replacing the slower engine still raises throughput by
the given amount (from the costs with no external work):

| replacement | cost per node (us) | >1% | >5% | >10% | >25% | >50% | >100% |
|---|---|---|---|---|---|---|---|
| new -> reuse | 137 -> 25.1 | 11,185 us | 2,217 us | 1,096 us | 423 us | 199 us | 87 us |
| copy -> reuse | 28,462 -> 25.1 | 2,843,635 us | 568,707 us | 284,341 us | 113,721 us | 56,848 us | 28,412 us |
