"""A chain of states, each made from the one before it, with tests on each.

A cell is the whole of it, from the file of the base to the last test: the
states made, and then each test handed the state it is of, a write of 20 rows
that it commits, and what it made let go. What every test reads is held to
what the same statements read on a copy of the file, after the clock.
"""

import random
import shutil
import sqlite3
from contextlib import closing
from dataclasses import dataclass, replace
from functools import cache, partial
from pathlib import Path
from time import perf_counter_ns as now

import forklite

import checker
import held
import memory
import ways
from bases import TEXT, Shape
from rounds import Cell, DoesNotFit

STATES = 8
IN_ORDER = "the tests in the order of the states"
MIXED = "the tests in an order that is mixed"


@dataclass(frozen=True)
class Chain:
    shape: Shape
    rows: int = 100  # that each state adds to the one before
    tests: int = 100  # on each state
    order: str = IN_ORDER

    def __str__(self):
        added = f"{self.rows} rows more in each state"
        return f"{self.shape}, {added}, {self.tests} tests on each, {self.order}"


def grow(on, base, state, rows):
    """Makes a state of the one before, through anything that has `execute`
    and `executemany`: its number in one row, and rows in a table of its own."""
    on.execute("UPDATE t0 SET n = ? WHERE id = 1", (-state,))
    new = [
        (base.rows + i, 1 + i % base.rows, state * i, TEXT[i : i + base.shape.body])
        for i in range(1, rows + 1)
    ]
    on.executemany(f"INSERT INTO t{state} VALUES (?, ?, ?, ?)", new)


def grow_on(conn, base, states, rows):
    """The same in one transaction of a stock connection, for some states."""
    conn.execute("BEGIN")
    for state in states:
        grow(conn, base, state, rows)
    conn.execute("COMMIT")


def run_test(db, job):
    at = db.rows("SELECT n FROM t0 WHERE id = 1")
    db.transaction(job.update, job.change)
    return at, db.rows(job.back, job.ids)


# --- the ways


class ChainWay:
    """Loads the base when it is made. `advance(state)` is called for each
    state in turn, before any test."""

    name = ""
    copies = 0  # of the base, in memory, when all states are there
    files = False

    def __init__(self, base, rows, directory):
        raise NotImplementedError

    def advance(self, state):
        raise NotImplementedError

    def open(self, state):
        raise NotImplementedError

    def close(self, db):
        db.close()

    def end(self):
        pass


class MadeAgain(ChainWay):
    """A copy of the base for each test, and on it all that leads to the state,
    in one transaction. The keys are enforced after it: the rows are right."""

    name = "stock, the state made again for each test"
    copies = 1

    def __init__(self, base, rows, directory):
        self.base, self.rows = base, rows
        self.image = base.path.read_bytes()

    def advance(self, state):
        pass

    def open(self, state):
        conn = ways.connect(":memory:", foreign_keys=False)
        conn.deserialize(self.image)
        grow_on(conn, self.base, range(1, state + 1), self.rows)
        conn.execute("PRAGMA foreign_keys = ON")
        return ways.Stock(conn)

    def end(self):
        self.image = None


class Kept(ChainWay):
    """One stock connection goes from state to state, and `keep` has a copy
    made of each. It is closed when the last is there."""

    def __init__(self, base, rows, directory):
        self.base, self.rows, self.directory = base, rows, Path(directory)
        self.conn, self.kept = self.start(), {}

    def start(self):
        return ways.in_memory(self.base)

    def advance(self, state):
        grow_on(self.conn, self.base, [state], self.rows)
        self.kept[state] = self.keep(state)
        if state == STATES:
            self.conn.close()


class Files(Kept):
    name = "stock, a template file for each state"
    files = True

    def start(self):
        self.number = 0
        path = self.directory / "chain.db"
        shutil.copy2(self.base.path, path)
        return self.connect(path)

    def connect(self, path):
        """Nobody keeps these files, so nothing waits for the disk."""
        conn = ways.connect(path)
        conn.execute("PRAGMA synchronous = OFF")
        conn.execute("PRAGMA journal_mode = MEMORY")
        return conn

    def keep(self, state):
        path = self.directory / f"state-{state}.db"
        shutil.copy2(self.directory / "chain.db", path)
        return path

    def open(self, state):
        self.number += 1
        path = self.directory / f"chain-test-{self.number}.db"
        shutil.copy2(self.kept[state], path)
        return ways.Stock(self.connect(path), path)

    def close(self, db):
        db.close()
        db.address.unlink()

    def end(self):
        self.conn.close()
        for path in [self.directory / "chain.db", *self.kept.values()]:
            path.unlink()
        self.kept.clear()


class Images(Kept):
    name = "stock, an image of each state, deserialize"
    copies = STATES + 1

    def keep(self, state):
        return self.conn.serialize()

    def open(self, state):
        conn = ways.connect(":memory:")
        conn.deserialize(self.kept[state])
        return ways.Stock(conn)

    def end(self):
        self.conn.close()
        self.kept.clear()


class Templates(Kept):
    name = "stock, a connection for each state, backup"
    copies = STATES + 1

    def keep(self, state):
        template = ways.connect(":memory:")
        self.conn.backup(template)
        return template

    def open(self, state):
        conn = ways.connect(":memory:")
        self.kept[state].backup(conn)
        return ways.Stock(conn)

    def end(self):
        self.conn.close()
        for template in self.kept.values():
            template.close()
        self.kept.clear()


class RolledBack(Templates):
    """Each test runs on the connection of its state, in a transaction that is
    rolled back. Its own transaction is a savepoint in it."""

    name = "stock, a connection for each state, commits as savepoints"

    def open(self, state):
        self.kept[state].execute("BEGIN")
        return ways.StockInside(self.kept[state])

    def close(self, db):
        db.conn.execute("ROLLBACK")


class Savepoints(ChainWay):
    """One connection, with a savepoint before each state. It makes a state when
    a test first asks for it. To go back to an earlier one is to roll back the
    later, which are made again when they are next asked for. The transaction of
    a test is a savepoint too."""

    name = "stock, one connection, savepoints for states and commits"
    copies = 1

    def __init__(self, base, rows, directory):
        self.base, self.rows, self.at = base, rows, 0
        self.conn = ways.in_memory(base)
        self.conn.execute("BEGIN")

    def advance(self, state):
        pass

    def open(self, state):
        if state < self.at:
            self.conn.execute(f"ROLLBACK TO before{state + 1}")
            self.conn.execute(f"RELEASE before{state + 1}")
            self.at = state
        while self.at < state:
            self.at += 1
            self.conn.execute(f"SAVEPOINT before{self.at}")
            grow(self.conn, self.base, self.at, self.rows)
        self.conn.execute("SAVEPOINT around")
        return ways.StockInside(self.conn)

    def close(self, db):
        self.conn.execute("ROLLBACK TO around")
        self.conn.execute("RELEASE around")

    def end(self):
        self.conn.close()


class Forks(ChainWay):
    """A snapshot for each state, made from the one before it."""

    name = "forklite, a snapshot for each state, a fork"
    policy = "dml_ddl"  # that of `load`; a fork is under none

    def __init__(self, base, rows, directory):
        self.base, self.rows = base, rows
        self.kept = {0: forklite.load(base.path, policy=self.policy).head}

    def advance(self, state):
        with self.kept[state - 1].begin() as tx:
            grow(tx, self.base, state, self.rows)
        self.kept[state] = tx.snapshot

    def open(self, state):
        return ways.OnFork(self.kept[state].fork())

    def end(self):
        self.kept.clear()  # the base too, as every other way lets go of its own


class Transactions(Forks):
    name = 'forklite, a snapshot for each state, a transaction, "trusted"'
    policy = "trusted"

    def open(self, state):
        return ways.OnTransaction(self.kept[state])


WAYS = [MadeAgain, Files, Images, Templates, RolledBack, Savepoints, Forks, Transactions]
# One connection of savepoints alone pays for the order of the tests. Beside it are
# the ways that make no copy for a test; to those that do the order is nothing.
BY_ORDER = [RolledBack, Savepoints, Forks, Transactions]


# --- what the tests should find


@cache
def plan(chain, base):
    """The state and the job of each test, in the order they run."""
    made = ways.jobs(base, STATES * chain.tests, "chain")
    tests = [(1 + i // chain.tests, job) for i, job in enumerate(made)]
    if chain.order == MIXED:
        random.Random("mixed").shuffle(tests)
    return tests


@cache
def twins(base, rows, tests, directory, look=None):
    """What each test, a state and a job, should read; what `look` sees of each
    state, and of what each test leaves; and the bytes of each state. By Python's
    sqlite3 on a copy of the file."""
    path = Path(directory) / "twins.db"
    shutil.copyfile(base.path, path)
    answers, seen, left, sizes = {}, {}, {}, {}
    with closing(sqlite3.connect(path, isolation_level=None)) as conn:
        conn.execute("PRAGMA synchronous = OFF")

        def ask(sql, params=()):
            return conn.execute(sql, params).fetchall()

        for state in range(1, STATES + 1):
            grow_on(conn, base, [state], rows)
            seen[state] = look(ask) if look else None
            sizes[state] = path.stat().st_size
            for at, job in tests:
                if at == state:
                    conn.execute("BEGIN")
                    conn.execute(job.update, job.change)
                    answers[at, job] = [(-state,)], ask(job.back, job.ids)
                    left[at, job] = look(ask) if look else None
                    conn.execute("ROLLBACK")
    path.unlink()
    return answers, seen, left, sizes


def check(way_class, base, directory, rows=5, tests=3):
    """What is wrong with a way, as sentences: each test has to find its state,
    to read what its twin reads, and to leave committed what its twin leaves, by
    dumps and in both orders; and each state has to refuse a row with no parent."""
    wrong = []
    for order in (IN_ORDER, MIXED):
        asked = plan(Chain(base.shape, rows, tests, order), base)
        answers, seen, left, _ = twins(base, rows, tuple(asked), directory, checker.dump)
        way = way_class(base, rows, directory)
        try:
            for state in range(1, STATES + 1):
                way.advance(state)
            for number, (state, job) in enumerate(asked, start=1):
                say = f"{way.name}: test {number}, at state {state}, {order}"
                db = way.open(state)
                found = checker.dump(db.rows)
                if found != seen[state]:
                    differing = checker.differing(found, seen[state])
                    wrong.append(f"{say}, did not find its state: {differing}")
                if run_test(db, job) != answers[state, job]:
                    wrong.append(f"{say}, read other rows than its twin")
                db.drop_open()
                found = checker.dump(db.rows)
                if found != left[state, job]:
                    differing = checker.differing(found, left[state, job])
                    wrong.append(f"{say}, left other rows than its twin: {differing}")
                way.close(db)
            for state in range(1, STATES + 1):
                db = way.open(state)
                if not checker.refuses_an_orphan(db):
                    wrong.append(f"{way.name}: state {state}, foreign keys are not enforced")
                way.close(db)
        finally:
            way.end()
    return wrong


# --- the cells


FIGURES = ("all of it", "before the first test", "each test")


def room_for(way_class, base, directory):
    """Raises where the copies might not fit. SQLite can double the buffer of
    one that gains a page, so each is counted as two."""
    need, free = 2 * way_class.copies * base.bytes, memory.free() - held.KEPT_FREE
    where = "of memory"
    if way_class.files:
        need = (STATES + 2) * base.bytes
        free, where = shutil.disk_usage(directory).free - held.KEPT_FREE, "on the disk"
    if need > free:
        raise DoesNotFit(
            f"it can take {need / 2**30:.1f} GiB {where}, and {max(free, 0) / 2**30:.1f} are free"
        )


def copies_of_files(tests):
    """How many `Files` makes: the one it goes on in, each state, each test."""
    return 1 + STATES * (1 + tests)


@cache
def at_the_end(base, rows, directory):
    """What a glance should see in each state when its tests are over."""
    return twins(base, rows, (), directory, partial(checker.glance, base=base))[1]


def time_cell(chain, base, way_class, directory, counts):
    group, name, figures = str(chain), way_class.name, FIGURES
    unit, copied = "ns", 0
    if way_class.files:
        # 800 copies in each sample would be a hundred GB and more in a run. So it
        # has fewer tests than the others, with no total given, and is tried once and
        # sampled once a round, as a cell with a tuple is.
        counts = ((1, 300),)
        chain = replace(chain, tests=min(chain.tests, 1 if base.shape.mb >= 100 else 3))
        name, figures = f"{name}, {chain.tests} on each", FIGURES[1:]
        unit = ("time",) * len(figures)
        copied = (copies_of_files(chain.tests) + STATES) * base.bytes  # and the glances

    def open_():
        room_for(way_class, base, directory)
        asked = plan(chain, base)
        answers, *_ = twins(base, chain.rows, tuple(asked), directory)
        left = at_the_end(base, chain.rows, directory)

        def sample(i):
            start = now()
            way = way_class(base, chain.rows, directory)
            for state in range(1, STATES + 1):
                way.advance(state)
            ready = now()
            found = []
            for state, job in asked:
                db = way.open(state)
                found.append(run_test(db, job))
                way.close(db)
            del db
            paused = now()
            if found != [answers[test] for test in asked]:
                raise SystemExit("a test reads other rows than its twin")
            # A state that was left changed is not seen by a test that reads other rows.
            for state in range(STATES, 0, -1):
                db = way.open(state)
                if checker.glance(db.rows, base) != left[state]:
                    raise SystemExit("a state has other rows after its tests than before")
                way.close(db)
            del db
            looked = now() - paused
            way.end()
            over = now() - looked
            took = over - start, ready - start, (paused - ready) // len(asked)
            return took[-len(figures) :]

        return sample, lambda: None

    return Cell(
        group, name, open_, counts, figures, unit, copies=lambda samples: samples * copied
    )


def time_cells(bases, directory, small):
    """One middle chain, and the size, the rows of a state and the order of the
    tests moved from it, one at a time."""
    if small:
        middle, counts = Chain(Shape(1), tests=5), ((1, 60),)
        others = [replace(middle, rows=20)]
    else:
        middle, counts = Chain(Shape(10)), ((3, 6), (1, 90))
        others = [
            replace(middle, shape=Shape(1)),
            # A copy of 100 MB for each of 800 tests would be a third of the run.
            replace(middle, shape=Shape(100), tests=20),
            replace(middle, rows=1000),
        ]
    mixed = replace(middle, order=MIXED)
    asked = [(chain, way) for chain in [middle, *others] for way in WAYS]
    asked += [(mixed, way) for way in BY_ORDER]
    return [time_cell(chain, bases(chain.shape), way, directory, counts) for chain, way in asked]


# In a process of its own each state is what `memory.four_points` calls the
# state of a test, and the tests on it are the test. All eight are held at the
# end. These are called there, so by name and not as a lambda.


def next_state(made, way):
    made.append(len(made) + 1)
    way.advance(made[-1])
    return way, made[-1]


def let_go(state):
    way, number = state
    if number == STATES:
        way.end()


def tests_on(asked, state, number):
    way, at = state
    for of, job in asked:
        if of == at:
            db = way.open(at)
            run_test(db, job)
            way.close(db)


def memory_cell(chain, base, way_class, directory):
    """What savepoints on one connection hold grows with the tests that ran, so all
    have as many. The files have one on each state, to spare the disk."""
    group, name = str(chain), way_class.name
    if way_class.files:
        chain = replace(chain, tests=1)
        name = f"{name}, 1 on each"
    ours = way_class.name.startswith("forklite")

    def sample(i):
        room_for(way_class, base, directory)
        found = memory.in_fresh_process(
            memory.four_points,
            partial(way_class, base, chain.rows, directory),
            (partial(next_state, []), let_go),
            partial(tests_on, plan(chain, base)),
            STATES,
            STATES,
        )
        points = found["points"]
        figures = [points[point][held.HELD] for point in held.POINTS[:3]]
        figures.append(found["peak of the tests"][held.PEAK])
        if ours:
            figures += [points[point]["allocated"] for point in held.POINTS[1:3]]
        if way_class.files:
            sizes = twins(base, chain.rows, (), directory)[-1]
            figures.append(sum(sizes.values()))
        return tuple(figures)

    figures = [
        f"{held.HELD}, after the imports",
        f"{held.HELD}, with the base",
        f"{held.HELD}, with the states, after their tests",
        f"{held.PEAK}, peak from the base to there",
    ]
    if ours:
        figures += [f"allocated by forklite, with the {what}" for what in ("base", "states")]
    if way_class.files:
        figures.append("on the disk, the files of the states")
    copied = copies_of_files(chain.tests) * base.bytes if way_class.files else 0
    not_run = ""
    if way_class.files and base.shape.mb >= 100:
        not_run = "not run, to spare the disk: see 10 MB, as no state is in memory"
    return Cell(
        group,
        name,
        lambda: (sample, lambda: None),
        ((1, 300),),
        tuple(figures),
        unit="MiB",
        not_run=not_run,
        copies=lambda samples: samples * copied,
    )


def memory_cells(bases, directory, small):
    sizes = [1] if small else [10, 100]
    chains = [Chain(Shape(mb), tests=20) for mb in sizes]
    if not small:
        chains.append(Chain(Shape(10), rows=1000, tests=20))
    return [
        memory_cell(chain, bases(chain.shape), way, directory) for chain in chains for way in WAYS
    ]


def memory_notes(bases, small):
    return [
        f"{STATES} states; a test reads which state it is at, writes 20 rows, commits, "
        "and reads them back"
    ]


def notes(bases, small):
    return memory_notes(bases, small) + [
        "to let go of the base and the states at the end is in no figure of each test; it is "
        "in all of it, which the template files do not have",
        "that is most for a connection for each state, a sixth of all of it at 100 MB where "
        "commits are savepoints; for the template files it would be up to a fifth more on "
        "each of their few tests there",
        "when the tests are over each state is looked at, with the clock stopped: that rolls "
        "back the savepoints of the one connection, which would be about 5% more of all of it "
        "at 10 MB, in the order of the states",
    ]
