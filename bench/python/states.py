"""How many states a second: a tree that is searched, forks, and an episode.

Each cell runs for a fixed time on one thread, or on as many as the machine
has logical processors, all from one base. Its figure is what all threads
did together, a second of the clock on the wall.
"""

import os
import random
import sqlite3
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier
from time import perf_counter_ns as now

import forklite
from forklite.env import Environment

import memory
import ways
from bases import Shape
from rounds import Cell, DoesNotFit

# The tree: each state has WIDTH children, down to DEPTH. The root is none
# of the states that are counted.
DEPTH, WIDTH = 3, 4
STATES = sum(WIDTH**level for level in range(1, DEPTH + 1))
ROOM = 9 * 2**30  # the most memory the copies of a cell may take
KEPT_FREE = 2**30

# --- the search


def steps(base):
    """What the search does at each state, in its order: 5 reads of one row
    and 2 updates of one, on eight rows of one table, so that a state often
    reads what the states above it wrote. With them, those rows."""
    chance = random.Random("tree")
    table = f"t{chance.randrange(base.shape.tables)}"
    few = sorted(chance.sample(range(1, base.rows + 1), 8))
    read = f"SELECT n FROM {table} WHERE id = ?"
    write = f"UPDATE {table} SET n = n + ? WHERE id = ?"
    plan = [
        (
            [(read, (chance.choice(few),)) for _ in range(5)],
            [(write, (chance.randint(1, 1000), chance.choice(few))) for _ in range(2)],
        )
        for _ in range(STATES)
    ]
    conn = sqlite3.connect(base.path)
    rows = {row: conn.execute(read, (row,)).fetchone()[0] for row in few}
    conn.close()
    return plan, rows


# Each `grow` makes one state from its parent and runs its step on it, as one
# transaction. It returns the child, or None where no child of it is wanted,
# and the sum of what it read.


def grow_by_fork(parent, step, wanted):
    reads, writes = step
    with parent.fork() as fork:
        fork.execute("BEGIN")
        seen = sum(fork.query(*read)[0][0] for read in reads)
        for write in writes:
            fork.execute(*write)
        fork.execute("COMMIT")
        return fork.snapshot() if wanted else None, seen


def grow_by_transaction(parent, step, wanted):
    reads, writes = step
    with parent.begin() as tx:
        seen = sum(tx.query(*read)[0][0] for read in reads)
        for write in writes:
            tx.execute(*write)
    return tx.snapshot if wanted else None, seen


def grow_by_copy(parent, step, wanted):
    reads, writes = step
    conn = ways.connect(":memory:")
    conn.deserialize(parent)
    conn.execute("BEGIN")
    seen = sum(conn.execute(*read).fetchone()[0] for read in reads)
    for write in writes:
        conn.execute(*write)
    conn.execute("COMMIT")
    child = conn.serialize() if wanted else None
    conn.close()
    return child, seen


def grow_in_a_dict(parent, step, wanted):
    """No database at all: what every search has to read."""
    reads, writes = step
    seen = sum(parent[row] for _, (row,) in reads)
    child = dict(parent)
    for _, (by, row) in writes:
        child[row] += by
    return child, seen


def depth_first(grow, root, plan):
    """Goes down before it goes on, and keeps the states it is below."""
    ahead = iter(plan)

    def below(parent, levels):
        total = 0
        for _ in range(WIDTH):
            child, seen = grow(parent, next(ahead), levels > 1)
            total += seen
            if levels > 1:
                total += below(child, levels - 1)
        return total

    return below(root, DEPTH)


def breadth_first(grow, root, plan):
    """Level by level, with every state kept to the end."""
    ahead = iter(plan)
    total, levels = 0, [[root]]
    for _ in range(DEPTH):
        grown = [grow(parent, next(ahead), True) for parent in levels[-1] for _ in range(WIDTH)]
        levels.append([child for child, _ in grown])
        total += sum(seen for _, seen in grown)
    return total


def depth_first_by_savepoint(conn, plan):
    """On one stock connection, which has one line of states: a savepoint for
    each level, rolled back to go up. Nothing is committed."""
    ahead = iter(plan)

    def below(levels):
        total = 0
        for _ in range(WIDTH):
            reads, writes = next(ahead)
            conn.execute("SAVEPOINT state")
            total += sum(conn.execute(*read).fetchone()[0] for read in reads)
            for write in writes:
                conn.execute(*write)
            if levels > 1:
                total += below(levels - 1)
            conn.execute("ROLLBACK TO state")
            conn.execute("RELEASE state")
        return total

    return below(DEPTH)


def breadth_first_by_decisions(conn, plan):
    """On one stock connection too. What is kept of a state is the steps that
    made it, and none is alive but the one the connection is at: to go to
    another is to roll back to what the two share and to write the rest again."""
    ahead = iter(plan)
    here = []  # the steps the connection is at, a savepoint for each

    def go_to(steps):
        shared = 0
        while shared < min(len(here), len(steps)) and here[shared] is steps[shared]:
            shared += 1
        if shared < len(here):
            conn.execute(f"ROLLBACK TO step{shared}")
            conn.execute(f"RELEASE step{shared}")
            del here[shared:]
        for step in steps[shared:]:
            make(step, reads=())

    def make(step, reads):
        conn.execute(f"SAVEPOINT step{len(here)}")
        seen = sum(conn.execute(*read).fetchone()[0] for read in reads)
        for write in step[1]:
            conn.execute(*write)
        here.append(step)
        return seen

    total, level = 0, [()]
    for _ in range(DEPTH):
        grown = []
        for parent in level:
            for _ in range(WIDTH):
                step = next(ahead)
                go_to(parent)
                total += make(step, step[0])
                grown.append((*parent, step))
        level = grown
    go_to(())
    return total


# The order in which a model searches what these search.
ORDERS = {
    depth_first_by_savepoint: depth_first,
    breadth_first_by_decisions: breadth_first,
}

# --- what a thread repeats. Each of these takes a base and returns what makes
# the unit of one thread; a unit returns how many times it did its thing


def forks(base):
    root = forklite.load(base.path).head

    def unit():
        for _ in range(20):
            root.fork().close()
        return 20

    return lambda: unit


def on_an_episode(prepare):
    """Each thread has an episode of its own, of one environment."""

    def of(base):
        environment = Environment.load(base.path)
        return lambda: prepare(environment.episode())

    return of


def branch(episode):
    def unit():
        for _ in range(100):
            episode.branch()
        return 100

    return unit


def branch_and_read(episode):
    def unit():
        for _ in range(20):
            episode.branch().sql("SELECT n FROM t0 WHERE id = ?", (1,))
        return 20

    return unit


def rewind(episode):
    first = episode.checkpoint()
    episode.sql("UPDATE t0 SET n = n + 1 WHERE id = 1")
    second = episode.checkpoint()

    def unit():
        for _ in range(50):
            episode.rewind(first)
            episode.rewind(second)
        return 100

    return unit


def search(order, grow, root_of, own_root=False):
    """`own_root`: each thread has a root of its own, and else all share one."""

    def of(base):
        plan, rows = steps(base)
        expected = ORDERS.get(order, order)(grow_in_a_dict, rows, plan)
        shared = None if own_root else root_of(base)

        def for_a_thread():
            root = root_of(base) if own_root else shared

            def unit():
                read = order(root, plan) if grow is None else order(grow, root, plan)
                if read != expected:
                    raise SystemExit("the search read other rows than it should")
                return STATES

            return unit

        return for_a_thread

    return of


def rate(units, seconds):
    """How often a second over all threads: what they did, by the time from
    when they began together to when the last one ended. Each ends with the
    unit it is in when `seconds` are over."""
    began = 0

    def begin():
        nonlocal began
        began = now()

    together = Barrier(len(units), action=begin)

    def work(unit):
        together.wait()
        done = 0
        while now() - began < seconds * 1e9:
            done += unit()
        return done, now()

    with ThreadPoolExecutor(len(units)) as pool:
        ended = list(pool.map(work, units))
    return sum(done for done, _ in ended) / ((max(end for _, end in ended) - began) / 1e9)


def head(base):
    return forklite.load(base.path).head


def trusted_head(base):
    return forklite.load(base.path, policy="trusted").head


def image(base):
    return base.path.read_bytes()


def own_connection(base):
    # Made on this thread and used on one of the pool.
    return ways.in_memory(base, check_same_thread=False)


DOWN = "states a second, a tree depth first"
ACROSS = "states a second, a tree breadth first, every state kept, or the decisions that lead to it"
EPISODE = "calls a second on an episode, which move a reference and make no state"
SHAPES = f"the tree: {DEPTH} levels of {WIDTH} children, {STATES} states"

# (group, name, what a thread repeats, whole copies at one time on a thread)
KINDS = [
    (DOWN, "stock, savepoints", search(depth_first_by_savepoint, None, own_connection, True), 1),
    # One for each level it is in, the root apart, and one that is being made.
    (DOWN, "stock, a copy for each state", search(depth_first, grow_by_copy, image), DEPTH + 1),
    (DOWN, "forklite, a fork for each state", search(depth_first, grow_by_fork, head), 0),
    (
        DOWN,
        "forklite, a pooled transaction for each",
        search(depth_first, grow_by_transaction, trusted_head),
        0,
    ),
    (ACROSS, "stock, savepoints", None, 0),
    (
        ACROSS,
        "stock, decisions kept, no state alive",
        search(breadth_first_by_decisions, None, own_connection, True),
        1,
    ),
    # Every state, and the one that is being made.
    (
        ACROSS,
        "stock, a copy for each state",
        search(breadth_first, grow_by_copy, image),
        STATES + 1,
    ),
    (ACROSS, "forklite, a fork for each state", search(breadth_first, grow_by_fork, head), 0),
    (
        ACROSS,
        "forklite, a pooled transaction for each",
        search(breadth_first, grow_by_transaction, trusted_head),
        0,
    ),
    ("forks a second", "forks opened and closed", forks, 0),
    (EPISODE, "branch()", on_an_episode(branch), 0),
    (EPISODE, "rewind()", on_an_episode(rewind), 0),
    ("states a second, an episode", "branch() and a read", on_an_episode(branch_and_read), 0),
]


def cell(kind, base, threads, seconds):
    group, name, work, copies = kind

    bytes_ = copies * threads * base.bytes

    def open_():
        if bytes_ > memory.free() - KEPT_FREE:
            raise DoesNotFit(
                f"{copies * threads} copies at one time are {bytes_ / 2**30:.1f} GiB, "
                f"and {memory.free() / 2**30:.0f} are free with 1 kept"
            )
        for_a_thread = work(base)
        units = [for_a_thread() for _ in range(threads)]
        return lambda i: (rate(units, seconds),), lambda: None

    not_run = ""
    if work is None:
        not_run = "cannot: savepoints hold one line of states, and here all are alive"
    elif bytes_ > ROOM:
        not_run = (
            f"not run: {copies * threads} copies at one time are {bytes_ / 2**30:.0f} GiB, "
            f"over the {ROOM / 2**30:.0f} allowed"
        )
    at = f"{base.shape.mb} MB, " + ("1 thread" if threads == 1 else f"{threads} threads")
    return Cell(group, f"{name}, {at}", open_, ((1, 120),), unit="/s", not_run=not_run)


def cells(bases, directory, small):
    sizes, seconds = ([1, 10], 0.2) if small else ([10, 100, 1000], 3)
    return [
        cell(kind, bases(Shape(mb)), threads, seconds)
        for kind in KINDS
        for mb in sizes
        for threads in [1, os.cpu_count()]
    ]


def notes(bases, small):
    return [SHAPES]
