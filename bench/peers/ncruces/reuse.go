package main

// Experiment: what the peer would do with connection reuse.
//
// The copy of the VFS in ./mvccx adds one function, Reset, that swaps the
// contents of an existing database. With it one connection can serve every
// expansion: point its database at the parent snapshot, purge the page
// cache with SQLite's SQLITE_FCNTL_RESET_CACHE, run the transaction, take a
// snapshot. This is not something the shipped package can do, and it is
// only safe here because the workload never changes the schema.

import (
	"fmt"
	"os"
	"runtime"

	"github.com/ncruces/go-sqlite3"

	"peerbench/mvccx"
)

// reuser is one long-lived connection and its statement cache.
type reuser struct {
	conn  *sqlite3.Conn
	stmts map[string]*sqlite3.Stmt
	sh    shape
}

const reuseName = "work"

func newReuser(root mvccx.Snapshot) *reuser {
	mvccx.Create(reuseName, root)
	conn, err := sqlite3.Open("file:/" + reuseName + "?vfs=mvccx")
	check(err)
	if usePragmas {
		check(conn.Exec(pragmas))
	}
	u := &reuser{conn: conn, stmts: map[string]*sqlite3.Stmt{}}
	u.sh = shape{
		tables: uint64(queryInt(conn, "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name GLOB 't[0-9]*'")),
		rows:   uint64(queryInt(conn, "SELECT MAX(id) FROM t0")),
	}
	return u
}

func (u *reuser) cached(sql string) *sqlite3.Stmt {
	if s, ok := u.stmts[sql]; ok {
		return s
	}
	s, _, err := u.conn.Prepare(sql)
	check(err)
	u.stmts[sql] = s
	return s
}

// bind points the connection at a snapshot.
func (u *reuser) bind(snap mvccx.Snapshot) {
	mvccx.Reset(reuseName, snap)
	_, err := u.conn.FileControl("main", sqlite3.FCNTL_RESET_CACHE)
	check(err)
}

// expand is expand() and expandNode() of main.go on the reused connection.
func (u *reuser) expand(parent mvccx.Snapshot, r *rng) (int64, mvccx.Snapshot) {
	u.bind(parent)
	check(u.conn.Exec("BEGIN"))
	table := r.below(u.sh.tables)
	var score int64
	read := u.cached(fmt.Sprintf("SELECT v FROM t%d WHERE id = ?1", table))
	for i := 0; i < 5; i++ {
		check(read.BindInt64(1, int64(r.below(u.sh.rows))+1))
		if !read.Step() {
			check(read.Err())
			panic("row missing")
		}
		score += read.ColumnInt64(0)
		check(read.Reset())
	}
	write := u.cached(fmt.Sprintf("UPDATE t%d SET v = ?1 WHERE id = ?2", table))
	for i := 0; i < 2; i++ {
		id := int64(r.below(u.sh.rows)) + 1
		value := int64(r.below(1000))
		check(write.BindInt64(1, value))
		check(write.BindInt64(2, id))
		check(write.Exec())
	}
	check(u.conn.Exec("COMMIT"))
	return score + int64(r.below(1000)), mvccx.TakeSnapshot(reuseName)
}

func loadX(path string) (mvccx.Snapshot, int) {
	data, err := os.ReadFile(path)
	check(err)
	return mvccx.NewSnapshot(string(data)), len(data)
}

func cmdSearchReuse(shapeName, path string, frontier int, expansions uint64) {
	idle := liveBytes()
	root, _ := loadX(path)
	u := newReuser(root)
	loaded := liveBytes() - idle
	runSearch("ncruces+reuse", shapeName, path, frontier, expansions, idle, loaded, root, u.expand)
	runtime.KeepAlive(u)
}

func cmdForkReuse(path string) {
	base, size := loadX(path)
	u := newReuser(base)
	fmt.Printf("# ncruces mvcc, patched for connection reuse %s (%s, {tables: %d, rows: %d}, pragmas %v)\n",
		path, fmtBytes(uint64(size)), u.sh.tables, u.sh.rows, usePragmas)
	r := &rng{5}

	var expandS, readS samples
	for i := 0; i < 2000; i++ {
		t0 := now()
		_, child := u.expand(base, r)
		expandS = append(expandS, now()-t0)
		_ = child
	}
	fmt.Printf("expand node            %s\n", expandS.summary())

	for i := 0; i < 2000; i++ {
		table := r.below(u.sh.tables)
		id := int64(r.below(u.sh.rows)) + 1
		t0 := now()
		u.bind(base)
		s := u.cached(fmt.Sprintf("SELECT v FROM t%d WHERE id = ?1", table))
		check(s.BindInt64(1, id))
		if !s.Step() {
			check(s.Err())
			panic("row missing")
		}
		_ = s.ColumnInt64(0)
		check(s.Reset())
		readS = append(readS, now()-t0)
	}
	fmt.Printf("read one row           %s\n", readS.summary())

	// Memory per retained snapshot after 10 random-row updates.
	before := liveBytes()
	kept := make([]mvccx.Snapshot, 0, 1000)
	for i := 0; i < 1000; i++ {
		u.bind(base)
		check(u.conn.Exec("BEGIN"))
		table := r.below(u.sh.tables)
		stmt := u.cached(fmt.Sprintf("UPDATE t%d SET v = ?1 WHERE id = ?2", table))
		for j := 0; j < 10; j++ {
			check(stmt.BindInt64(1, int64(r.below(1000))))
			check(stmt.BindInt64(2, int64(r.below(u.sh.rows))+1))
			check(stmt.Exec())
		}
		check(u.conn.Exec("COMMIT"))
		kept = append(kept, mvccx.TakeSnapshot(reuseName))
	}
	fmt.Printf("memory per snapshot      10 random-row update(s): %s\n", fmtBytes((liveBytes()-before)/uint64(len(kept))))
	runtime.KeepAlive(kept)
}
