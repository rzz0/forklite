// Peer benchmark: the forklite workload on the "mvcc" VFS of
// github.com/ncruces/go-sqlite3, the closest shipped prior work.
//
//	peerbench fork <db>
//	peerbench search <beam|mcts> <db> <frontier> <expansions>
//	peerbench fork-reuse <db>
//	peerbench search-reuse <beam|mcts> <db> <frontier> <expansions>
//
// The workload, the datasets and the random sequence are the ones in
// bench/src (Rust), so numbers are comparable line by line.
//
// A node is an mvcc.Snapshot. Expanding one follows the package's own
// model: create a named database from the snapshot, open a connection to
// it, run one transaction, take a snapshot of the result. The package has
// no way to point an open connection at another snapshot, so every
// expansion opens a connection.
//
// The "-reuse" commands are an experiment on a patched copy of the VFS
// (see reuse.go), not the peer as shipped.
package main

import (
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strconv"
	"time"

	"github.com/ncruces/go-sqlite3"
	"github.com/ncruces/go-sqlite3/vfs/mvcc"
)

// Same pragmas as the Rust engines. PEER_PRAGMAS=0 skips them, which is
// what a user of this VFS would do: it keeps journals in memory by itself.
const pragmas = "PRAGMA journal_mode=MEMORY; PRAGMA synchronous=OFF; PRAGMA temp_store=MEMORY; PRAGMA cache_size=256;"

var usePragmas = os.Getenv("PEER_PRAGMAS") != "0"

// rng is SplitMix64, identical to bench/src/lib.rs.
type rng struct{ s uint64 }

func (r *rng) next() uint64 {
	r.s += 0x9E3779B97F4A7C15
	z := r.s
	z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9
	z = (z ^ (z >> 27)) * 0x94D049BB133111EB
	return z ^ (z >> 31)
}

func (r *rng) below(n uint64) uint64 { return r.next() % n }

type shape struct{ tables, rows uint64 }

func check(err error) {
	if err != nil {
		panic(err)
	}
}

var nextName uint64

func freshName() string {
	nextName++
	return "n" + strconv.FormatUint(nextName, 10)
}

// open creates a database from the snapshot and connects to it.
func open(snap mvcc.Snapshot) (string, *sqlite3.Conn) {
	name := freshName()
	mvcc.Create(name, snap)
	conn, err := sqlite3.Open("file:/" + name + "?vfs=mvcc")
	check(err)
	if usePragmas {
		check(conn.Exec(pragmas))
	}
	return name, conn
}

func closeDB(name string, conn *sqlite3.Conn) {
	check(conn.Close())
	mvcc.Delete(name)
}

func queryInt(conn *sqlite3.Conn, sql string) int64 {
	stmt, _, err := conn.Prepare(sql)
	check(err)
	defer stmt.Close()
	if !stmt.Step() {
		check(stmt.Err())
		panic("no row: " + sql)
	}
	return stmt.ColumnInt64(0)
}

func shapeOf(snap mvcc.Snapshot) shape {
	name, conn := open(snap)
	defer closeDB(name, conn)
	return shape{
		tables: uint64(queryInt(conn, "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name GLOB 't[0-9]*'")),
		rows:   uint64(queryInt(conn, "SELECT MAX(id) FROM t0")),
	}
}

// expandNode is expand_node in bench/src/lib.rs: 5 point reads and 2
// single-row updates on one table. The caller supplies the transaction.
func expandNode(conn *sqlite3.Conn, sh shape, r *rng) int64 {
	table := r.below(sh.tables)
	var score int64
	read, _, err := conn.Prepare(fmt.Sprintf("SELECT v FROM t%d WHERE id = ?1", table))
	check(err)
	for i := 0; i < 5; i++ {
		check(read.BindInt64(1, int64(r.below(sh.rows))+1))
		if !read.Step() {
			check(read.Err())
			panic("row missing")
		}
		score += read.ColumnInt64(0)
		check(read.Reset())
	}
	check(read.Close())
	write, _, err := conn.Prepare(fmt.Sprintf("UPDATE t%d SET v = ?1 WHERE id = ?2", table))
	check(err)
	for i := 0; i < 2; i++ {
		id := int64(r.below(sh.rows)) + 1
		value := int64(r.below(1000))
		check(write.BindInt64(1, value))
		check(write.BindInt64(2, id))
		check(write.Exec())
	}
	check(write.Close())
	return score + int64(r.below(1000))
}

// expand derives a child of parent: fork, one transaction, snapshot.
func expand(parent mvcc.Snapshot, sh shape, r *rng) (int64, mvcc.Snapshot) {
	name, conn := open(parent)
	check(conn.Exec("BEGIN"))
	score := expandNode(conn, sh, r)
	check(conn.Exec("COMMIT"))
	child := mvcc.TakeSnapshot(name)
	closeDB(name, conn)
	return score, child
}

type samples []time.Duration

func fmtNs(d time.Duration) string {
	ns := float64(d.Nanoseconds())
	switch {
	case ns < 1e3:
		return fmt.Sprintf("%.0f ns", ns)
	case ns < 1e6:
		return fmt.Sprintf("%.1f us", ns/1e3)
	case ns < 1e9:
		return fmt.Sprintf("%.2f ms", ns/1e6)
	}
	return fmt.Sprintf("%.2f s", ns/1e9)
}

func (s samples) summary() string {
	sort.Slice(s, func(i, j int) bool { return s[i] < s[j] })
	at := func(q float64) time.Duration { return s[int(float64(len(s)-1)*q+0.5)] }
	return fmt.Sprintf("p50 %9s  p99 %9s  max %9s  (n=%d)", fmtNs(at(0.50)), fmtNs(at(0.99)), fmtNs(s[len(s)-1]), len(s))
}

func fmtBytes(b uint64) string {
	const mib = 1024 * 1024
	switch {
	case b < mib:
		return fmt.Sprintf("%.1f KiB", float64(b)/1024)
	case b < 1024*mib:
		return fmt.Sprintf("%.1f MiB", float64(b)/mib)
	}
	return fmt.Sprintf("%.2f GiB", float64(b)/(1024*mib))
}

// liveBytes is the heap in use after a full collection. The translated
// SQLite keeps its memory in Go slices, so this covers it too.
func liveBytes() uint64 {
	runtime.GC()
	var m runtime.MemStats
	runtime.ReadMemStats(&m)
	return m.HeapAlloc
}

func load(path string) (mvcc.Snapshot, time.Duration, int) {
	data, err := os.ReadFile(path)
	check(err)
	t0 := now()
	snap := mvcc.NewSnapshot(string(data))
	return snap, (now() - t0), len(data)
}

func cmdFork(path string) {
	before := liveBytes()
	base, importTime, size := load(path)
	sh := shapeOf(base)
	fmt.Printf("# ncruces mvcc %s (%s, {tables: %d, rows: %d}, pragmas %v)\n",
		path, fmtBytes(uint64(size)), sh.tables, sh.rows, usePragmas)
	fmt.Printf("import                 %s , resident %s\n", fmtNs(importTime), fmtBytes(liveBytes()-before))

	// The fork itself, with no connection: create a database from a
	// snapshot, take a snapshot of it, delete it.
	const rounds = 1_000_000
	t0 := now()
	for i := 0; i < rounds; i++ {
		mvcc.Create("probe", base)
		_ = mvcc.TakeSnapshot("probe")
		mvcc.Delete("probe")
	}
	fmt.Printf("create+snapshot+delete mean %s per call\n", fmtNs((now()-t0)/rounds))

	// Fork to first query, by phase.
	r := &rng{5}
	var open_, prepare, query, total samples
	for i := 0; i < 2000; i++ {
		table := r.below(sh.tables)
		id := int64(r.below(sh.rows)) + 1
		t0 := now()
		name, conn := open(base)
		t1 := now()
		stmt, _, err := conn.Prepare(fmt.Sprintf("SELECT v FROM t%d WHERE id = ?1", table))
		check(err)
		t2 := now()
		check(stmt.BindInt64(1, id))
		if !stmt.Step() {
			check(stmt.Err())
			panic("row missing")
		}
		_ = stmt.ColumnInt64(0)
		t3 := now()
		open_ = append(open_, t1-t0)
		prepare = append(prepare, t2-t1)
		query = append(query, t3-t2)
		total = append(total, t3-t0)
		check(stmt.Close())
		closeDB(name, conn)
	}
	fmt.Printf("fork (open+pragmas)    %s\n", open_.summary())
	fmt.Printf("prepare                %s\n", prepare.summary())
	fmt.Printf("first query            %s\n", query.summary())
	fmt.Printf("fork to first query    %s\n", total.summary())

	// The unit of the search workload: one node expansion, kept and dropped.
	var expandS, closeS samples
	for i := 0; i < 2000; i++ {
		t0 := now()
		_, child := expand(base, sh, r)
		expandS = append(expandS, (now() - t0))
		_ = child
	}
	fmt.Printf("expand node            %s\n", expandS.summary())

	// The same expansion with the close and delete timed apart.
	var workS samples
	for i := 0; i < 2000; i++ {
		t0 := now()
		name, conn := open(base)
		check(conn.Exec("BEGIN"))
		expandNode(conn, sh, r)
		check(conn.Exec("COMMIT"))
		_ = mvcc.TakeSnapshot(name)
		t1 := now()
		closeDB(name, conn)
		workS = append(workS, t1-t0)
		closeS = append(closeS, (now() - t1))
	}
	fmt.Printf("  open+work+snapshot   %s\n", workS.summary())
	fmt.Printf("  close+delete         %s\n", closeS.summary())

	// Memory held by retained snapshots, by amount written.
	for _, rows := range []int{1, 10, 100, 1000} {
		count := 1000
		if rows == 1000 {
			count = 100
		}
		before := liveBytes()
		kept := make([]mvcc.Snapshot, 0, count)
		for i := 0; i < count; i++ {
			name, conn := open(base)
			check(conn.Exec("BEGIN"))
			table := r.below(sh.tables)
			stmt, _, err := conn.Prepare(fmt.Sprintf("UPDATE t%d SET v = ?1 WHERE id = ?2", table))
			check(err)
			for j := 0; j < rows; j++ {
				check(stmt.BindInt64(1, int64(r.below(1000))))
				check(stmt.BindInt64(2, int64(r.below(sh.rows))+1))
				check(stmt.Exec())
			}
			check(stmt.Close())
			check(conn.Exec("COMMIT"))
			kept = append(kept, mvcc.TakeSnapshot(name))
			closeDB(name, conn)
		}
		after := liveBytes()
		fmt.Printf("memory per snapshot    %4d random-row update(s): %s\n", rows, fmtBytes((after-before)/uint64(len(kept))))
		runtime.KeepAlive(kept)
	}

	// Steady state on one connection.
	name, conn := open(base)
	stmts := map[string]*sqlite3.Stmt{}
	cached := func(sql string) *sqlite3.Stmt {
		if s, ok := stmts[sql]; ok {
			return s
		}
		s, _, err := conn.Prepare(sql)
		check(err)
		stmts[sql] = s
		return s
	}
	r = &rng{7}
	const reads = 200_000
	t0 = now()
	for i := 0; i < reads; i++ {
		table := r.below(sh.tables)
		id := int64(r.below(sh.rows)) + 1
		s := cached(fmt.Sprintf("SELECT v FROM t%d WHERE id = ?1", table))
		check(s.BindInt64(1, id))
		if !s.Step() {
			check(s.Err())
			panic("row missing")
		}
		_ = s.ColumnInt64(0)
		check(s.Reset())
	}
	readRate := float64(reads) / (now() - t0).Seconds()
	const writes = 50_000
	t0 = now()
	for i := 0; i < writes; i++ {
		table := r.below(sh.tables)
		id := int64(r.below(sh.rows)) + 1
		s := cached(fmt.Sprintf("UPDATE t%d SET v = ?1 WHERE id = ?2", table))
		check(s.BindInt64(1, int64(r.below(1000))))
		check(s.BindInt64(2, id))
		check(s.Exec())
	}
	writeRate := float64(writes) / (now() - t0).Seconds()
	fmt.Printf("%-22s steady state  %10.0f point reads/s  %10.0f update txns/s\n", "ncruces mvcc", readRate, writeRate)
	for _, s := range stmts {
		check(s.Close())
	}
	closeDB(name, conn)
}

type meter struct {
	expansions uint64
	peak       uint64
	started    time.Duration
	checksum   int64
}

// tick samples the heap every so often: reading it stops the world.
func (m *meter) tick(score int64) {
	m.expansions++
	m.checksum += score
	if m.expansions%500 == 0 {
		var s runtime.MemStats
		runtime.ReadMemStats(&s)
		if s.HeapAlloc > m.peak {
			m.peak = s.HeapAlloc
		}
	}
}

// expander derives a scored child from a node.
type expander[N any] func(parent N, r *rng) (int64, N)

func beam[N any](root N, expand expander[N], width int, expansions uint64, m *meter) []N {
	const branch = 4
	type scored struct {
		score int64
		node  N
	}
	r := &rng{11}
	frontier := []N{root}
	for m.expansions < expansions {
		next := make([]scored, 0, width)
		for _, parent := range frontier {
			for b := 0; b < branch; b++ {
				score, child := expand(parent, r)
				if len(next) < width {
					next = append(next, scored{score, child})
				} else {
					worst := 0
					for i := range next {
						if next[i].score < next[worst].score {
							worst = i
						}
					}
					if score > next[worst].score {
						next[worst] = scored{score, child}
					}
				}
				m.tick(score)
			}
		}
		frontier = frontier[:0]
		for _, s := range next {
			frontier = append(frontier, s.node)
		}
	}
	return frontier
}

func mcts[N any](root N, expand expander[N], frontierCap int, expansions uint64, m *meter) []N {
	r := &rng{13}
	nodes := []N{root}
	for m.expansions < expansions {
		pick := r.below(uint64(len(nodes)))
		score, child := expand(nodes[pick], r)
		nodes = append(nodes, child)
		if len(nodes) > frontierCap {
			evict := r.below(uint64(len(nodes)))
			nodes[evict] = nodes[len(nodes)-1]
			nodes = nodes[:len(nodes)-1]
		}
		m.tick(score)
	}
	return nodes
}

func runSearch[N any](label, shapeName, path string, frontier int, expansions uint64, idle, loaded uint64, root N, expand expander[N]) {
	m := &meter{started: now()}
	var alive []N
	switch shapeName {
	case "beam":
		alive = beam(root, expand, frontier, expansions, m)
	case "mcts":
		alive = mcts(root, expand, frontier, expansions, m)
	default:
		panic("unknown shape " + shapeName)
	}
	elapsed := now() - m.started
	live := liveBytes() - idle
	var s runtime.MemStats
	runtime.ReadMemStats(&s)
	fmt.Printf("search %-13s %-4s %-18s frontier %5d  %6d expansions  %9.0f nodes/s  live at end %10s  peak heap %10s  from OS %10s  (database %s)  checksum %d\n",
		label, shapeName, filepath.Base(path), frontier, m.expansions,
		float64(m.expansions)/elapsed.Seconds(),
		fmtBytes(live), fmtBytes(m.peak), fmtBytes(s.Sys), fmtBytes(loaded), m.checksum)
	runtime.KeepAlive(alive)
}

func cmdSearch(shapeName, path string, frontier int, expansions uint64) {
	idle := liveBytes()
	root, _, _ := load(path)
	sh := shapeOf(root)
	loaded := liveBytes() - idle
	runSearch("ncruces", shapeName, path, frontier, expansions, idle, loaded, root,
		func(parent mvcc.Snapshot, r *rng) (int64, mvcc.Snapshot) { return expand(parent, sh, r) })
}

func main() {
	args := os.Args[1:]
	switch {
	case len(args) == 2 && args[0] == "fork":
		cmdFork(args[1])
	case len(args) == 1 && args[0] == "schema-check":
		cmdSchemaCheck()
	case len(args) == 1 && args[0] == "info":
		cmdInfo()
	case len(args) == 3 && args[0] == "work":
		rounds, err := strconv.Atoi(args[2])
		check(err)
		cmdWork(args[1], rounds)
	case len(args) == 2 && args[0] == "fork-reuse":
		cmdForkReuse(args[1])
	case len(args) == 5 && (args[0] == "search" || args[0] == "search-reuse"):
		frontier, err := strconv.Atoi(args[3])
		check(err)
		expansions, err := strconv.ParseUint(args[4], 10, 64)
		check(err)
		if args[0] == "search" {
			cmdSearch(args[1], args[2], frontier, expansions)
		} else {
			cmdSearchReuse(args[1], args[2], frontier, expansions)
		}
	default:
		fmt.Fprintln(os.Stderr, "usage: peerbench info | schema-check | work <db> <rounds> | fork <db> | fork-reuse <db> | search[-reuse] <beam|mcts> <db> <frontier> <expansions>")
		os.Exit(2)
	}
}
