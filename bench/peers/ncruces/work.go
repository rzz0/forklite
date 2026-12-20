package main

// Transaction-size sweep on the reuse experiment, for the comparison of
// storage layers in docs/benchmarks.md. Same statements, same
// random draws and same row format as `study work` in bench/src/bin/study.rs.

import (
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strconv"
	"time"

	"github.com/ncruces/go-sqlite3"
	"github.com/ncruces/go-sqlite3/ext/serdes"

	"peerbench/mvccx"
)

var processStart = time.Now()

type workload struct{ reads, writes, scan uint64 }

var workloads = []workload{
	{5, 2, 0},
	{0, 1, 0}, {0, 4, 0}, {0, 16, 0}, {0, 64, 0}, {0, 256, 0}, {0, 1024, 0},
	{1, 0, 0}, {16, 0, 0}, {256, 0, 0}, {4096, 0, 0},
	{0, 0, 1000}, {0, 0, 20000},
}

// work runs one transaction. With fork it first points the connection at
// parent and afterwards takes a snapshot; without, it runs on whatever the
// connection holds, which is the baseline with no fork at all.
func (u *reuser) work(parent mvccx.Snapshot, r *rng, w workload, fork bool) (int64, mvccx.Snapshot) {
	if fork {
		u.bind(parent)
	}
	check(u.conn.Exec("BEGIN"))
	table := r.below(u.sh.tables)
	var score int64
	if w.reads > 0 {
		read := u.cached(fmt.Sprintf("SELECT v FROM t%d WHERE id = ?1", table))
		for i := uint64(0); i < w.reads; i++ {
			check(read.BindInt64(1, int64(r.below(u.sh.rows))+1))
			if !read.Step() {
				check(read.Err())
				panic("row missing")
			}
			score += read.ColumnInt64(0)
			check(read.Reset())
		}
	}
	if w.writes > 0 {
		write := u.cached(fmt.Sprintf("UPDATE t%d SET v = ?1 WHERE id = ?2", table))
		for i := uint64(0); i < w.writes; i++ {
			id := int64(r.below(u.sh.rows)) + 1
			value := int64(r.below(1000))
			check(write.BindInt64(1, value))
			check(write.BindInt64(2, id))
			check(write.Exec())
			score += value
		}
	}
	if w.scan > 0 {
		low := int64(r.below(u.sh.rows-w.scan)) + 1
		scan := u.cached(fmt.Sprintf("SELECT sum(v) FROM t%d WHERE id BETWEEN ?1 AND ?2", table))
		check(scan.BindInt64(1, low))
		check(scan.BindInt64(2, low+int64(w.scan)-1))
		if !scan.Step() {
			check(scan.Err())
			panic("no sum")
		}
		score += scan.ColumnInt64(0)
		check(scan.Reset())
	}
	check(u.conn.Exec("COMMIT"))
	if !fork {
		return score, parent
	}
	return score, mvccx.TakeSnapshot(reuseName)
}

func rowSummary(s []time.Duration) string {
	sort.Slice(s, func(i, j int) bool { return s[i] < s[j] })
	at := func(q float64) int64 { return s[int(float64(len(s)-1)*q+0.5)].Nanoseconds() }
	var sum int64
	for _, d := range s {
		sum += d.Nanoseconds()
	}
	return fmt.Sprintf("n=%d\tp50=%d\tmean=%.0f\tp95=%d\tp99=%d\tp999=%d\tmin=%d\tmax=%d",
		len(s), at(0.50), float64(sum)/float64(len(s)), at(0.95), at(0.99), at(0.999), s[0].Nanoseconds(), s[len(s)-1].Nanoseconds())
}

func cmdWork(path string, rounds int) {
	root, _ := loadX(path)
	u := newReuser(root)
	// Each pass of the cross-system sweep is a process of its own; the
	// script gives every pass another order.
	orderSeed := uint64(55)
	if v, err := strconv.ParseUint(os.Getenv("STUDY_ORDER_SEED"), 10, 64); err == nil {
		orderSeed = v
	}
	order := &rng{orderSeed}
	for round := 0; round < rounds; round++ {
		type cell struct {
			w     workload
			fork  bool
			stock bool
		}
		var cells []cell
		for _, w := range workloads {
			cells = append(cells, cell{w, true, false}, cell{w, false, false}, cell{w, false, true})
		}
		for i := len(cells) - 1; i > 0; i-- {
			j := order.below(uint64(i) + 1)
			cells[i], cells[j] = cells[j], cells[i]
		}
		for _, c := range cells {
			w := c.w
			system := "ncruces-reuse"
			runner := u
			if c.stock {
				// The baseline with none of the branching layer: SQLite's
				// own in-memory database holding a copy of the dataset,
				// the same pragmas, statements kept prepared.
				system = "ncruces-stock"
				runner = newStock(path, u.sh)
			} else if !c.fork {
				system = "ncruces-nofork"
				u.bind(root)
			}
			r := &rng{13}
			nodes := []mvccx.Snapshot{root}
			op := func() time.Duration {
				t0 := now()
				if !c.fork {
					runner.work(root, r, w, false)
					return now() - t0
				}
				parent := nodes[r.below(uint64(len(nodes)))]
				_, child := u.work(parent, r, w, true)
				nodes = append(nodes, child)
				if len(nodes) > 100 {
					evict := r.below(uint64(len(nodes)))
					nodes[evict] = nodes[len(nodes)-1]
					nodes = nodes[:len(nodes)-1]
				}
				return now() - t0
			}
			for i := 0; i < 30; i++ {
				op()
			}
			var all []time.Duration
			started := now()
			for len(all) < 20000 && (len(all) < 30 || now()-started < 300*time.Millisecond) {
				all = append(all, op())
			}
			fmt.Printf("ROW\texp=work\tsystem=%s\tprobe=0\tdb=%s\tround=%d\treads=%d\twrites=%d\tscan=%d\t%s\n",
				system, filepath.Base(path), round, w.reads, w.writes, w.scan, rowSummary(all))
			if c.stock {
				for _, s := range runner.stmts {
					check(s.Close())
				}
				check(runner.conn.Close())
			}
		}
	}
	// What one reading of the clock costs: every sample contains one pair.
	started := time.Now()
	var sink time.Duration
	for i := 0; i < 1000000; i++ {
		t0 := now()
		sink += now() - t0
	}
	fmt.Printf("INFO\tncruces\tclock\tns_per_pair=%.1f\torder_seed=%d\t%d\n",
		float64(time.Since(started).Nanoseconds())/1e6, orderSeed, sink%2)
	fmt.Printf("INFO\tncruces\tPRAGMA page_size on the dataset\t%d\n", queryInt(u.conn, "PRAGMA page_size"))
	// What the garbage collector did on other cores while the loops above
	// were timed: the release of dropped snapshots is its work here, and
	// is inside the timed operation in the Rust library.
	var m runtime.MemStats
	runtime.ReadMemStats(&m)
	fmt.Printf("INFO\tncruces\tgc\tcycles=%d\tpause_total_ms=%.1f\tgc_cpu_fraction=%.4f\tprocs=%d\twall_s=%.1f\n",
		m.NumGC, float64(m.PauseTotalNs)/1e6, m.GCCPUFraction, runtime.GOMAXPROCS(0), time.Since(processStart).Seconds())
}

// newStock opens SQLite's own in-memory database on a copy of the dataset.
func newStock(path string, sh shape) *reuser {
	data, err := os.ReadFile(path)
	check(err)
	conn, err := sqlite3.Open(":memory:")
	check(err)
	check(serdes.Deserialize(conn, "main", data))
	if usePragmas {
		check(conn.Exec(pragmas))
	}
	return &reuser{conn: conn, stmts: map[string]*sqlite3.Stmt{}, sh: sh}
}

// cmdInfo prints what a fair comparison has to match.
func cmdInfo() {
	var f freshStepper
	// An empty database reports this VFS's default page size; the benchmark
	// datasets carry their own (4096) in the file header.
	empty := mvccx.NewSnapshot("")
	for _, sql := range []string{
		"SELECT sqlite_version()", "SELECT sqlite_source_id()", "PRAGMA compile_options",
		"PRAGMA page_size", "PRAGMA cache_size", "PRAGMA journal_mode", "PRAGMA synchronous",
		"PRAGMA foreign_keys", "PRAGMA temp_store", "PRAGMA locking_mode", "PRAGMA auto_vacuum",
	} {
		got, _ := f.run(empty, sql)
		fmt.Printf("INFO\tncruces\t%s\t%s\n", sql, got)
	}
}
