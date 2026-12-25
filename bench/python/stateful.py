"""A state machine of Hypothesis on a database: examples and steps a second.

Each example starts at the base, by one of the ways a test gets its state, and
holds the database to a model after every step. The seed is one, the only phase
is the one that generates, and no example is remembered, so every way runs the
same examples. That is not taken for granted: each run keeps what was drawn, and
is held to the examples of the machine that has no database under it.
"""

import hashlib
import sqlite3
from contextlib import closing
from functools import cache
from time import perf_counter_ns as now

from hypothesis import HealthCheck, Phase, Verbosity, seed, settings
from hypothesis import strategies as st
from hypothesis.configuration import set_hypothesis_home_dir
from hypothesis.errors import Flaky
from hypothesis.stateful import RuleBasedStateMachine, invariant, rule, run_state_machine_as_test

import checker
import ways
from bases import Shape
from rounds import Cell

SEED = 1
OLD = 8  # the rows of the base the rules touch
ids = st.integers(1, OLD + 4)  # and some that an example adds
amounts = st.integers(-1000, 1000)


class Sql:
    """The statements, on the last table: no row of another refers to it."""

    def __init__(self, base):
        table, self.new = f"t{base.shape.tables - 1}", base.rows - OLD
        self.change = f"UPDATE {table} SET n = n + ? WHERE id = ?"
        self.remove = f"DELETE FROM {table} WHERE id = ?"
        self.add = f"INSERT INTO {table} VALUES (?, 1, ?, 'new')"
        self.look = (
            f"SELECT id, n FROM {table} WHERE id <= {OLD} "
            f"UNION ALL SELECT id, n FROM {table} WHERE id > {base.rows}"
        )
        with closing(sqlite3.connect(base.path)) as conn:
            self.start = dict(conn.execute(self.look))

    def row(self, id):
        """The row of the base, or one after its last."""
        return id if id <= OLD else self.new + id


class NoDatabase(ways.Way):
    """A dict that does what the statements do: the cost of the machine."""

    name = "no database, the machine alone"

    def __init__(self, base, test, directory):
        self.sql = Sql(base)

    def open(self):
        return InADict(self.sql)


class InADict:
    def __init__(self, sql):
        self.sql, self.found = sql, dict(sql.start)

    def rows(self, sql, params=()):
        return list(self.found.items())

    def transaction(self, sql, params):
        if sql == self.sql.change:
            by, row = params
            if row in self.found:
                self.found[row] += by
        elif sql == self.sql.remove:
            self.found.pop(params[0], None)
        else:
            self.found[params[0]] = params[1]

    def close(self):
        pass


def machine(way, sql, traces):
    """The machine on a way. It adds what each example draws to `traces`."""

    class Rows(RuleBasedStateMachine):
        def __init__(self):
            super().__init__()
            self.drawn = []
            traces.append(self.drawn)
            self.model = dict(sql.start)
            self.db = way.open()

        @rule(id=ids, by=amounts)
        def change(self, id, by):
            self.drawn.append(("change", id, by))
            row = sql.row(id)
            self.db.transaction(sql.change, (by, row))
            if row in self.model:
                self.model[row] += by

        @rule(id=ids)
        def remove(self, id):
            self.drawn.append(("remove", id))
            self.db.transaction(sql.remove, (sql.row(id),))
            self.model.pop(sql.row(id), None)

        @rule(id=ids, n=amounts)
        def add(self, id, n):
            self.drawn.append(("add", id, n))
            row = sql.row(id)
            if row not in self.model:
                self.db.transaction(sql.add, (row, n))
                self.model[row] = n

        @invariant()
        def the_rows_are_those_of_the_model(self):
            assert dict(self.db.rows(sql.look)) == self.model

        def teardown(self):
            way.close(self.db)
            del self.db

    return seed(SEED)(Rows)


def run(way, sql, examples, steps, directory):
    """Runs the machine, and returns what each example drew."""
    set_hypothesis_home_dir(directory)  # and not where the command was given
    traces = []
    run_state_machine_as_test(
        machine(way, sql, traces),
        settings=settings(
            max_examples=examples,
            stateful_step_count=steps,
            phases=[Phase.generate],
            database=None,
            deadline=None,
            # They go by time, and would end the run of a slow way alone.
            suppress_health_check=list(HealthCheck),
            verbosity=Verbosity.quiet,
        ),
    )
    return traces


def told(traces):
    """The examples, the steps, and a digest of all that was drawn."""
    digest = hashlib.sha256(repr(traces).encode()).hexdigest()[:16]
    return len(traces), sum(map(len, traces)), digest


@cache
def alone(base, examples, steps, directory):
    """What the machine draws with no database under it."""
    way = NoDatabase(base, "commit", directory)
    return told(run(way, way.sql, examples, steps, directory))


# `ways.Rollback` cannot: the machine commits. To write the rows again for each
# example is not run, to keep the run short: `loop.py` has it for one test.
WAYS = [NoDatabase] + [w for w in ways.WAYS if w not in (ways.Rollback, ways.WrittenAgain)]


def cell(base, way_class, examples, steps, directory):
    not_run, copied = "", 0
    if way_class is ways.CopyOfFile:
        copied = base.bytes
        if base.shape.mb >= 100 or steps > 20:
            not_run = "not run, to spare the disk: see 10 MB and 20 steps"

    def open_():
        expected = alone(base, examples, steps, directory)
        way, sql = way_class(base, "commit", directory), Sql(base)

        def end():
            """What the last example left is not in what the next would find."""
            try:
                if way_class is not NoDatabase:
                    db = way.open()
                    if checker.glance(db.rows, base) != checker.glance_at(base):
                        raise SystemExit("an example leaves other rows than the file has")
                    way.close(db)
            finally:
                way.end()

        def sample(i):
            start = now()
            traces = run(way, sql, examples, steps, directory)
            seconds = (now() - start) / 1e9
            if told(traces) != expected:
                raise SystemExit("this way did not run the same examples")
            return len(traces) / seconds, expected[1] / seconds

        return sample, end

    return Cell(
        f"{base.shape}, {examples} examples of {steps} steps at the most",
        way_class.name,
        open_,
        ((1, 60),),
        ("examples", "steps"),
        unit="/s",
        not_run=not_run,
        copies=lambda samples: (samples * examples + 1) * copied,  # the look at the end
    )


def plans(small):
    """One middle cell, and the size and the length of an example moved from it."""
    if small:
        return [(Shape(1), 20, 10)]
    return [(Shape(10), 100, 20), (Shape(100), 100, 20), (Shape(10), 100, 100)]


def cells(bases, directory, small):
    return [
        cell(bases(shape), way, examples, steps, directory)
        for shape, examples, steps in plans(small)
        for way in WAYS
    ]


class Looked:
    """A way whose every example is held to two things, by a dump: it finds the
    base, and it leaves committed what its transactions leave on a stock copy."""

    def __init__(self, way, base):
        self.way, self.wrong = way, []
        self.twin = ways.in_memory(base)
        self.start = self.of_the_twin()

    def of_the_twin(self):
        return checker.dump(lambda sql: self.twin.execute(sql).fetchall())

    def hold(self, db, expected, what):
        found = checker.dump(db.rows)
        if found != expected:
            differing = checker.differing(found, expected)
            self.wrong.append(f"{self.way.name}: an example {what}: {differing}")

    def open(self):
        db = self.way.open()
        self.hold(db, self.start, "did not find the base")
        return Noted(db)

    def close(self, noted):
        self.twin.execute("BEGIN")
        for sql, params in noted.done:
            self.twin.execute(sql, params)
        left = self.of_the_twin()
        self.twin.execute("ROLLBACK")
        noted.db.drop_open()
        self.hold(noted.db, left, "left other rows than its twin")
        self.way.close(noted.db)


class Noted:
    def __init__(self, db):
        self.db, self.done, self.rows = db, [], db.rows

    def transaction(self, sql, params):
        self.done.append((sql, params))
        self.db.transaction(sql, params)


def check(way_class, base, directory, examples=20, steps=20):
    """What is wrong with a way, as sentences."""
    way = way_class(base, "commit", directory)
    looked = way if way_class is NoDatabase else Looked(way, base)
    wrong = []
    try:
        found = told(run(looked, Sql(base), examples, steps, directory))
        if found != alone(base, examples, steps, directory):
            wrong.append(f"{way.name}: it did not run the examples of the machine alone")
        if looked is not way:
            db = way.open()
            if not checker.refuses_an_orphan(db):
                wrong.append(f"{way.name}: foreign keys are not enforced")
            way.close(db)
    except (AssertionError, Flaky):  # flaky, as it runs an example that fails again
        wrong.append(f"{way.name}: an example did not find the rows of the model")
    finally:
        way.end()
        if looked is not way:
            looked.twin.close()
            # Each example says it again: the first of each fault is enough.
            first = {w.split(":")[1]: w for w in reversed(looked.wrong)}
            wrong += first.values()
    return wrong


def notes(bases, small):
    for shape, examples, steps in plans(small):
        base = bases(shape)
        count, taken, digest = alone(base, examples, steps, base.path.parent)
        yield (
            f"{shape}, {steps} steps at the most: {count} examples, {taken} steps, "
            f"digest {digest}; a way that draws others ends the run"
        )
