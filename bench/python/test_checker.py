"""The checker, given ways that are wrong. Each is caught, by its fault.

python -m pytest bench/python/test_checker.py
"""

import platform
import shutil
import sqlite3
from pathlib import Path

import pytest

import bases
import checker
import loop
import machine
import processes
import rounds
import run
import ways


@pytest.fixture(scope="module")
def base(tmp_path_factory):
    return bases.make(bases.Shape(1, tables=5), tmp_path_factory.mktemp("bases"))


def wrong(way, base, tmp_path):
    return checker.check([way], base, tmp_path, seed=1)[1]


class Leaks(ways.Rollback):
    """What a test wrote is there for the next one."""

    name = "leaks"

    def close(self, db):
        db.conn.execute("COMMIT")


class LeaksOneRow(ways.AFork):
    """The base moves on by one row at each test."""

    name = "leaks one row"

    def close(self, db):
        db.close()
        self.base = self.base.execute("UPDATE t4 SET n = n + 1 WHERE id = 7")


class CommitsNothing(ways.Deserialize):
    name = "commits nothing"

    class Handle(ways.Stock):
        def transaction(self, sql, params):
            if not self.conn.in_transaction:
                self.conn.execute("BEGIN")
            self.conn.execute(sql, params)

    def open(self):
        return self.Handle(super().open().conn)


class ForgetsToRelease(ways.Savepoint):
    """The savepoint that is the transaction of the test stays open."""

    name = "forgets to release"

    class handle(ways.StockInside):
        def transaction(self, sql, params):
            self.conn.execute("SAVEPOINT test")
            self.conn.execute(sql, params)


class ForksTheFork(ways.AFork):
    """What it gives as a second connection is another database."""

    name = "forks the fork"
    cannot = {}

    class Handle(ways.OnFork):
        def second(self):
            return ways.OnFork(self.fork.fork())

    def open(self):
        return self.Handle(self.base.fork())


class DropsARow(ways.Backup):
    """The copy lacks one row, of a table no test is told of."""

    name = "drops a row"

    def open(self):
        db = super().open()
        db.conn.execute("DELETE FROM t4 WHERE id = (SELECT max(id) FROM t4)")
        return db


class LosesAWrite(ways.AFork):
    """One of the rows a test commits does not arrive."""

    name = "loses a write"

    class Handle(ways.OnFork):
        def transaction(self, sql, params):
            by, parent, first, *others = params
            super().transaction(sql, (by, parent, others[0], *others))

    def open(self):
        return self.Handle(self.base.fork())


class NoForeignKeys(ways.Deserialize):
    name = "no foreign keys"

    def open(self):
        db = super().open()
        db.conn.execute("PRAGMA foreign_keys = OFF")
        return db


def test_the_ways_that_are_timed_are_held(base, tmp_path):
    for way in ways.CHECKED:
        assert wrong(way, base, tmp_path) == []


@pytest.mark.parametrize(
    "way, fault, tests",
    [
        (Leaks, "did not find the base", {"write", "schema"}),
        (LeaksOneRow, "did not find the base", set(ways.TESTS) - {"second"}),
        (CommitsNothing, "left other rows than its twin", {"commit", "twice"}),
        (ForgetsToRelease, "left other rows than its twin", {"commit", "twice"}),
        (ForksTheFork, "read other rows than its twin", {"second"}),
        (DropsARow, "did not find the base", set(ways.TESTS)),
        (LosesAWrite, "left other rows than its twin", {"commit", "twice"}),
        (NoForeignKeys, "foreign keys are not enforced", set(ways.TESTS) - {"second"}),
    ],
)
def test_a_planted_fault_is_caught(way, fault, tests, base, tmp_path):
    found = [w for w in wrong(way, base, tmp_path) if fault in w]
    caught = {name for name in ways.TESTS if any(f": {name}, " in w for w in found)}
    assert caught == tests


def test_the_glance_after_a_timed_cell_sees_a_leak_and_a_lost_row(base):
    conn = sqlite3.connect(base.path, isolation_level=None)

    def look():
        return checker.glance(lambda sql: conn.execute(sql).fetchall(), base)

    before = look()
    faults = [
        "UPDATE t4 SET n = n + 1 WHERE id = 7",
        "DELETE FROM t4 WHERE id = 7",
        "ALTER TABLE t0 ADD COLUMN extra INTEGER",
    ]
    for fault in faults:
        conn.execute("BEGIN")
        conn.execute(fault)
        assert look() != before
        conn.execute("ROLLBACK")
    assert look() == before
    conn.close()


def test_a_base_is_the_same_bytes_when_it_is_made_again(base, tmp_path):
    again = bases.make(base.shape, tmp_path)
    assert (again.sha256, again.rows) == (base.sha256, base.rows)


class FailsAtHome(ways.Deserialize):
    """It opens a file that is not there, under the home of the user."""

    name = "fails at home"

    def open(self):
        return open(Path.home() / "no such directory" / "gone.db")


@pytest.fixture
def another_machine(monkeypatch):
    """No test names the processor or the build of the machine it runs on."""
    monkeypatch.setattr(processes, "processor", lambda: "Acme(R) Family 1 1234X 6-Core Processor")
    monkeypatch.setattr(platform, "version", lambda: "10.0.98765")


def test_the_model_and_the_build_are_taken_out_however_they_are_written(another_machine):
    for text in ["Family 1 1234X", "F1 1234", "family1-1234xt", "Family 1 PRO 1234X3D", "my1234x"]:
        left = processes.public(text).lower()
        assert "1234" not in left and "family 1" not in left and "(processor)" in left
    for text in ["10.0.98765", "build 98765.4321", "10.0.98765.4321", "build98765"]:
        assert "98765" not in processes.public(text) and "4321" not in processes.public(text)
    for text in ["1 of 6 took 1.5 s", "12340 rows", "disk I/O error"]:
        assert processes.public(text) == text


def test_a_record_names_no_place_and_no_one(another_machine, base, tmp_path):
    said = machine.head("disk I/O by a backup")
    assert said[-1] == "also running: disk I/O by a backup"
    cell = loop.cell(base, FailsAtHome, "read", tmp_path, loop.A_FEW)
    with pytest.raises(FileNotFoundError):
        rounds.run([cell], 1, 1, 0, said.append)
    assert "FileNotFoundError" in said[-1] and "gone.db" in said[-1]
    text = "\n".join(said).lower()
    for private in [Path.home().name, platform.node(), "1234", "98765", "4321"]:
        assert private.lower() not in text
    assert not any(mark in text for mark in ["\\", ":/", "/users", "/home"])


def test_a_note_that_would_be_changed_is_refused_and_not_told_why(another_machine, tmp_path):
    private = [Path.home().name, platform.node(), "F1 1234X", "98765.4321", str(tmp_path / "x.db")]
    texts = set()
    for word in private:
        with pytest.raises(SystemExit) as refused:
            machine.head(f"a backup, {word}, and no more")
        texts.add(str(refused.value))
        assert word.lower() not in str(refused.value).lower()
    assert len(texts) == 1  # the same for each, so it says nothing of which


def test_a_note_that_is_refused_leaves_no_directory(monkeypatch, tmp_path):
    monkeypatch.setattr(run, "WORK", tmp_path)
    monkeypatch.setattr("sys.argv", ["run.py", "--trial", "--note", "a backup to C:/x"])
    with pytest.raises(SystemExit, match="something in it"):
        run.main()
    assert list(tmp_path.iterdir()) == []


def test_the_bytes_of_the_copies_are_those_that_were_written(monkeypatch, base, tmp_path):
    written, copy = [], shutil.copy2

    def copy2(source, target):
        written.append(Path(source).stat().st_size)
        return copy(source, target)

    monkeypatch.setattr(shutil, "copy2", copy2)
    cells = [
        loop.cell(base, way, "read", tmp_path, loop.A_FEW)
        for way in [ways.CopyOfFile, ways.Deserialize]
    ]
    said = []
    rounds.run(cells, 2, 1, 0, said.append)
    assert rounds.COPIES[-1] == sum(written) > 0
    [told] = [line for line in said if "the copies of a file write" in line]
    assert "GB to the disk in the rounds" in told


def test_an_estimate_says_how_much_the_copies_write(monkeypatch, capsys, tmp_path):
    class Part:
        def cells(store, work, small):
            sample = (lambda i: (1,)), lambda: None
            of_a_gb = rounds.Cell("g", "n", lambda: sample, copies=lambda samples: samples * 10**9)
            of_a_gb.counts = ((10, 60),)
            return [of_a_gb]

        def notes(store, small):
            return []

    monkeypatch.setattr(run, "WORK", tmp_path)
    monkeypatch.setattr(run, "PARTS", {"part": Part})
    monkeypatch.setattr(run, "check", lambda work, seed, say: None)
    monkeypatch.setattr(rounds, "COPIES", [])
    monkeypatch.setattr("sys.argv", ["run.py", "--estimate"])
    run.main()
    said = capsys.readouterr().out
    assert "write about 30.0 GB to the disk in the rounds, and 4.0 in the tries" in said
    assert "and about 34 GB of copies written to the disk" in said


def test_the_first_failure_is_the_one_that_is_told():
    def sample(i):
        raise ValueError("the first")

    def end():
        raise SystemExit("the second")

    said = []
    with pytest.raises(ValueError):
        rounds.run([rounds.Cell("group", "name", lambda: (sample, end))], 1, 1, 0, said.append)
    assert said[-1] == "# FAILED: group: name: ValueError the first"
