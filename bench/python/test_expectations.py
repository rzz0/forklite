"""The checks of the expectations and of the failures that are kept, given some
that are wrong.

    python -m pytest bench/python/test_expectations.py
"""

import pytest

import bases
import expectations
import kept
import rounds
from forklite.testing import Changes


@pytest.fixture(scope="module")
def base(tmp_path_factory):
    return bases.make(bases.Shape(1, tables=5), tmp_path_factory.mktemp("bases"))


def asks_for_no_other(case):
    """The rows that are named are right, and nobody looks for more."""
    found = Changes(case.before, case.after)
    for id, _, n, _ in case.said:
        found.updated("t0", {"id": id}, now={"n": n})


def reads_no_value(case):
    """The right number of rows was written, whatever is in them."""
    conn, (written, schema) = case.stock()
    assert expectations.marks(conn) == (written + len(case.said), schema)


def never_holds(case):
    raise AssertionError("no")


@pytest.mark.parametrize("name, check, judges", expectations.WAYS)
def test_a_check_that_is_timed_says_what_is_the_case(name, check, judges, base):
    if judges:
        for count in (1, 10):
            assert expectations.check(name, check, base, count) == []


@pytest.mark.parametrize(
    "check, fault",
    [
        (asks_for_no_other, "holds for all but one of them"),
        (reads_no_value, "holds for one with another value"),
        (never_holds, "fails for the rows that changed"),
    ],
)
def test_a_check_that_sees_too_little_is_seen(check, fault, base):
    [wrong] = expectations.check("planted", check, base)
    assert fault in wrong


def test_the_failures_a_run_keeps_are_held(base, tmp_path):
    assert kept.check(base, tmp_path) == []


class KeepsNothing(kept.Suite):
    def run(self, keep):
        return super().run(False)


class KeepsAnotherState(kept.Suite):
    """The state after is that of a test that wrote one row more."""

    def look(self, keep):
        self.rows -= 1
        super().look(keep)


class KeepsAnotherBase(kept.Suite):
    def look(self, keep):
        for directory in self.kept.glob("*"):
            (directory / "after.db").replace(directory / "before.db")
            (directory / "after.db").write_bytes((directory / "before.db").read_bytes())
        super().look(keep)


class KeepsInPart(kept.Suite):
    def look(self, keep):
        for file in self.kept.glob("*/failure.json"):
            file.unlink()
        super().look(keep)


def test_the_load_of_the_base_is_in_no_test_that_is_timed(base, tmp_path, monkeypatch):
    load = "    return forklite.load"
    assert load in kept.CONFTEST
    slow = kept.CONFTEST.replace(load, f'    __import__("time").sleep(1)\n{load}')
    monkeypatch.setattr(kept, "CONFTEST", slow)
    one = kept.Suite(base, 5, 2, False, tmp_path)
    one.write()
    timed, whole = one.run(False)
    assert whole > 1e9 and max(timed) < 0.5e9


def test_the_bytes_that_are_kept_are_as_many_as_is_said(base, tmp_path, monkeypatch):
    written = []

    class Seen(kept.Suite):
        def look(self, keep):
            written.extend(file.stat().st_size for file in self.kept.glob("*/*.db"))
            super().look(keep)

    monkeypatch.setattr(rounds, "COPIES", [])
    cells = [
        kept.cell("g", "n", Seen(base, 5, 2, passes, tmp_path), True) for passes in (False, True)
    ]
    said = []
    rounds.run(cells, 1, 1, 0, said.append)
    # A try and a round of the one that fails, each two processes of two tests.
    assert len(written) == 2 * 2 * 2 * 2 and rounds.COPIES == [sum(written)]
    assert any("used by other processes, the measured among them," in line for line in said)


@pytest.mark.parametrize(
    "suite, fault",
    [
        (KeepsNothing, "0 failures were kept, and not 2"),
        (KeepsAnotherState, "the state after is not what the test left"),
        (KeepsAnotherBase, "the state before is not the base"),
        (KeepsInPart, "not kept whole"),
    ],
)
def test_a_failure_that_is_kept_wrong_is_seen(suite, fault, base, tmp_path):
    [wrong] = kept.check(base, tmp_path, suite)
    assert fault in wrong
