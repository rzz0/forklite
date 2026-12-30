"""The checks of the groups of rollouts and of the shapes of BranchBench, given
ways that are wrong.

    python -m pytest bench/python/test_branches.py
"""

import pytest

import bases
import branches


@pytest.fixture(scope="module")
def base(tmp_path_factory):
    return bases.make(bases.Shape(1), tmp_path_factory.mktemp("bases"))


class StartsFromTheRoot(branches.Pooled):
    """A line starts from the first state, whatever it was given."""

    name = "starts from the root"

    def open(self, state):
        return super().open(self.root)


class LosesTheLastStep(branches.Pooled):
    name = "loses the last step"

    class Line(branches.Pooled.Line):
        def step(self, statements):
            self.before = self.state
            return super().step(statements)

        def leave(self):
            return self.before


class SharesOneCopy(branches.Copies):
    """Every line is on the connection of the state it starts from."""

    name = "shares one copy"

    def open(self, state):
        return branches.OnConnection(state)

    def drop(self, state):
        pass


class NeverRollsBack(branches.Decisions):
    name = "never rolls back"

    def open(self, state):
        return self.Line(self.conn, self.here)


@pytest.mark.parametrize("way", branches.ALL)
def test_the_ways_read_what_the_model_reads(way, base):
    assert branches.check(way, base) == []


WRONG = [StartsFromTheRoot, LosesTheLastStep, SharesOneCopy, NeverRollsBack]


@pytest.mark.parametrize("way", WRONG)
def test_a_way_that_is_wrong_is_caught(way, base):
    wrong = branches.check(way, base)
    assert wrong and all(way.name in sentence for sentence in wrong)


class ReadsOneTooMany(branches.Pooled):
    name = "reads one too many"

    class Line(branches.Pooled.Line):
        def step(self, statements):
            return super().step(statements) + 1


class WritesOneTooMany(branches.Pooled):
    """In the writes of 100 rows, which are of S1 alone."""

    name = "writes one too many"

    class Line(branches.Pooled.Line):
        def step(self, statements):
            return super().step(
                [
                    one._replace(params=(one.by + 1, *one.params[1:])) if len(one.rows) > 1 else one
                    for one in statements
                ]
            )


class AddsNoColumn(branches.Pooled):
    name = "adds no column"

    class Line(branches.Pooled.Line):
        def step(self, statements):
            return super().step([one for one in statements if not one.column])


class AddsNoIndex(branches.Pooled):
    name = "adds no index"

    class Line(branches.Pooled.Line):
        def step(self, statements):
            return super().step([one for one in statements if "INDEX" not in one.sql])


def with_other_text(name_, old, new):
    """A way that runs `new` where a statement has `old`."""

    class OtherText(branches.Pooled):
        name = name_

        class Line(branches.Pooled.Line):
            def step(self, statements):
                return super().step(
                    [one._replace(sql=one.sql.replace(old, new)) for one in statements]
                )

    return OtherText


WritesTheBodyToo = with_other_text("writes the body too", "SET n", "SET body = '', n")
IndexesAnother = with_other_text("indexes another column", "ON audit(step)", "ON audit(first)")

# How many of the two works of S1 have what each does wrong.
WRONG_IN_S1 = [
    (ReadsOneTooMany, 2),
    (WritesOneTooMany, 2),
    (WritesTheBodyToo, 2),
    (AddsNoColumn, 1),
    (AddsNoIndex, 1),
    (IndexesAnother, 1),
]


@pytest.mark.parametrize("way, works", WRONG_IN_S1)
def test_a_diff_of_other_work_is_caught(way, works, base):
    assert sum("S1" in sentence for sentence in branches.check(way, base)) == works


def test_the_tree_is_that_of_the_paper(base):
    nodes, deepest = branches.tree(base)
    assert len(nodes) == branches.SEARCH and 1 < deepest <= branches.DEEPEST
    kept = [node for node in nodes if not node.pruned]
    parents = [node.parent for node in kept]
    assert max(map(parents.count, set(parents))) <= branches.FAN_OUT
    # A state is there before a child is made of it.
    made = 0
    for node in nodes:
        assert node.parent <= made
        made += not node.pruned


def test_the_copies_of_the_tree_are_counted_as_they_are(base):
    alive = most = 1

    class Counted(branches.Model):
        def open(self, state):
            nonlocal alive, most
            alive += 1
            most = max(most, alive)
            return super().open(state)

        def drop(self, state):
            nonlocal alive
            alive -= 1

    for work in branches.WORKS:
        if work.run is not branches.scored:
            alive = most = 1
            way, plan = Counted(base), work.plan(base)
            work.run(way, plan, [])
            way.end()
            assert most <= work.alive(plan) <= most + 1, work.name
