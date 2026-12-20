# Correctness matrix

`.` = every statement result, error, schema row, table content and integrity check equal to the
independent copy; `F` = at least one difference. Columns are the scenario numbers; X17 to X19 are
probes of the contract's edges and are not counted in the last column.

| variant | 00 | 01 | 02 | 03 | 04 | 05 | 06 | 07-08 | 09 | 10 | 11 | 12 | 13 | 14 | 15 | 16 | X17 | X18 | X19 | X20 | scenarios failed |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| A  new connection per use | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | 0 of 16 |
| B  pool, no cache reset, schema id | F | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | F | F | F | 1 of 16 |
| B' pool, no cache reset, no schema id | F | F | F | F | F | F | F | F | F | F | F | F | F | F | F | . | F | F | F | F | 15 of 16 |
| C  pool, RESET_CACHE, no schema id | . | F | F | F | F | F | F | F | F | . | F | F | F | F | F | . | F | F | F | . | 13 of 16 |
| D  pool, forged counter, no schema id | . | F | F | F | F | F | F | F | F | . | F | F | F | F | F | . | F | F | F | . | 13 of 16 |
| E  pool, RESET_CACHE, schema id | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | F | F | . | 0 of 16 |
| F  pool, forged counter, schema id (default) | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | F | F | . | 0 of 16 |
| G  pool, RESET_CACHE, schema reload | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | . | 0 of 16 |
| J  pool, RESET_CACHE, unique cookie | . | . | F | F | . | F | . | . | . | . | . | . | F | . | F | . | F | F | F | . | 5 of 16 |
| J' pool, forged counter, unique cookie | . | . | F | F | . | F | . | . | . | . | . | . | F | . | F | . | F | F | F | . | 5 of 16 |
| K  pool, RESET_CACHE, unique cookie + reload on mismatch | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | F | F | . | 0 of 16 |
| H  pool, RESET_CACHE, schema content hash | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | F | F | . | 0 of 16 |
| L  pool, RESET_CACHE, schema id + reload on mismatch | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | F | F | . | 0 of 16 |
| L16 as L with a pool of 16 | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | F | F | . | 0 of 16 |
| G16 as G with a pool of 16 | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | . | 0 of 16 |
| K16 as K with a pool of 16 | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | F | F | . | 0 of 16 |
| H16 as H with a pool of 16 | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | F | F | . | 0 of 16 |
| E16 as E with a pool of 16 | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | F | F | . | 0 of 16 |
| F16 as F with a pool of 16 | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | . | F | F | F | . | 0 of 16 |
| J16 as J with a pool of 16 | . | . | F | F | . | F | . | . | . | . | . | . | F | . | F | . | F | F | F | . | 5 of 16 |
| C16 as C with a pool of 16 | . | F | F | F | F | F | F | F | F | . | F | F | F | F | F | . | F | F | F | . | 13 of 16 |

Scenarios:

- 00 data-only siblings
- 01 siblings, same cookie
- 02 independent CREATE TABLE
- 03 DROP and recreate
- 04 ALTER TABLE
- 05 divergent indexes
- 06 views and triggers
- 07-08 prepared statements
- 09 DDL rolled back
- 10 savepoints
- 11 VACUUM, page size
- 12 ancestry levels
- 13 converging migrations
- 14 concurrent branches
- 15 random walk
- 16 residual state
- X17 cookie rewound by pragma
- X18 ANALYZE, plan only
- X19 settings changed in closure
- X20 exclusive locking mode set in closure

## First difference in each failing cell

- **B  pool, no cache reset, schema id**, 00 data-only siblings: `node 4: SELECT b FROM t WHERE id = 5: got Ok([[Text("B")]]) want Ok([[Text("D")]])`
- **B  pool, no cache reset, schema id**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **B  pool, no cache reset, schema id**, X18 ANALYZE, plan only: `node 2: SELECT id FROM t WHERE a = 1 AND b = 'same' ORDER BY id: got Ok([[Integer(1)]]) want Ok([])`
- **B  pool, no cache reset, schema id**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **B  pool, no cache reset, schema id**, X20 exclusive locking mode set in closure: `node 1: SELECT id, a FROM t WHERE id = 1: got Ok([[Integer(1), Integer(222)]]) want Ok([[Integer(1), Integer(111)]])`
- **B' pool, no cache reset, no schema id**, 00 data-only siblings: `node 4: SELECT b FROM t WHERE id = 5: got Ok([[Text("B")]]) want Ok([[Text("D")]])`
- **B' pool, no cache reset, no schema id**, 01 siblings, same cookie: `node 2: SELECT * FROM x: got Ok([[Integer(1), Text("a")]]) want Err("no such table: x")`
- **B' pool, no cache reset, no schema id**, 02 independent CREATE TABLE: `INSERT INTO n VALUES (5, 6): got Err("table n has 3 columns but 2 values were supplied") want Ok([])`
- **B' pool, no cache reset, no schema id**, 03 DROP and recreate: `INSERT INTO t VALUES ('again', 2): got Err("table t has 3 columns but 2 values were supplied") want Ok([])`
- **B' pool, no cache reset, no schema id**, 04 ALTER TABLE: `UPDATE t SET c = id WHERE id < 5: got Err("no such column: c") want Ok([])`
- **B' pool, no cache reset, no schema id**, 05 divergent indexes: `CREATE UNIQUE INDEX i ON t(id, a): got Err("index i already exists") want Ok([])`
- **B' pool, no cache reset, no schema id**, 06 views and triggers: `node 6: SELECT * FROM v ORDER BY 1: got Ok([[Integer(0), Integer(11)], [Integer(1), Integer(12)], [Integer(2), Integer(12)], [Integer(3), Integer(12)], [Integer(4), Integer(13)], [Integer(5), Integer( want Ok([[Text("row1")], [Tex`
- **B' pool, no cache reset, no schema id**, 07-08 prepared statements: `node 2: SELECT * FROM p: got Ok([[Integer(10), Null]]) want Ok([[Integer(10)]])`
- **B' pool, no cache reset, no schema id**, 09 DDL rolled back: `node 2: SELECT * FROM kept: got Ok([[Integer(1)]]) want Err("no such table: kept")`
- **B' pool, no cache reset, no schema id**, 10 savepoints: `node 5: SELECT * FROM a2: got Ok([]) want Err("no such table: a2")`
- **B' pool, no cache reset, no schema id**, 11 VACUUM, page size: `apply failed: sqlite: database disk image is malformed`
- **B' pool, no cache reset, no schema id**, 12 ancestry levels: `node 45: SELECT name FROM sqlite_schema ORDER BY 1: got Ok([[Text("d1_0")], [Text("d4_4")], [Text("log")], [Text("t")], [Text("t_a")]]) want Ok([[Text("d0_0")], [Text("d2_2")], [Text("log")], [Text("t")], [Text("t_a")]])`
- **B' pool, no cache reset, no schema id**, 13 converging migrations: `apply failed: sqlite: database disk image is malformed`
- **B' pool, no cache reset, no schema id**, 14 concurrent branches: `node 11: SELECT name FROM sqlite_schema ORDER BY 1: got Ok([[Text("c1")], [Text("c10")], [Text("c4")], [Text("c7")], [Text("log")], [Text("t")], [Text("t_a")]]) want Ok([[Text("c0")], [Text("c3")], [Text("c6")], [Text("c9")], [Tex`
- **B' pool, no cache reset, no schema id**, 15 random walk: `INSERT INTO w0 VALUES ('x'): got Err("table w0 has 2 columns but 1 values were supplied") want Err("no such table: w0")`
- **B' pool, no cache reset, no schema id**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **B' pool, no cache reset, no schema id**, X18 ANALYZE, plan only: `node 2: SELECT id FROM t WHERE a = 1 AND b = 'same' ORDER BY id: got Ok([[Integer(1)]]) want Ok([])`
- **B' pool, no cache reset, no schema id**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **B' pool, no cache reset, no schema id**, X20 exclusive locking mode set in closure: `node 1: SELECT id, a FROM t WHERE id = 1: got Ok([[Integer(1), Integer(222)]]) want Ok([[Integer(1), Integer(111)]])`
- **C  pool, RESET_CACHE, no schema id**, 01 siblings, same cookie: `node 2: SELECT * FROM x: got Ok([[Real(2.5), Null]]) want Err("no such table: x")`
- **C  pool, RESET_CACHE, no schema id**, 02 independent CREATE TABLE: `INSERT INTO n VALUES (5, 6): got Err("table n has 3 columns but 2 values were supplied") want Ok([])`
- **C  pool, RESET_CACHE, no schema id**, 03 DROP and recreate: `INSERT INTO t VALUES ('again', 2): got Err("table t has 3 columns but 2 values were supplied") want Ok([])`
- **C  pool, RESET_CACHE, no schema id**, 04 ALTER TABLE: `UPDATE t SET c = id WHERE id < 5: got Err("no such column: c") want Ok([])`
- **C  pool, RESET_CACHE, no schema id**, 05 divergent indexes: `CREATE UNIQUE INDEX i ON t(id, a): got Err("index i already exists") want Ok([])`
- **C  pool, RESET_CACHE, no schema id**, 06 views and triggers: `node 7: SELECT * FROM v ORDER BY 1: got Ok([[Integer(-1), Integer(1)], [Integer(0), Integer(11)], [Integer(1), Integer(12)], [Integer(2), Integer(12)], [Integer(3), Integer(12)], [Integer(4), Integer( want Ok([[Integer(0), Integer`
- **C  pool, RESET_CACHE, no schema id**, 07-08 prepared statements: `node 2: SELECT * FROM p: got Ok([[Integer(10), Null]]) want Ok([[Integer(10)]])`
- **C  pool, RESET_CACHE, no schema id**, 09 DDL rolled back: `node 2: SELECT * FROM kept: got Ok([]) want Err("no such table: kept")`
- **C  pool, RESET_CACHE, no schema id**, 11 VACUUM, page size: `apply failed: sqlite: database disk image is malformed`
- **C  pool, RESET_CACHE, no schema id**, 12 ancestry levels: `node 45: SELECT * FROM d0_0: got Err("no such table: d0_0") want Ok([[Integer(0), Integer(0)]])`
- **C  pool, RESET_CACHE, no schema id**, 13 converging migrations: `apply failed: sqlite: database disk image is malformed`
- **C  pool, RESET_CACHE, no schema id**, 14 concurrent branches: `node 3: SELECT * FROM "c0" ORDER BY 1: got Err("no such table: c0") want Ok([[Integer(0), Integer(0)]])`
- **C  pool, RESET_CACHE, no schema id**, 15 random walk: `INSERT INTO w0 VALUES ('x'): got Err("table w0 has 2 columns but 1 values were supplied") want Err("no such table: w0")`
- **C  pool, RESET_CACHE, no schema id**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **C  pool, RESET_CACHE, no schema id**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **C  pool, RESET_CACHE, no schema id**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **D  pool, forged counter, no schema id**, 01 siblings, same cookie: `node 2: SELECT * FROM x: got Ok([[Real(2.5), Null]]) want Err("no such table: x")`
- **D  pool, forged counter, no schema id**, 02 independent CREATE TABLE: `INSERT INTO n VALUES (5, 6): got Err("table n has 3 columns but 2 values were supplied") want Ok([])`
- **D  pool, forged counter, no schema id**, 03 DROP and recreate: `INSERT INTO t VALUES ('again', 2): got Err("table t has 3 columns but 2 values were supplied") want Ok([])`
- **D  pool, forged counter, no schema id**, 04 ALTER TABLE: `UPDATE t SET c = id WHERE id < 5: got Err("no such column: c") want Ok([])`
- **D  pool, forged counter, no schema id**, 05 divergent indexes: `CREATE UNIQUE INDEX i ON t(id, a): got Err("index i already exists") want Ok([])`
- **D  pool, forged counter, no schema id**, 06 views and triggers: `node 7: SELECT * FROM v ORDER BY 1: got Ok([[Integer(-1), Integer(1)], [Integer(0), Integer(11)], [Integer(1), Integer(12)], [Integer(2), Integer(12)], [Integer(3), Integer(12)], [Integer(4), Integer( want Ok([[Integer(0), Integer`
- **D  pool, forged counter, no schema id**, 07-08 prepared statements: `node 2: SELECT * FROM p: got Ok([[Integer(10), Null]]) want Ok([[Integer(10)]])`
- **D  pool, forged counter, no schema id**, 09 DDL rolled back: `node 2: SELECT * FROM kept: got Ok([]) want Err("no such table: kept")`
- **D  pool, forged counter, no schema id**, 11 VACUUM, page size: `apply failed: sqlite: database disk image is malformed`
- **D  pool, forged counter, no schema id**, 12 ancestry levels: `node 45: SELECT * FROM d0_0: got Err("no such table: d0_0") want Ok([[Integer(0), Integer(0)]])`
- **D  pool, forged counter, no schema id**, 13 converging migrations: `apply failed: sqlite: database disk image is malformed`
- **D  pool, forged counter, no schema id**, 14 concurrent branches: `node 6: SELECT * FROM "c3" ORDER BY 1: got Err("no such table: c3") want Ok([[Integer(3), Integer(0)]])`
- **D  pool, forged counter, no schema id**, 15 random walk: `INSERT INTO w0 VALUES ('x'): got Err("table w0 has 2 columns but 1 values were supplied") want Err("no such table: w0")`
- **D  pool, forged counter, no schema id**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **D  pool, forged counter, no schema id**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **D  pool, forged counter, no schema id**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **E  pool, RESET_CACHE, schema id**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **E  pool, RESET_CACHE, schema id**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **E  pool, RESET_CACHE, schema id**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **F  pool, forged counter, schema id (default)**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **F  pool, forged counter, schema id (default)**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **F  pool, forged counter, schema id (default)**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **G  pool, RESET_CACHE, schema reload**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **J  pool, RESET_CACHE, unique cookie**, 02 independent CREATE TABLE: `INSERT INTO n VALUES (5, 6): got Err("table n has 3 columns but 2 values were supplied") want Ok([])`
- **J  pool, RESET_CACHE, unique cookie**, 03 DROP and recreate: `INSERT INTO t VALUES ('again', 2): got Err("table t has 3 columns but 2 values were supplied") want Ok([])`
- **J  pool, RESET_CACHE, unique cookie**, 05 divergent indexes: `CREATE UNIQUE INDEX i ON t(id, a): got Err("index i already exists") want Ok([])`
- **J  pool, RESET_CACHE, unique cookie**, 13 converging migrations: `apply failed: sqlite: database disk image is malformed`
- **J  pool, RESET_CACHE, unique cookie**, 15 random walk: `INSERT INTO w0 VALUES ('x'): got Err("table w0 has 2 columns but 1 values were supplied") want Err("no such table: w0")`
- **J  pool, RESET_CACHE, unique cookie**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **J  pool, RESET_CACHE, unique cookie**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **J  pool, RESET_CACHE, unique cookie**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **J' pool, forged counter, unique cookie**, 02 independent CREATE TABLE: `INSERT INTO n VALUES (5, 6): got Err("table n has 3 columns but 2 values were supplied") want Ok([])`
- **J' pool, forged counter, unique cookie**, 03 DROP and recreate: `INSERT INTO t VALUES ('again', 2): got Err("table t has 3 columns but 2 values were supplied") want Ok([])`
- **J' pool, forged counter, unique cookie**, 05 divergent indexes: `CREATE UNIQUE INDEX i ON t(id, a): got Err("index i already exists") want Ok([])`
- **J' pool, forged counter, unique cookie**, 13 converging migrations: `apply failed: sqlite: database disk image is malformed`
- **J' pool, forged counter, unique cookie**, 15 random walk: `INSERT INTO w0 VALUES ('x'): got Err("table w0 has 2 columns but 1 values were supplied") want Err("no such table: w0")`
- **J' pool, forged counter, unique cookie**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **J' pool, forged counter, unique cookie**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **J' pool, forged counter, unique cookie**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **K  pool, RESET_CACHE, unique cookie + reload on mismatch**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **K  pool, RESET_CACHE, unique cookie + reload on mismatch**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **K  pool, RESET_CACHE, unique cookie + reload on mismatch**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **H  pool, RESET_CACHE, schema content hash**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **H  pool, RESET_CACHE, schema content hash**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **H  pool, RESET_CACHE, schema content hash**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **L  pool, RESET_CACHE, schema id + reload on mismatch**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **L  pool, RESET_CACHE, schema id + reload on mismatch**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **L  pool, RESET_CACHE, schema id + reload on mismatch**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **L16 as L with a pool of 16**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **L16 as L with a pool of 16**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **L16 as L with a pool of 16**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **G16 as G with a pool of 16**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **K16 as K with a pool of 16**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **K16 as K with a pool of 16**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **K16 as K with a pool of 16**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **H16 as H with a pool of 16**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **H16 as H with a pool of 16**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **H16 as H with a pool of 16**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **E16 as E with a pool of 16**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **E16 as E with a pool of 16**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **E16 as E with a pool of 16**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **F16 as F with a pool of 16**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **F16 as F with a pool of 16**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **F16 as F with a pool of 16**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **J16 as J with a pool of 16**, 02 independent CREATE TABLE: `INSERT INTO n VALUES (5, 6): got Err("table n has 3 columns but 2 values were supplied") want Ok([])`
- **J16 as J with a pool of 16**, 03 DROP and recreate: `INSERT INTO t VALUES ('again', 2): got Err("table t has 3 columns but 2 values were supplied") want Ok([])`
- **J16 as J with a pool of 16**, 05 divergent indexes: `CREATE UNIQUE INDEX i ON t(id, a): got Err("index i already exists") want Ok([])`
- **J16 as J with a pool of 16**, 13 converging migrations: `apply failed: sqlite: database disk image is malformed`
- **J16 as J with a pool of 16**, 15 random walk: `INSERT INTO w0 VALUES ('x'): got Err("table w0 has 2 columns but 1 values were supplied") want Err("no such table: w0")`
- **J16 as J with a pool of 16**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **J16 as J with a pool of 16**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **J16 as J with a pool of 16**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
- **C16 as C with a pool of 16**, 01 siblings, same cookie: `node 2: SELECT * FROM x: got Ok([[Real(2.5), Null]]) want Err("no such table: x")`
- **C16 as C with a pool of 16**, 02 independent CREATE TABLE: `INSERT INTO n VALUES (5, 6): got Err("table n has 3 columns but 2 values were supplied") want Ok([])`
- **C16 as C with a pool of 16**, 03 DROP and recreate: `INSERT INTO t VALUES ('again', 2): got Err("table t has 3 columns but 2 values were supplied") want Ok([])`
- **C16 as C with a pool of 16**, 04 ALTER TABLE: `UPDATE t SET c = id WHERE id < 5: got Err("no such column: c") want Ok([])`
- **C16 as C with a pool of 16**, 05 divergent indexes: `CREATE UNIQUE INDEX i ON t(id, a): got Err("index i already exists") want Ok([])`
- **C16 as C with a pool of 16**, 06 views and triggers: `node 7: SELECT * FROM v ORDER BY 1: got Ok([[Integer(-1), Integer(1)], [Integer(0), Integer(11)], [Integer(1), Integer(12)], [Integer(2), Integer(12)], [Integer(3), Integer(12)], [Integer(4), Integer( want Ok([[Integer(0), Integer`
- **C16 as C with a pool of 16**, 07-08 prepared statements: `node 2: SELECT * FROM p: got Ok([[Integer(10), Null]]) want Ok([[Integer(10)]])`
- **C16 as C with a pool of 16**, 09 DDL rolled back: `node 2: SELECT * FROM kept: got Ok([]) want Err("no such table: kept")`
- **C16 as C with a pool of 16**, 11 VACUUM, page size: `apply failed: sqlite: database disk image is malformed`
- **C16 as C with a pool of 16**, 12 ancestry levels: `node 45: SELECT * FROM d0_0: got Err("no such table: d0_0") want Ok([[Integer(0), Integer(0)]])`
- **C16 as C with a pool of 16**, 13 converging migrations: `apply failed: sqlite: database disk image is malformed`
- **C16 as C with a pool of 16**, 14 concurrent branches: `node 2: SELECT * FROM "c0" ORDER BY 1: got Err("no such table: c0") want Ok([[Integer(0), Integer(0)]])`
- **C16 as C with a pool of 16**, 15 random walk: `INSERT INTO w0 VALUES ('x'): got Err("table w0 has 2 columns but 1 values were supplied") want Err("no such table: w0")`
- **C16 as C with a pool of 16**, X17 cookie rewound by pragma: `node 2: SELECT * FROM z: got Err("no such table: z") want Ok([[Integer(1)]])`
- **C16 as C with a pool of 16**, X18 ANALYZE, plan only: `node 2: EXPLAIN QUERY PLAN SELECT id FROM t WHERE a = 1 AND b = 'same': got Ok([[Integer(3), Integer(0), Integer(36), Text("SEARCH t USING INDEX t_a (a=?)")]]) want Ok([[Integer(3), Integer(0), Integer(38), Text("SEARCH t USING IN`
- **C16 as C with a pool of 16**, X19 settings changed in closure: `PRAGMA recursive_triggers = ON leaked to the next user: Ok([[Integer(0)]]) became Ok([[Integer(1)]])`
