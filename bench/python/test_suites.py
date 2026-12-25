"""The suites, given fixtures that are wrong. Each is found under pytest.

python -m pytest bench/python/test_suites.py
"""

from pathlib import Path

import pytest

import bases
import run_suites  # noqa: F401  (that it can be imported and starts nothing)
import suites
import test_checker as planted
import ways
import workers as workers_part


@pytest.fixture(scope="module")
def base(tmp_path_factory):
    return bases.make(bases.Shape(1, tables=5), tmp_path_factory.mktemp("bases"))


def timed(given, name, base, directory, **options):
    """One sample of a cell, as a round takes it."""
    cell = suites.cell("group", base, given, name, 100, directory, **options)
    sample, _ = cell.open()
    return dict(zip(cell.figures, sample(0), strict=True))


ONE_FORK_FOR_ALL = """

@pytest.fixture(scope="session")
def forklite_fork(forklite_base):
    with forklite_base.fork() as fork:
        yield fork
"""
SHARED = suites.Given(
    "the fork of the plugin, shared",
    suites.OF_THE_PLUGIN + ONE_FORK_FOR_ALL,
    suites.PLUGIN.takes,
    suites.PLUGIN.db,
)
ROW = 7  # of the table t4


class LeaksLate(ways.AFork):
    """From the seventh test on the base moves by a row that no test reads. The check
    has six tests and its look, and ends before it."""

    name = "leaks late"
    closed = 0

    def close(self, db):
        db.close()
        self.closed += 1
        if self.closed >= 7:
            self.base = self.base.execute(f"UPDATE t4 SET n = n + 1 WHERE id = {ROW}")


class ForgetsForeignKeysLate(ways.Deserialize):
    """They are off from the eighth state on."""

    name = "forgets the foreign keys late"
    opened = 0

    def open(self):
        db = super().open()
        self.opened += 1
        if self.opened >= 8:
            db.conn.execute("PRAGMA foreign_keys = OFF")
        return db


def test_every_conftest_that_is_timed_is_held(base, tmp_path):
    for given in [*suites.WAYS, suites.BY_HAND]:
        suites.check(given, base, tmp_path)


@pytest.mark.parametrize(
    "given",
    [
        SHARED,
        suites.of(planted.LeaksOneRow),
        suites.of(planted.CommitsNothing),
        suites.of(planted.ForgetsToRelease),
        suites.of(planted.DropsARow),
        suites.of(planted.LosesAWrite),
    ],
    ids=lambda given: given.name,
)
def test_the_check_finds_a_planted_fault(given, base, tmp_path):
    with pytest.raises(suites.SuiteFailed, match="of 6 tests did not pass"):
        suites.check(given, base, tmp_path)


def test_the_look_of_the_check_finds_foreign_keys_that_are_off(base, tmp_path):
    with pytest.raises(suites.SuiteFailed, match="the look at the end"):
        suites.check(suites.of(planted.NoForeignKeys), base, tmp_path)


@pytest.mark.parametrize(
    "given, name",
    [
        (SHARED, "write"),
        (SHARED, "commit"),
        (suites.of(planted.Leaks), "write"),
        (suites.of(planted.LosesAWrite), "commit"),
    ],
    ids=lambda what: getattr(what, "name", what),
)
@pytest.mark.parametrize("workers", [0, 2])
def test_a_suite_that_is_timed_finds_what_a_test_left(given, name, workers, base, tmp_path):
    with pytest.raises(suites.SuiteFailed, match="of 100 tests did not pass"):
        timed(given, name, base, tmp_path, workers=workers)


@pytest.mark.parametrize("workers", [0, 2])
@pytest.mark.parametrize("name", ["nothing", "commit"])
@pytest.mark.parametrize("way", [LeaksLate, ForgetsForeignKeysLate])
def test_the_look_finds_what_no_test_of_a_timed_suite_reads(way, name, workers, base, tmp_path):
    jobs, _ = suites.expected(base, name, suites.IN_A_FILE)
    assert not any(" t4 " in job.back and ROW in job.ids for job in jobs)
    given = suites.of(way)
    suites.check(given, base, tmp_path)  # which does not find it
    with pytest.raises(suites.SuiteFailed, match="the look at the end"):
        timed(given, name, base, tmp_path, workers=workers)


DIES = """

import os

def {hook}(session):
    if os.environ.get("PYTEST_XDIST_WORKER") == "gw1":
        os._exit(3)
"""


@pytest.mark.parametrize("hook", ["pytest_sessionstart", "pytest_sessionfinish"])
def test_a_worker_that_dies_leaves_no_figure(hook, base, tmp_path):
    """xdist starts another in its place, every test passes and pytest ends with 0."""
    plugin = suites.PLUGIN
    dies = suites.Given(
        "dies", plugin.conftest + DIES.format(hook=hook), plugin.takes, plugin.db
    )
    with pytest.raises(suites.SuiteFailed, match="1 workers died, the first gw1"):
        timed(dies, "commit", base, tmp_path, workers=2)


def test_the_times_of_the_workers_are_told(base, tmp_path):
    cell = suites.cell(
        "group", base, suites.PLUGIN, "commit", 100, tmp_path,
        workers=2, told=workers_part.OF_WORKERS, figures=workers_part.of_workers,
    )
    sample, _ = cell.open()
    whole, _, _, _, ready, collected = sample(0)
    assert 0 < ready < collected < whole


def test_a_suite_that_did_not_run_whole_has_no_figure(base, tmp_path):
    broken = suites.Given("broken", "import no_such_module\n")
    with pytest.raises(suites.SuiteFailed, match="pytest ended with"):
        timed(broken, "read", base, tmp_path)
    another = tmp_path / "another"
    another.mkdir()
    cell = suites.cell("group", base, suites.ALONE, "nothing", 100, another)
    sample, _ = cell.open()
    [home] = another.glob("suite-*")
    (home / "test_01.py").unlink()
    with pytest.raises(suites.SuiteFailed, match="after 50 of 100 tests"):
        sample(0)


def test_the_figures_of_a_suite_fit_together(base, tmp_path):
    found = timed(suites.PLUGIN, "commit", base, tmp_path)
    whole, rate, first, setup, call, teardown, phases = found.values()
    assert rate == pytest.approx(100 / (whole / 1e9))
    assert first > setup and call > teardown > 0
    assert 100 * min(setup, call, teardown) < phases < whole


def test_a_guess_runs_a_few_tests_and_the_look(base, tmp_path):
    cell = suites.cell("group", base, suites.PLUGIN, "commit", 100, tmp_path)
    seconds = cell.guess()
    [home] = tmp_path.glob("suite-*")
    _, found = suites.run(home, 100, few=True)
    assert len(found["took"]["call"]) == suites.TRIED and len(found["looks"]) == 1
    assert 0 < seconds < suites.LIMIT


def test_what_a_failure_says_names_no_place(base, tmp_path):
    with pytest.raises(suites.SuiteFailed) as failed:
        timed(SHARED, "write", base, tmp_path)
    text = str(failed.value)
    assert "test_01.py::test_" in text or "test_00.py::test_" in text
    assert str(Path.home().name) not in text and "/" not in text and "\\" not in text


def test_a_whole_run_and_its_estimate_write_under_100_gb(monkeypatch, tmp_path):
    def store(shape):  # a file is a little larger than its name says
        return bases.Base(shape, tmp_path / "none.db", 1, int(1.02 * shape.mb * 2**20), "")

    monkeypatch.setattr(suites, "held", lambda *given: None)
    every = [c for part in [suites, workers_part] for c in part.cells(store, tmp_path, False)]
    timed = [cell for cell in every if not cell.not_run]
    assert any(cell.copies(1) for cell in timed)
    assert sum(3 * cell.copies(1) + 2 * cell.copies(0) for cell in timed) < 100e9


def test_only_a_way_that_copies_files_asks_for_a_directory():
    asks = {way for way in ways.WAYS if "tmp_path_factory" in suites.of(way).conftest}
    assert asks == {ways.CopyOfFile}
