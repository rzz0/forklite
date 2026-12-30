"""Many states of one database: groups of rollouts, and the shapes of BranchBench.

Four pieces of work, each run whole and on one thread:

    group       16 tasks of 16 rollouts of 8 steps, and a reward asked of each end state
    scored      16 tasks of 16 rollouts of 30 steps with larger writes, and a diff of
                each end state with the start of its task; a second time with a change
                of the schema in one step of ten
    search      1,000 steps of a tree, each on a child of a state chosen at random
    simulation  1,000 children of one state with 50 changes each, one aggregate of each

The last three are shapes of BranchBench and not BranchBench: its harness was not
run, and neither the database nor the statements are its own. The counts of `scored`
are from S1 of the second paper (arXiv 2612.09305, table 3 and appendix B) and those of
the other two from MCTS and the simulation of the first (arXiv 2604.17180, table 3).
What is known to differ is in `notes`, and is written with the record.

Everything a way reads is held to a model that has no database, on every sample that
is timed.
"""

import random
import sqlite3
from dataclasses import dataclass
from functools import cache
from time import perf_counter_ns as now
from typing import Callable, NamedTuple

import forklite

import held
import memory
import ways
from bases import Shape
from rounds import Cell, DoesNotFit
from states import KEPT_FREE, ROOM

TASKS, ROLLOUTS = 16, 16
WRITTEN = 100  # rows, by one write of `scored`
SEARCH, FAN_OUT, DEEPEST, PRUNED = 1000, 10, 25, 0.1
CHILDREN, CHANGES = 1000, 50


# --- what is done to a state


class Statement(NamedTuple):
    """One statement, and what the model has to know of it."""

    sql: str
    params: tuple = ()
    table: int = 0
    rows: tuple | range = ()  # none: it is about the audit table, which nothing reads
    by: int = 0  # 0: it reads
    makes: str = ""  # the table or the index it adds
    column: str = ""  # that it adds to the audit table

    @property
    def reads(self):
        return bool(self.rows) and not self.by


class Ask(NamedTuple):
    """What an end state is asked: a sum over some rows, or over a whole table."""

    sql: str
    params: tuple
    table: int
    rows: tuple  # none: all of them


def read(table, row):
    return Statement(f"SELECT n FROM t{table} WHERE id = ?", (row,), table, (row,))


def write(table, row, by):
    return Statement(f"UPDATE t{table} SET n = n + ? WHERE id = ?", (by, row), table, (row,), by)


def write_many(table, first, by):
    """A write as those of S1: 100 rows that lie together."""
    rows = range(first, first + WRITTEN)
    sql = f"UPDATE t{table} SET n = n + ? WHERE id BETWEEN ? AND ?"
    return Statement(sql, (by, rows[0], rows[-1]), table, rows, by)


AUDIT = Statement(
    "CREATE TABLE audit(id INTEGER PRIMARY KEY, step INTEGER, first INTEGER)", makes="audit"
)


def audited(step, first):
    return Statement("INSERT INTO audit(step, first) VALUES (?, ?)", (step, first))


def changes_the_schema(step, chance):
    if chance.random() < 0.5:
        column = f"extra{step}"
        return Statement(f"ALTER TABLE audit ADD COLUMN {column} INTEGER", column=column)
    return Statement(f"CREATE INDEX audit{step} ON audit(step)", makes=f"audit{step}")


class Task(NamedTuple):
    error: list  # the step that makes the start of the task
    rollouts: list  # of steps, each a list of statements
    reward: Ask


class Node(NamedTuple):
    parent: int  # the place of the state it is a child of, 0 for the root
    step: list
    pruned: bool


# --- the plans, made before the clock starts


def task_of(base, number, chance, steps_of):
    """A task on a table of its own, whose rollouts `steps_of(table, rows)` makes. Its
    error and its reward are on 32 rows of that table."""
    table = number % base.shape.tables
    rows = tuple(sorted(chance.sample(range(1, base.rows + 1), 32)))
    marks = ", ".join("?" * len(rows))
    reward = Ask(f"SELECT sum(n) FROM t{table} WHERE id IN ({marks})", rows, table, rows)
    rollouts = [steps_of(table, rows) for _ in range(ROLLOUTS)]
    return Task([write(table, rows[0], 1)], rollouts, reward)


@cache
def short_tasks(base):
    """8 steps, each one transaction of 4 reads and 4 writes of one row."""
    chance = random.Random("short tasks")

    def steps_of(table, rows):
        return [
            [read(table, chance.choice(rows)) for _ in range(4)]
            + [write(table, chance.choice(rows), chance.randint(1, 1000)) for _ in range(4)]
            for _ in range(8)
        ]

    return [task_of(base, number, chance, steps_of) for number in range(TASKS)]


@cache
def long_tasks(base, schema):
    """30 steps, each one transaction of 4 reads of one row and 4 writes of 100, with a
    row in an audit table for each write. The first step makes that table. With `schema`
    one later step in ten adds a column or an index to it, and all else is the same."""
    chance, of_schema = random.Random("long tasks"), random.Random("changes of the schema")

    def steps_of(table, rows):
        steps = []
        for at in range(30):
            step = [] if at else [AUDIT]
            step += [read(table, chance.choice(rows)) for _ in range(4)]
            for _ in range(4):
                first = chance.randint(1, base.rows - WRITTEN + 1)
                step += [write_many(table, first, chance.randint(1, 1000)), audited(at, first)]
            if schema and at and of_schema.random() < 0.1:
                step.append(changes_the_schema(at, of_schema))
            steps.append(step)
        return steps

    return [task_of(base, number, chance, steps_of) for number in range(TASKS)]


@cache
def tree(base):
    """The steps of the search, and how deep it went. Each is on a child of a
    state that has fewer than FAN_OUT children and is above DEEPEST, and is one
    write and one read. One child in ten is dropped at once."""
    chance = random.Random("tree of a search")
    table = 0
    rows = sorted(chance.sample(range(1, base.rows + 1), 32))
    nodes, depths, children, open_ = [], [0], [0], [0]
    for _ in range(SEARCH):
        parent = chance.choice(open_)
        step = [
            write(table, chance.choice(rows), chance.randint(1, 1000)),
            read(table, chance.choice(rows)),
        ]
        pruned = chance.random() < PRUNED
        nodes.append(Node(parent, step, pruned))
        if pruned:
            continue
        children[parent] += 1
        if children[parent] == FAN_OUT:
            open_.remove(parent)
        depths.append(depths[parent] + 1)
        children.append(0)
        if depths[-1] < DEEPEST:
            open_.append(len(depths) - 1)
    return nodes, max(depths)


@cache
def children(base):
    """The changes of each child, in one transaction, and the aggregate."""
    chance = random.Random("children")
    made = [
        [write(0, chance.randint(1, base.rows), chance.randint(1, 1000)) for _ in range(CHANGES)]
        for _ in range(CHILDREN)
    ]
    return made, Ask("SELECT sum(n) FROM t0", (), 0, ())


# --- the ways
#
# `root` is the first state. `open(state)` gives a line that starts from it, which
# has `step(statements)`, the sum of what they read; `ask(ask)`; and `leave()`, which
# ends the line and returns its state. `alive` is whether that state can be asked, by
# `ask(state, ask)`, or built on, once there is another line.


class Pooled:
    name = "forklite, a pooled transaction for each step"
    alive, copies = True, False

    class Line:
        def __init__(self, state):
            self.state = state

        def step(self, statements):
            seen = 0
            with self.state.begin() as tx:
                for one in statements:
                    if one.reads:
                        seen += tx.query(one.sql, one.params)[0][0]
                    else:
                        tx.execute(one.sql, one.params)
            self.state = tx.snapshot
            return seen

        def leave(self):
            return self.state

    def __init__(self, base):
        self.root = forklite.load(base.path).head

    def open(self, state):
        return self.Line(state)

    def ask(self, state, ask):
        return state.query(ask.sql, ask.params)[0][0]

    def drop(self, state):
        pass

    def end(self):
        self.root = None


class Forked(Pooled):
    name = "forklite, a fork for each line of steps"

    class Line:
        def __init__(self, state):
            self.fork = state.fork()

        def step(self, statements):
            seen = 0
            self.fork.execute("BEGIN")
            for one in statements:
                if one.reads:
                    seen += self.fork.query(one.sql, one.params)[0][0]
                else:
                    self.fork.execute(one.sql, one.params)
            self.fork.execute("COMMIT")
            return seen

        def leave(self):
            state = self.fork.snapshot()
            self.fork.close()
            return state


class OnConnection:
    """A line on a connection of Python's sqlite3."""

    def __init__(self, conn):
        self.conn = conn

    def step(self, statements):
        self.conn.execute("BEGIN")
        seen = run_on(self.conn, statements)
        self.conn.execute("COMMIT")
        return seen

    def ask(self, ask):
        return self.conn.execute(ask.sql, ask.params).fetchone()[0]

    def leave(self):
        return self.conn


def run_on(conn, statements):
    seen = 0
    for one in statements:
        cursor = conn.execute(one.sql, one.params)
        if one.reads:
            seen += cursor.fetchone()[0]
    return seen


class Copies:
    """A copy of the state for each line, by the backup API. Every one is kept."""

    name = "stock, a backup() copy for each line of steps, kept"
    alive, copies = True, True

    def __init__(self, base):
        self.root = ways.in_memory(base)

    def open(self, state):
        conn = ways.connect(":memory:")
        state.backup(conn)
        return OnConnection(conn)

    def ask(self, state, ask):
        return OnConnection(state).ask(ask)

    def drop(self, state):
        state.close()

    def end(self):
        self.root.close()


class CopiesLetGo(Copies):
    """The end state is asked at once and let go, so that it can be run where
    the copies would not fit. The start of a task stays."""

    name = "stock, a backup() copy for each line of steps, asked and let go"
    alive, copies = False, False


class Decisions:
    """One connection. What is kept of a state is the steps that lead to it: to
    go to another is to roll back to what the two share and to write the rest
    again."""

    name = "stock, savepoints on one connection, the steps kept"
    alive, copies = False, False

    class Line(OnConnection):
        def __init__(self, conn, here):
            super().__init__(conn)
            self.here = here

        def step(self, statements):
            self.conn.execute(f"SAVEPOINT step{len(self.here)}")
            self.here.append(statements)
            return run_on(self.conn, statements)

        def leave(self):
            return tuple(self.here)

    def __init__(self, base):
        self.conn, self.root, self.here = ways.in_memory(base), (), []

    def open(self, state):
        here, shared = self.here, 0
        while shared < min(len(here), len(state)) and here[shared] is state[shared]:
            shared += 1
        if shared < len(here):
            self.conn.execute(f"ROLLBACK TO step{shared}")
            self.conn.execute(f"RELEASE step{shared}")
            del here[shared:]
        line = self.Line(self.conn, here)
        for step in state[shared:]:
            line.step([one for one in step if not one.reads])
            here[-1] = step
        return line

    def drop(self, state):
        pass

    def end(self):
        self.conn.close()


class Model:
    """No database: a state is what was added to each row."""

    name = "the model"
    alive, copies = True, False

    class Line:
        def __init__(self, model, state):
            self.model, self.state = model, dict(state)

        def step(self, statements):
            seen = 0
            for one in statements:
                for row in one.rows:
                    key = one.table, row
                    if one.by:
                        self.state[key] = self.state.get(key, 0) + one.by
                    else:
                        seen += self.model.base_row(*key) + self.state.get(key, 0)
            return seen

        def leave(self):
            return self.state

    def __init__(self, base):
        self.conn, self.root = sqlite3.connect(base.path), {}

        def one(sql, *params):
            return self.conn.execute(sql, params).fetchone()

        self.whole_row = cache(
            lambda t, row: one(f"SELECT id, parent, n, body FROM t{t} WHERE id = ?", row)
        )
        self.base_row = lambda t, row: self.whole_row(t, row)[2]
        self.base_sum = cache(lambda t: one(f"SELECT sum(n) FROM t{t}")[0])

    def open(self, state):
        return self.Line(self, state)

    def ask(self, state, ask):
        if ask.rows:
            return sum(self.base_row(ask.table, r) + state.get((ask.table, r), 0) for r in ask.rows)
        return self.base_sum(ask.table) + sum(by for (t, _), by in state.items() if t == ask.table)

    def drop(self, state):
        pass

    def end(self):
        self.conn.close()


# --- the work
#
# Each takes a way and a plan and puts the states it keeps in `kept`. It returns
# what it read, for the model to be compared with, and how long the asking took.


def asked_of_each(way, lines, kept):
    """Runs lines of steps, each a state to start from, its steps and what its
    end is asked. The states that stay alive are asked when all are there."""
    read_, answers, waiting, asking = 0, [], [], 0
    for start, steps, ask in lines:
        line = way.open(start)
        for step in steps:
            read_ += line.step(step)
        if not way.alive:
            began = now()
            answers.append(line.ask(ask))
            asking += now() - began
        end = line.leave()
        if way.alive:
            kept.append(end)
            waiting.append((end, ask))
        else:
            way.drop(end)
    began = now()
    answers += [way.ask(state, ask) for state, ask in waiting]
    return (read_, answers), asking + now() - began


def group(way, plan, kept):
    def lines():
        for task in plan:
            line = way.open(way.root)
            line.step(task.error)
            start = line.leave()
            kept.append(start)
            for steps in task.rollouts:
                yield start, steps, task.reward

    return asked_of_each(way, lines(), kept)


def simulation(way, plan, kept):
    made, ask = plan
    return asked_of_each(way, ((way.root, [step], ask) for step in made), kept)


def search(way, plan, kept):
    nodes, _ = plan
    states, read_ = [way.root], 0
    for node in nodes:
        line = way.open(states[node.parent])
        read_ += line.step(node.step)
        state = line.leave()
        if node.pruned:
            way.drop(state)
        else:
            states.append(state)
    kept += states[1:]
    return read_, 0


def scored(way, plan, kept):
    """A diff of each end with the start of its task, for a way that has one."""
    answers, asking = [], 0
    for task in plan:
        line = way.open(way.root)
        line.step(task.error)
        start, ends = line.leave(), []
        kept.append(start)
        for steps in task.rollouts:
            line = way.open(start)
            read_ = sum(line.step(step) for step in steps)
            ends.append((line.leave(), read_))
        for end, read_ in ends:
            began = now()
            diff = start.diff(end)
            asking += now() - began
            answers.append((read_, *told_by(diff)))
        kept += [end for end, _ in ends]
    return answers, asking


def told_by(diff):
    """All that a diff says, as `scored_by_the_model` has it: the values of each row that
    was updated, the columns and the rows of each table with new ones, the names and the
    text of what the schema gained, and how much is gone."""
    updated = {
        table.name: {row.key[0]: row.values for row in table.updated}
        for table in diff.tables
        if table.updated
    }
    inserted = {
        table.name: (table.columns, [row.values for row in table.inserted])
        for table in diff.tables
        if table.inserted
    }
    gone = len(diff.schema_removed) + sum(len(table.deleted) for table in diff.tables)
    return updated, inserted, {row.name: row.sql for row in diff.schema_added}, gone


def scored_by_the_model(model, plan):
    """What `scored` should answer. Every write adds one or more, so a row that was
    written differs."""
    answers = []
    for task in plan:
        line = model.open(model.root)
        line.step(task.error)
        start = line.leave()
        for steps in task.rollouts:
            line = model.open(start)
            read_ = sum(line.step(step) for step in steps)
            end, done = line.leave(), [one for step in steps for one in step]
            written = {(one.table, row) for one in done if one.by for row in one.rows}
            updated = {}
            for table, row in sorted(written):
                key, parent, n, body = model.whole_row(table, row)
                values = key, parent, n + end[table, row], body
                updated.setdefault(f"t{table}", {})[row] = values
            more = [one.column for one in done if one.column]
            audits = [one.params for one in done if one.sql.startswith("INSERT")]
            rows = [(at, *params, *(None for _ in more)) for at, params in enumerate(audits, 1)]
            inserted = {"audit": (("id", "step", "first", *more), rows)}
            schema = {one.makes: one.sql for one in done if one.makes}
            # SQLite writes a new column at the end of the text that made the table.
            columns = "".join(f", {column} INTEGER" for column in more)
            schema["audit"] = schema["audit"][:-1] + columns + ")"
            answers.append((read_, updated, inserted, schema, 0))
    return answers


@cache
def expected(work, base):
    model = Model(base)
    try:
        if work.run is scored:
            return scored_by_the_model(model, work.plan(base))
        return work.run(model, work.plan(base), [])[0]
    finally:
        model.end()


@dataclass(frozen=True)
class Work:
    name: str
    run: Callable
    plan: Callable
    ways: tuple
    asking: str = ""  # what the second figure is
    # The most states at one time, by the plan, for the ways that copy.
    alive: Callable = lambda plan: 0


def with_a_schema_that_changes(base):
    return long_tasks(base, True)


def with_one_schema(base):
    return long_tasks(base, False)


ALL = (Pooled, Forked, Copies, CopiesLetGo, Decisions)
WORKS = [
    Work(
        "a group: 16 tasks of 16 rollouts of 8 steps, a reward by a query",
        group,
        short_tasks,
        ALL,
        "the 256 rewards",
        lambda plan: 1 + TASKS + TASKS * ROLLOUTS,
    ),
    Work(
        "BranchBench S1, our shape: 16 tasks of 16 rollouts of 30 steps, "
        "a table made in each, a diff of each end",
        scored,
        with_one_schema,
        (Pooled,),
        "the 256 diffs",
    ),
    Work(
        "BranchBench S1, our shape: the same, and the schema changed again in one step of ten",
        scored,
        with_a_schema_that_changes,
        (Pooled,),
        "the 256 diffs",
    ),
    Work(
        "BranchBench MCTS, our shape: 1,000 steps of a tree, every state kept that is not pruned",
        search,
        tree,
        (Pooled, Forked, Copies, Decisions),
        # The root, those that were kept, and the one that is being made.
        alive=lambda plan: 2 + sum(not node.pruned for node in plan[0]),
    ),
    Work(
        "BranchBench simulation, our shape: 1,000 children of one state, 50 changes each",
        simulation,
        children,
        ALL,
        "the 1,000 aggregates",
        lambda plan: 1 + CHILDREN,
    ),
]


def once(work, way, base, kept):
    """The work once: its time, that of the asking, and whether it read what
    it should."""
    plan = work.plan(base)
    began = now()
    answer, asking = work.run(way, plan, kept)
    for state in kept:
        way.drop(state)
    kept.clear()
    return now() - began, asking, answer == expected(work, base)


def check(way_class, base):
    """What is wrong with a way, as sentences."""
    wrong = []
    for work in WORKS:
        # A way that is planted wrong is one of those it is made from.
        if any(issubclass(way_class, way) for way in work.ways):
            way = way_class(base)
            try:
                if not once(work, way, base, [])[2]:
                    wrong.append(f"{way.name}: it read other rows than the model, in {work.name}")
            finally:
                way.end()
    return wrong


# --- the cells


def why_not(work, way_class, base):
    alive = work.alive(work.plan(base))
    need = alive * base.bytes
    if way_class.copies and need > ROOM:
        return (
            f"not run: {alive} copies at one time are {need / 2**30:.0f} GiB, "
            f"over the {ROOM / 2**30:.0f} allowed"
        )
    return ""


def room_for(work, way_class, base):
    # SQLite can double the buffer of a copy that gains a page.
    need, free = 2 * work.alive(work.plan(base)) * base.bytes, memory.free() - KEPT_FREE
    if way_class.copies and need > free:
        raise DoesNotFit(
            f"the copies can take {need / 2**30:.1f} GiB, and {max(free, 0) / 2**30:.1f} are free"
        )


def time_cell(work, way_class, base, counts):
    def open_():
        room_for(work, way_class, base)
        expected(work, base)
        way = way_class(base)

        def sample(i):
            all_of_it, asking, right = once(work, way, base, [])
            if not right:
                raise SystemExit("it read other rows than the model")
            return (all_of_it, all_of_it - asking, asking)[: len(figures)]

        return sample, way.end

    figures = ("all of it", "without them", work.asking) if work.asking else ("all of it",)
    return Cell(
        f"{base.shape.mb} MB, {work.name}",
        way_class.name,
        open_,
        counts,
        figures,
        not_run=why_not(work, way_class, base),
    )


def time_cells(bases, directory, small):
    counts = ((1, 60),) if small else ((10, 10), (3, 30), (1, 300))
    return [
        time_cell(work, way, bases(Shape(mb)), counts)
        for mb in ([1] if small else [10, 100])
        for work in WORKS
        for way in work.ways
    ]


# Called in the new process, so by name and not as a lambda.


def load(work, way_class, base):
    return way_class(base), work.plan(base)


def give(loaded):
    return loaded, []


def take_back(state):
    (way, _), kept = state
    for one in kept:
        way.drop(one)
    kept.clear()


def run_it(work, state, number):
    (way, plan), kept = state
    work.run(way, plan, kept)


def measured(number, way_class, base):
    """By its number, as a `Work` is not found by its name in another process."""
    return memory.four_points(
        lambda: load(WORKS[number], way_class, base),
        (give, take_back),
        lambda state, at: run_it(WORKS[number], state, at),
        1,
    )


def memory_cell(number, way_class, base):
    work = WORKS[number]

    def sample(i):
        room_for(work, way_class, base)
        found = memory.in_fresh_process(measured, number, way_class, base)
        points = found["points"]
        figures = [points[point][held.HELD] for point in held.POINTS]
        figures += [found["peak of the load"][held.PEAK], found["peak of the tests"][held.PEAK]]
        if way_class.name.startswith("forklite"):
            figures.append(points[held.POINTS[2]]["allocated"])
        return tuple(figures)

    return Cell(
        f"{base.shape.mb} MB, {work.name}",
        way_class.name,
        lambda: (sample, lambda: None),
        ((1, 300),),
        held.FIGURES + ((held.PAGES,) if way_class.name.startswith("forklite") else ()),
        unit="MiB",
        not_run=why_not(work, way_class, base),
    )


def memory_cells(bases, directory, small):
    """Not S1, whose states no other way holds; not the forks, as a state they leave is
    a snapshot like those of the pool; and not the copies that are let go."""
    return [
        memory_cell(number, way, bases(Shape(mb)))
        for mb in ([1] if small else [10, 100])
        for number, work in enumerate(WORKS)
        if work.run is not scored
        for way in work.ways
        if way not in (CopiesLetGo, Forked)
    ]


def share_written(base):
    """How much of the table of its task a rollout of S1 writes, on average."""
    written = [
        len({row for step in steps for one in step if one.by for row in one.rows})
        for task in long_tasks(base, False)
        for steps in task.rollouts
    ]
    return sum(written) / len(written) / base.rows


def notes(bases, small):
    sizes = [1] if small else [10, 100]
    base = bases(Shape(sizes[0]))
    nodes, deepest = tree(base)
    dropped = sum(node.pruned for node in nodes)
    return [
        "the counts are from the papers; the database and the statements are ours, so no figure "
        "here is one of BranchBench",
        "one thread; the papers have 10 workers for MCTS, 1,000 for the simulation, 16 for S1",
        "a step of the group: one transaction of 4 reads and 4 writes of one row",
        "a step of S1: one transaction of 4 reads of one row and 4 writes of 100, a row of an "
        "audit table for each write, the first step making that table",
        "S1 of the paper differs: its reads check whole tables, half of its rollouts start "
        "from a step of another, a query runs across the ends of a task, and the states of a "
        "task are dropped before the next; ours score by the diff alone and keep all",
        *(
            f"an end of S1 differs from its start in {share_written(bases(Shape(mb))):.0%} of the "
            f"rows of one table at {mb} MB; in the paper that is 12% at the most"
            for mb in sizes
        ),
        "a step of MCTS here reads one row by its key; in the paper it reads an aggregate over "
        "a join, which costs more",
        f"the tree: {len(nodes)} steps, {dropped} states dropped at once, at most {deepest} deep",
        "the simulation asks one aggregate of each child when all are there; in the paper a "
        "child is read once and dropped, and one query runs across children",
        "a stock copy is made by backup(), from a connection that is open; deserialize() of an "
        "image that is there already is faster, and making the image is not",
        "the pooled transactions are under the mode a caller gets unasked, 'dml_ddl'; "
        "those of 'many states' are under 'trusted'",
    ]


def memory_notes(bases, small):
    return [
        f"each work once in a process of its own, {held.HELD} memory at each point; "
        "'after the tests' has every state alive that was not pruned, but on savepoints, "
        "which have one",
        "after the states are dropped, what the allocator keeps for itself still counts",
        "the steps savepoints keep are in the plan, which is there after the load",
    ]

