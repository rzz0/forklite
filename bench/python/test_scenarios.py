"""The checks of the chain and of the state machine, given ways that are wrong.

    python -m pytest bench/python/test_scenarios.py
"""

import shutil

import pytest

import bases
import chain
import rounds
import stateful
import ways


@pytest.fixture(scope="module")
def base(tmp_path_factory):
    return bases.make(bases.Shape(1), tmp_path_factory.mktemp("bases"))


class FromTheBase(chain.Forks):
    """Each state is made from the base, and not from the one before it."""

    name = "from the base"

    def advance(self, state):
        with self.kept[0].begin() as tx:
            chain.grow(tx, self.base, state, self.rows)
        self.kept[state] = tx.snapshot


class SpoilsTheState(chain.Forks):
    """What a test commits is in the state the next one is given."""

    name = "spoils the state"

    def open(self, state):
        self.at = state
        return super().open(state)

    def close(self, db):
        self.kept[self.at] = db.fork.snapshot()
        db.close()


class ForgetsToRollBack(chain.Savepoints):
    name = "forgets to roll back"

    def close(self, db):
        self.conn.execute("RELEASE around")


class StaysWhereItIs(chain.Savepoints):
    """It goes on to later states and never back to an earlier one."""

    name = "stays where it is"

    def open(self, state):
        return super().open(max(state, self.at))


class CommitsNothing(chain.Images):
    """The transaction of a test is never ended."""

    name = "commits nothing"

    class Handle(ways.Stock):
        def transaction(self, sql, params):
            self.conn.execute("BEGIN")
            self.conn.execute(sql, params)

    def open(self, state):
        return self.Handle(super().open(state).conn)


class NoForeignKeys(chain.Images):
    name = "no foreign keys"

    def open(self, state):
        db = super().open(state)
        db.conn.execute("PRAGMA foreign_keys = OFF")
        return db


@pytest.mark.parametrize("way", chain.WAYS)
def test_the_ways_of_a_chain_are_held(way, base, tmp_path):
    assert chain.check(way, base, tmp_path) == []


@pytest.mark.parametrize(
    "way, orders",
    [
        (FromTheBase, {chain.IN_ORDER, chain.MIXED}),
        (SpoilsTheState, {chain.IN_ORDER, chain.MIXED}),
        (ForgetsToRollBack, {chain.IN_ORDER, chain.MIXED}),
        (StaysWhereItIs, {chain.MIXED}),
    ],
)
def test_a_state_that_is_another_is_seen(way, orders, base, tmp_path):
    found = [w for w in chain.check(way, base, tmp_path) if "did not find its state" in w]
    assert {order for order in orders if any(order in w for w in found)} == orders
    assert all(any(order in w for order in orders) for w in found)


@pytest.mark.parametrize(
    "way, fault, times",
    [
        (CommitsNothing, "left other rows than its twin", 2 * 3 * chain.STATES),
        (NoForeignKeys, "foreign keys are not enforced", 2 * chain.STATES),
    ],
)
def test_a_test_that_leaves_or_takes_what_it_should_not_is_seen(way, fault, times, base, tmp_path):
    found = chain.check(way, base, tmp_path)
    assert len(found) == times and all(fault in w for w in found)


def test_a_timed_chain_that_reads_other_rows_ends_the_run(base, tmp_path):
    asked = chain.Chain(base.shape, rows=5, tests=2, order=chain.MIXED)
    for way, right in [(chain.Savepoints, True), (StaysWhereItIs, False)]:
        cell = chain.time_cell(asked, base, way, tmp_path, ((1, 60),))
        with rounds.opened(cell) as sample:
            assert cell.copies(1) == 0
            if right:
                sample(0)
            else:
                with pytest.raises(SystemExit, match="other rows than its twin"):
                    sample(0)


@pytest.mark.parametrize("way", chain.WAYS)
def test_the_end_lets_go_of_the_base_and_of_every_state(way, base, tmp_path):
    """What is let go later is in no figure."""
    made = way(base, 5, tmp_path)
    for state in range(1, chain.STATES + 1):
        made.advance(state)
    made.close(made.open(chain.STATES))
    made.end()
    assert not getattr(made, "kept", None) and not getattr(made, "image", None)
    if hasattr(made, "conn"):
        with pytest.raises(chain.sqlite3.ProgrammingError, match="closed"):
            made.conn.execute("SELECT 1")


class SpoilsItLater(chain.RolledBack):
    """From the 30th test on, rows that no test reads stay changed."""

    name = "spoils it later"
    closed = 0

    def close(self, db):
        super().close(db)
        self.closed += 1
        if self.closed >= 30:
            db.conn.execute("UPDATE t19 SET n = n + 1 WHERE id BETWEEN 50 AND 90")


def test_a_state_left_changed_after_many_tests_ends_the_run(base, tmp_path):
    asked = chain.Chain(base.shape, rows=5, tests=5)
    for way, right in [(chain.RolledBack, True), (SpoilsItLater, False)]:
        cell = chain.time_cell(asked, base, way, tmp_path, ((1, 60),))
        if right:
            rounds.take(cell, 1)
        else:
            with pytest.raises(SystemExit, match="other rows after its tests"):
                rounds.take(cell, 1)


def test_the_files_of_a_chain_are_as_many_as_is_said(base, tmp_path, monkeypatch):
    copied, copy = [], shutil.copy2

    def counted(source, target):
        copied.append(bases.Path(source).stat().st_size)
        return copy(source, target)

    asked = chain.Chain(base.shape, rows=5, tests=50)
    cell = chain.time_cell(asked, base, chain.Files, tmp_path, ((1, 60),))
    with rounds.opened(cell) as sample:
        monkeypatch.setattr(shutil, "copy2", counted)
        sample(0)
    # Each state is copied once more, to be looked at when the tests are over.
    assert len(copied) == chain.copies_of_files(3) + chain.STATES
    assert cell.copies(1) <= sum(copied) < 1.1 * cell.copies(1)
    assert rounds.in_a_try(cell) == 1  # as many as in a round


def test_the_files_of_a_machine_are_as_many_as_is_said(base, tmp_path, monkeypatch):
    monkeypatch.setattr(rounds, "COPIES", [])
    copied, copy = [], shutil.copy2

    def counted(source, target):
        copied.append(bases.Path(source).stat().st_size)
        return copy(source, target)

    monkeypatch.setattr(shutil, "copy2", counted)
    cells = [stateful.cell(base, ways.CopyOfFile, 5, 5, tmp_path)]
    rounds.run(cells, 2, 1, 0, lambda text: None)
    assert rounds.COPIES == [sum(copied)] and copied


class Leaks(ways.Savepoint):
    """What an example wrote is there for the next one."""

    name = "leaks"

    def close(self, db):
        db.conn.execute("COMMIT")


class LeavesOtherRows(ways.Savepoint):
    """Each example changes rows of the base that no rule and no look touches."""

    name = "leaves other rows"

    def close(self, db):
        super().close(db)
        db.conn.execute("UPDATE t19 SET n = n + 1 WHERE id BETWEEN 50 AND 90")


class CommitsNoExample(ways.Deserialize):
    """A whole example is one transaction that is never ended."""

    name = "commits no example"

    class Handle(ways.Stock):
        def transaction(self, sql, params):
            if not self.conn.in_transaction:
                self.conn.execute("BEGIN")
            self.conn.execute(sql, params)

    def open(self):
        return self.Handle(super().open().conn)


@pytest.mark.parametrize("way", stateful.WAYS)
def test_every_way_runs_the_same_examples(way, base, tmp_path):
    assert stateful.check(way, base, tmp_path) == []


@pytest.mark.parametrize(
    "way, faults",
    [
        (Leaks, {"did not find the rows of the model", "did not find the base"}),
        (LeavesOtherRows, {"did not find the base"}),
        (CommitsNoExample, {"left other rows than its twin"}),
    ],
)
def test_an_example_that_finds_or_leaves_other_rows_is_seen(way, faults, base, tmp_path):
    found = stateful.check(way, base, tmp_path)
    assert all(any(fault in w for w in found) for fault in faults)


def test_a_timed_machine_that_leaves_other_rows_ends_the_run(base, tmp_path):
    for way, right in [(ways.Savepoint, True), (LeavesOtherRows, False)]:
        cell = stateful.cell(base, way, 5, 5, tmp_path)
        if right:
            rounds.take(cell, 1)
        else:
            with pytest.raises(SystemExit, match="leaves other rows"):
                rounds.take(cell, 1)


def test_other_examples_are_seen(base, tmp_path, monkeypatch):
    stateful.alone(base, 20, 20, tmp_path)  # what is expected, from the seed of a run
    monkeypatch.setattr(stateful, "SEED", 2)
    [wrong] = stateful.check(ways.AFork, base, tmp_path)
    assert "did not run the examples" in wrong
