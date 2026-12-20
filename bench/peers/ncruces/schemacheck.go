package main

// Correctness check for the reuse experiment of reuse.go when branches
// change the schema.
//
// One connection is pointed at snapshot after snapshot with mvccx.Reset and
// SQLITE_FCNTL_RESET_CACHE, exactly as reuse.go does. The same programs run
// three ways:
//
//	fresh   a new connection for every step (what the shipped package does)
//	reuse   one connection, page cache reset only (the patch of reuse.go)
//	reload  as reuse, plus PRAGMA writable_schema=RESET after every switch
//
// "fresh" is the reference. The programs are the minimal counterexamples
// of forklite/tests/schema_reuse.rs.

import (
	"fmt"
	"strings"

	"github.com/ncruces/go-sqlite3"

	"peerbench/mvccx"
)

type stepper interface {
	// run executes sql on a database whose content is snap and returns the
	// rows as text, or the error, and the state after it.
	run(snap mvccx.Snapshot, sql string) (string, mvccx.Snapshot)
}

func rowsOf(conn *sqlite3.Conn, sql string) string {
	var out []string
	rest := sql
	for strings.TrimSpace(rest) != "" {
		stmt, tail, err := conn.Prepare(rest)
		if err != nil {
			return "error: " + err.Error()
		}
		rest = tail
		if stmt == nil {
			continue
		}
		for stmt.Step() {
			var cols []string
			for i := 0; i < stmt.ColumnCount(); i++ {
				if stmt.ColumnType(i) == sqlite3.NULL {
					cols = append(cols, "NULL")
				} else {
					cols = append(cols, stmt.ColumnText(i))
				}
			}
			out = append(out, "("+strings.Join(cols, ", ")+")")
		}
		err = stmt.Err()
		stmt.Close()
		if err != nil {
			return "error: " + err.Error()
		}
	}
	return "[" + strings.Join(out, " ") + "]"
}

type freshStepper struct{ n int }

func (f *freshStepper) run(snap mvccx.Snapshot, sql string) (string, mvccx.Snapshot) {
	f.n++
	name := fmt.Sprintf("fresh%d", f.n)
	mvccx.Create(name, snap)
	conn, err := sqlite3.Open("file:/" + name + "?vfs=mvccx")
	check(err)
	check(conn.Exec(pragmas))
	got := rowsOf(conn, sql)
	after := mvccx.TakeSnapshot(name)
	check(conn.Close())
	mvccx.Delete(name)
	return got, after
}

type reuseStepper struct {
	conn   *sqlite3.Conn
	reload bool
}

func newReuseStepper(name string, reload bool) *reuseStepper {
	mvccx.Create(name, mvccx.NewSnapshot(""))
	conn, err := sqlite3.Open("file:/" + name + "?vfs=mvccx")
	check(err)
	check(conn.Exec(pragmas))
	return &reuseStepper{conn: conn, reload: reload}
}

func (u *reuseStepper) run(snap mvccx.Snapshot, sql string) (string, mvccx.Snapshot) {
	name := "schemacheck-reuse"
	if u.reload {
		name = "schemacheck-reload"
	}
	mvccx.Reset(name, snap)
	_, err := u.conn.FileControl("main", sqlite3.FCNTL_RESET_CACHE)
	check(err)
	if u.reload {
		check(u.conn.Exec("PRAGMA writable_schema=RESET"))
	}
	got := rowsOf(u.conn, sql)
	return got, mvccx.TakeSnapshot(name)
}

func schemaProgram(label string, s stepper) {
	say := func(what, got string) { fmt.Printf("SCHEMACHECK\t%s\t%s\t%s\n", label, what, got) }
	empty := mvccx.NewSnapshot("")

	// 1 and 2: a read and a write that reach another branch's table.
	_, base := s.run(empty, "CREATE TABLE seed(a)")
	_, withY := s.run(base, "CREATE TABLE y(secret); INSERT INTO y VALUES ('y-data')")
	_, withX := s.run(base, "CREATE TABLE x(p, q); INSERT INTO x VALUES (1, 2)")
	got, _ := s.run(withY, "SELECT * FROM x")
	say("1 read: SELECT * FROM x on the branch that has only y", got)
	s.run(withX, "SELECT count(*) FROM x")
	got, after := s.run(withY, "INSERT INTO x VALUES ('written', 'to the wrong table')")
	say("2 write: INSERT INTO x on the branch that has only y", got)
	var ref freshStepper
	ref.n = 1000
	got, _ = ref.run(after, "SELECT * FROM y")
	say("2 a new connection then reads y", got)

	// 3: a write through a schema that lacks the branch's index.
	_, base = s.run(empty, "CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 'one')")
	_, indexed := s.run(base, "CREATE INDEX t_b ON t(b)")
	_, other := s.run(base, "CREATE TABLE u(z)")
	s.run(other, "SELECT count(*) FROM u")
	got, after = s.run(indexed, "INSERT INTO t VALUES (2, 'two')")
	say("3 write: INSERT INTO t on the branch whose index the connection does not know", got)
	got, _ = ref.run(after, "SELECT a FROM t WHERE b = 'two'")
	say("3 a new connection: lookup through the index", got)
	got, _ = ref.run(after, "PRAGMA integrity_check")
	say("3 integrity_check of the result", got)
}

func cmdSchemaCheck() {
	var f freshStepper
	got, _ := f.run(mvccx.NewSnapshot(""), "SELECT sqlite_version()")
	fmt.Printf("SCHEMACHECK\tsqlite_version\t%s\n", got)
	schemaProgram("fresh", &f)
	schemaProgram("reuse", newReuseStepper("schemacheck-reuse", false))
	schemaProgram("reload", newReuseStepper("schemacheck-reload", true))
}
