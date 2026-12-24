"""The states of the calls of `map` that failed, kept in files.

A file is looked at with the standard `sqlite3`, or by its bytes against
those of the snapshot. A write that is slow or that fails is that of a
snapshot made here: `map` asks the episode for its checkpoint, and the writer
asks that for its size and to save itself.
"""

import ctypes
import os
import queue
import sqlite3
import subprocess
import sys
import textwrap
import threading
from pathlib import Path

import pytest

import forklite
import forklite.env
from forklite._writer import Writer
from forklite.env import Environment, Episode, Keep

from test_map import (
    HELD,
    IMAGE,
    ROWS,
    WAIT,
    Boom,
    Halt,
    Hit,
    Sent,
    every_place,
    held,
    mapped,
    pages_left,
    traceable,
    tracing,
    values,
    within,
    writes,
)

SIZE = len(IMAGE)


def always(_outcome):
    return True


def files(directory):
    """The path of every file below the directory."""
    return sorted(str(path) for path in Path(directory).rglob("*") if path.is_file())


def deletes(episode, item):
    """Leaves a state that says which item it was, and fails if that is odd."""
    episode.sql("DELETE FROM t WHERE id <= ?", (item,))
    if item % 2:
        raise Boom(f"item {item}")
    return item


class Stand:
    """In the place of a snapshot, with a `save` that does something first."""

    def __init__(self, snapshot, before):
        self.snapshot, self.before = snapshot, before
        self.size_bytes = snapshot.size_bytes

    def save(self, path):
        self.before(path)
        self.snapshot.save(path)


def standing(before):
    """An environment whose episodes give such a snapshot."""

    class Standing(Episode):
        __slots__ = ()

        def checkpoint(self):
            return Stand(super().checkpoint(), before)

    class Stands(Environment):
        __slots__ = ()

        def episode(self):
            return Standing(self)

    return Stands.loads(IMAGE)


# ---------------------------------------------------------------------------
# What is kept, and where.


@pytest.mark.parametrize("workers", [1, 4])
def test_the_state_of_each_call_that_failed_is_a_file(workers, tmp_path):
    env = Environment.loads(IMAGE)
    states = {}

    def task(episode, item):
        try:
            return deletes(episode, item)
        finally:
            states[item] = episode.checkpoint()

    directory = tmp_path / "not" / "there"
    keep = Keep(directory)
    outcomes = mapped(env, task, range(6), workers, keep=keep)
    for item, outcome in enumerate(outcomes):
        assert outcome.keep_error is None
        if outcome.ok:
            assert outcome.kept is None
            continue
        # The error is told as it is without a `Keep`.
        assert (outcome.error_type, outcome.error_message) == (Boom, f"item {item}")
        path = directory / f"item-{item:06}" / "state.db"
        assert outcome.kept == str(path)
        assert path.read_bytes() == states[item].to_bytes()
        stock = sqlite3.connect(path)
        assert stock.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
        assert stock.execute("SELECT count(*), min(id) FROM t").fetchone() == (
            ROWS - item,
            item + 1,
        )
        stock.close()
    kept = [outcome.kept for outcome in outcomes if outcome.kept]
    # The files are all there is, and the `Keep` says so.
    assert files(tmp_path) == kept == sorted(keep.written) and len(kept) == 3
    assert (keep.bytes_written, keep.left_out) == (3 * SIZE, 0)


def test_when_says_which_states_are_kept(tmp_path):
    seen = []

    def when(outcome):
        seen.append((outcome.ok, outcome.kept, threading.get_ident()))
        return outcome.ok and outcome.value == 2

    def task(episode, item):
        ran.append(threading.get_ident())
        return deletes(episode, item)

    ran = []
    outcomes = mapped(Environment.loads(IMAGE), task, range(4), 1, keep=Keep(tmp_path, when))
    assert [bool(outcome.kept) for outcome in outcomes] == [False, False, True, False]
    assert files(tmp_path) == [outcomes[2].kept]
    # Asked once for each, where the call ran and before anything was kept.
    assert seen == [(ok, None, thread) for ok, thread in zip([True, False] * 2, ran, strict=True)]


def test_nothing_is_written_unless_it_is_asked_for(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    outcomes = mapped(Environment.loads(IMAGE), deletes, range(4))
    assert [(outcome.kept, outcome.keep_error) for outcome in outcomes] == [(None, None)] * 4
    # Nor is a directory made for nothing.
    keep = Keep("kept")
    values(mapped(Environment.loads(IMAGE), deletes, [0, 2], keep=keep))
    assert list(tmp_path.iterdir()) == []
    assert (keep.written, keep.bytes_written, keep.left_out) == ((), 0, 0)


def test_no_word_of_the_item_the_sql_or_the_error_is_in_a_name_or_a_file(tmp_path):
    def task(episode, item):
        episode.sql("SELECT 'the text' || ?", (item,))
        raise Boom(item)

    word = "../sec:ret*?\n"
    (outcome,) = mapped(Environment.loads(IMAGE), task, [word], keep=Keep(tmp_path))
    assert [path.relative_to(tmp_path).as_posix() for path in tmp_path.rglob("*")] == [
        "item-000000",
        "item-000000/state.db",
    ]
    # The bytes of the database, which was not written to.
    assert Path(outcome.kept).read_bytes() == IMAGE


def test_the_directory_is_the_one_it_was_when_the_keep_was_made(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    keep = Keep(Path("kept"))
    (tmp_path / "other").mkdir()
    monkeypatch.chdir(tmp_path / "other")
    (outcome,) = mapped(Environment.loads(IMAGE), deletes, [1], keep=keep)
    assert outcome.kept == str(tmp_path / "kept" / "item-000000" / "state.db")
    assert files(tmp_path) == [outcome.kept]


def test_a_state_is_kept_where_the_call_ran_and_before_the_hook(tmp_path):
    ran, saved, hooked = {}, {}, []

    def before(path):
        saved[path] = threading.get_ident()

    def task(episode, item):
        ran[item] = threading.get_ident()
        deletes(episode, item)

    def hook(outcome, item, index, episode):
        assert item == index and ran[item] == threading.get_ident()
        if item % 2:
            assert saved[outcome.kept] == ran[item] and os.path.isfile(outcome.kept)
        # What the hook does to the episode comes too late for the file.
        episode.sql("DELETE FROM t")
        hooked.append(item)

    outcomes = mapped(
        standing(before), task, range(8), 3, on_outcome=hook, keep=Keep(tmp_path)
    )
    assert sorted(hooked) == list(range(8)) and len(saved) == 4
    for item in range(1, 8, 2):
        base = Environment.load(outcomes[item].kept).base
        assert base.query("SELECT min(id) FROM t") == [(item + 1,)]


# ---------------------------------------------------------------------------
# The budget.


@pytest.mark.parametrize("workers", [1, 8])
@pytest.mark.parametrize(
    ("budget", "fit"),
    [
        ({"max_files": 5}, 5),
        ({"max_files": 0}, 0),
        ({"max_bytes": 5 * SIZE}, 5),
        ({"max_bytes": 5 * SIZE - 1}, 4),
        ({"max_bytes": SIZE - 1}, 0),
        ({}, 20),
    ],
)
def test_no_more_is_written_than_the_budget_has(budget, fit, workers, tmp_path):
    keep = Keep(tmp_path, always, **budget)
    outcomes = mapped(Environment.loads(IMAGE), deletes, range(24), workers, keep=keep)
    kept = [outcome.kept for outcome in outcomes if outcome.kept]
    assert len(kept) == fit and files(tmp_path) == sorted(kept) == sorted(keep.written)
    assert (keep.bytes_written, keep.left_out) == (fit * SIZE, 24 - fit)
    # What is left out is no error.
    assert {outcome.keep_error for outcome in outcomes} == {None}


def test_writes_that_are_under_way_are_in_the_budget(tmp_path):
    # Four calls at once and room for two: both are being written when the
    # others are looked at.
    others = threading.Event()
    lock, left = threading.Lock(), []

    def hook(outcome, _item, _index, _episode):
        with lock:
            if outcome.kept is None:
                left.append(None)
                if len(left) == 2:
                    others.set()

    keep = Keep(tmp_path, always, max_bytes=2 * SIZE)
    env = standing(lambda _path: held(others))
    outcomes = mapped(env, lambda _episode, item: item, range(4), 4, on_outcome=hook, keep=keep)
    assert [outcome.keep_error for outcome in outcomes] == [None] * 4
    assert (len(keep.written), keep.left_out) == (2, 2)


def test_a_state_that_is_too_large_leaves_the_budget_to_a_smaller_one(tmp_path):
    def task(episode, item):
        if item == 0:
            writes(episode)
        raise Boom

    keep = Keep(tmp_path, max_bytes=2 * SIZE)
    outcomes = mapped(Environment.loads(IMAGE), task, range(3), 1, keep=keep)
    assert [bool(outcome.kept) for outcome in outcomes] == [False, True, True]
    assert (keep.bytes_written, keep.left_out) == (2 * SIZE, 1)


def test_two_maps_share_the_budget_of_one_keep(tmp_path):
    env, keep = Environment.loads(IMAGE), Keep(tmp_path, max_files=3)
    first, second = (mapped(env, deletes, [1, 3], 1, keep=keep) for _ in range(2))
    kept = [outcome.kept for outcome in first + second]
    names = [path and Path(path).parent.name for path in kept]
    assert names == ["item-000000", "item-000001", "item-000000-2", None]
    assert keep.written == tuple(kept[:3]) and keep.left_out == 1


# ---------------------------------------------------------------------------
# What is there stays.


def test_nothing_that_is_there_is_replaced_or_removed(tmp_path):
    # A state of another run, a directory with nothing in it and a file.
    (tmp_path / "item-000000").mkdir()
    (tmp_path / "item-000000" / "state.db").write_bytes(b"another run")
    (tmp_path / "item-000000-2").mkdir()
    (tmp_path / "item-000000-3").write_bytes(b"a file")
    (outcome,) = mapped(Environment.loads(IMAGE), deletes, [1], keep=Keep(tmp_path))
    assert outcome.kept == str(tmp_path / "item-000000-4" / "state.db")
    assert (tmp_path / "item-000000" / "state.db").read_bytes() == b"another run"
    assert list((tmp_path / "item-000000-2").iterdir()) == []
    assert (tmp_path / "item-000000-3").read_bytes() == b"a file"


def test_processes_that_keep_into_one_directory_do_not_meet(tmp_path):
    body = """
    import sys
    from forklite.env import Environment, Keep

    env = Environment.load("app.db")
    keep = Keep("kept", max_files=1000)

    def task(episode, item):
        episode.sql("INSERT INTO t(pad) VALUES (?)", (sys.argv[1],))
        raise ValueError

    print("ready", flush=True)
    sys.stdin.readline()
    outcomes = env.map(task, range(40), 4, keep=keep)
    assert [outcome.keep_error for outcome in outcomes] == [None] * 40
    print(*keep.written, sep="\\n")
    """
    (tmp_path / "app.db").write_bytes(IMAGE)
    running = [
        subprocess.Popen(
            [sys.executable, "-c", textwrap.dedent(body), name],
            cwd=tmp_path,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        for name in ("one", "two", "three")
    ]
    try:
        for process in running:
            assert process.stdout.readline() == "ready\n", process.stderr.read()
        for process in running:
            process.stdin.write("\n")
            process.stdin.flush()
        said = {}
        for process in running:
            out, err = process.communicate(timeout=3 * WAIT)
            assert process.returncode == 0, err
            said[process.args[-1]] = out.split("\n")[:-1]
    finally:
        for process in running:
            process.kill()
    assert files(tmp_path / "kept") == sorted(sum(said.values(), []))
    assert [len(paths) for paths in said.values()] == [40] * 3
    # Each has the state of the process that says it wrote it.
    for name, paths in said.items():
        for path in paths:
            stock = sqlite3.connect(path)
            assert stock.execute("SELECT pad FROM t WHERE id > ?", (ROWS,)).fetchall() == [(name,)]
            stock.close()


# ---------------------------------------------------------------------------
# What goes wrong.


def test_an_error_of_a_write_is_beside_that_of_the_task(tmp_path):
    (tmp_path / "file").write_bytes(b"no directory")
    keep = Keep(tmp_path / "file")
    outcomes = mapped(Environment.loads(IMAGE), deletes, range(4), keep=keep)
    assert [outcome.ok for outcome in outcomes] == [True, False] * 2
    for outcome in outcomes[1::2]:
        assert (outcome.error_type, outcome.kept) == (Boom, None)
        assert "FileExistsError" in outcome.keep_error and "Boom" not in outcome.keep_error
        assert "FileExistsError" not in outcome.error_text
    # It was for no budget, and what was there is there.
    assert (keep.written, keep.left_out) == ((), 0)
    assert (tmp_path / "file").read_bytes() == b"no directory"


def test_a_write_that_fails_leaves_nothing_and_gives_its_budget_back(tmp_path):
    asked = []

    def before(path):
        asked.append(path)
        if len(asked) < 3:
            raise OSError("no room")

    keep = Keep(tmp_path, max_files=1, max_bytes=SIZE)
    outcomes = mapped(standing(before), deletes, [1] * 4, 1, keep=keep)
    assert ["OSError: no room" in (outcome.keep_error or "") for outcome in outcomes] == [
        True,
        True,
        False,
        False,
    ]
    assert keep.written == (outcomes[2].kept,) and keep.left_out == 1
    assert [path.name for path in tmp_path.iterdir()] == ["item-000002"]


def test_a_write_that_fails_and_leaves_something_keeps_its_budget(tmp_path):
    def before(path):
        Path(path).with_name("left").write_bytes(b"by the write")
        raise OSError("no room")

    keep = Keep(tmp_path, max_files=1)
    first, second = mapped(standing(before), deletes, [1, 1], 1, keep=keep)
    assert "no room" in first.keep_error and second.keep_error is None
    assert (keep.written, keep.left_out) == ((), 1)
    assert files(tmp_path) == [str(tmp_path / "item-000000" / "left")]


def test_an_error_of_when_is_told_by_the_same_rule(tmp_path):
    def when(outcome):
        if outcome.ok:
            raise ValueError("of when")
        return True

    outcomes = mapped(Environment.loads(IMAGE), deletes, range(4), keep=Keep(tmp_path, when))
    assert [outcome.ok for outcome in outcomes] == [True, False] * 2
    assert [bool(outcome.kept) for outcome in outcomes] == [False, True] * 2
    for outcome in outcomes[::2]:
        assert outcome.keep_error.startswith("Traceback (most recent call last):\n")
        assert outcome.keep_error.endswith("ValueError: of when\n")


@pytest.mark.parametrize("where", ["when", "save"])
@pytest.mark.parametrize("kind", [SystemExit, KeyboardInterrupt, Halt])
def test_what_is_not_an_exception_ends_the_map_as_it_does_in_a_task(where, kind, tmp_path):
    error, hooked = kind("the end"), []

    def ends(*_args):
        raise error

    keep = Keep(tmp_path, ends if where == "when" else always)
    env = standing(ends if where == "save" else lambda _path: None)

    def hook(_outcome, item, _index, _episode):
        hooked.append(item)

    with pytest.raises(kind) as ended:
        mapped(env, lambda _episode, item: item, range(1_000), 1, on_outcome=hook, keep=keep)
    # The call was over, so its outcome is there. The hook was not called.
    assert ended.value is error and values(error.outcomes) == [0] and hooked == []
    assert files(tmp_path) == [] and keep.written == ()


def test_a_call_that_ends_the_map_is_not_kept_and_those_under_way_are(tmp_path):
    under_way = threading.Barrier(2, timeout=HELD)

    def task(_episode, item):
        under_way.wait()
        raise Halt if item == 0 else Boom

    keep = Keep(tmp_path)
    with pytest.raises(Halt) as ended:
        mapped(Environment.loads(IMAGE), task, range(2), 2, keep=keep)
    ended_it, other = ended.value.outcomes
    assert ended_it is None and other.error_type is Boom
    assert files(tmp_path) == [other.kept] == list(keep.written)


@pytest.mark.parametrize("keep_exceptions", [True, False])
def test_a_when_that_raises_the_exception_of_the_task_takes_nothing_off_it(
    keep_exceptions, tmp_path
):
    raised = []

    def task(_episode, item):
        raised.append(Boom(item))
        raise raised[-1]

    def when(_outcome):
        raise ValueError("again") from raised[-1]

    (outcome,) = mapped(
        Environment.loads(IMAGE),
        task,
        [0],
        keep=Keep(tmp_path, when),
        keep_exceptions=keep_exceptions,
    )
    assert "ValueError: again" in outcome.keep_error
    assert (raised[0].__traceback__ is not None) is keep_exceptions
    assert outcome.exception is (raised[0] if keep_exceptions else None)


# ---------------------------------------------------------------------------
# What `map` promises, with a `Keep`.


def test_a_slow_write_holds_nothing_else(tmp_path):
    others, count = threading.Event(), 100
    over = []

    def before(path):
        if "item-000000" in path:
            held(others)

    def hook(outcome, item, _index, _episode):
        assert outcome.kept, outcome.keep_error
        over.append(item)
        if len(over) == count - 1:
            others.set()

    # Every other state is written while the first is under way.
    keep = Keep(tmp_path, always, max_files=count)
    outcomes = mapped(
        standing(before), lambda _episode, item: item, range(count), 2, on_outcome=hook, keep=keep
    )
    assert values(outcomes) == list(range(count)) and over[-1] == 0


@pytest.mark.parametrize("by", ["cancel", "items"])
def test_a_write_that_is_under_way_is_waited_for(by, tmp_path):
    writing, returned, cancel = threading.Event(), threading.Event(), threading.Event()
    early = []

    def before(_path):
        cancel.set()
        writing.set()
        early.append(returned.wait(0.3))

    def items():
        yield 1
        held(writing)
        if by == "items":
            raise KeyboardInterrupt
        yield from [3] * 100

    def call():
        try:
            return env.map(deletes, items(), 1, **options)
        except KeyboardInterrupt as error:
            return error.outcomes
        finally:
            returned.set()

    env = standing(before)
    options = {"cancel": cancel if by == "cancel" else None, "keep": Keep(tmp_path)}
    (outcome,) = within(call)
    assert early == [False] and outcome.error_type is Boom
    assert files(tmp_path) == [outcome.kept] == list(options["keep"].written)


@pytest.mark.parametrize("way", ["kept", "left out", "when", "write"])
def test_nothing_of_a_call_is_alive_after_it(way, tmp_path):
    env, closed = tracing(), Boom("closed")

    def task(episode, _item):
        writes(episode)
        raise Boom

    def when(_outcome):
        if way == "when":
            # One that would gather the frames of every call.
            raise closed
        return True

    directory = tmp_path / "kept"
    if way == "write":
        directory.write_bytes(b"")
    keep = Keep(directory, when, max_files=0 if way == "left out" else 50)
    left, outcomes = pages_left(env, lambda: mapped(env, task, range(50), 2, keep=keep))
    assert left == 0 and [ref() for ref in env.made] == [None] * 50
    assert closed.__traceback__ is None
    assert {bool(outcome.kept) for outcome in outcomes} == {way == "kept"}
    assert {bool(outcome.keep_error) for outcome in outcomes} == {way in ("when", "write")}


class Kept(Hit):
    """A `map` one of whose threads is sent an exception, with a `Keep`."""

    def __init__(self, place, workers, keep):
        super().__init__(place, workers)
        self.keep = keep

    def map(self, *args, **options):
        return super().map(*args, keep=self.keep, **options)


@pytest.mark.parametrize("workers", [1, pytest.param(2, marks=traceable)])
def test_an_exception_sent_at_any_place_loses_no_file_and_no_outcome(
    workers, tmp_path, monkeypatch
):
    monkeypatch.setattr("forklite.env._MOMENT", 0.002)
    monkeypatch.setattr("threading.excepthook", lambda _args: None)
    told = []

    def rehearse(place):
        directory = tmp_path / str(place)
        # Room for three of the four.
        keep = Keep(directory, always, max_files=3)
        run = Kept(place, workers, keep)
        ended = run.ends()
        outcomes = ended if type(ended) is list else ended.outcomes
        assert type(ended) in (list, Sent, RuntimeError), (place, ended)
        assert set(run.begun) <= set(range(len(outcomes))), place
        if type(ended) is list:
            assert len(outcomes) == 4 and None not in outcomes, place
        # Every file is known and whole, and there are no more than may be.
        assert files(directory) == sorted(keep.written), place
        assert keep.bytes_written == SIZE * len(keep.written) <= 3 * SIZE, place
        for path in keep.written:
            assert Path(path).stat().st_size == SIZE, place
        kept = [outcome.kept for outcome in outcomes if outcome and outcome.kept]
        assert sorted(kept) == sorted(keep.written), place
        told.extend(outcome.keep_error for outcome in outcomes if outcome and outcome.keep_error)
        # And the lock of the budget is free.
        mapped(Environment.loads(IMAGE), lambda _episode, item: item, [0], 1, keep=keep)
        return run.raised

    assert every_place(rehearse) > 100
    # One that came while a state was kept is told there, and stops nothing.
    assert told and all("Sent" in error for error in told)


def test_an_exception_that_is_sent_during_a_write_is_told_in_the_outcome(tmp_path):
    # The real one, which comes as the write goes on. The test above has the
    # places after it.
    send = ctypes.pythonapi.PyThreadState_SetAsyncExc

    def before(path):
        if "item-000001" in path:
            threads.append(threading.get_ident())
            writing.put(None)
            held(sent)

    def sends():
        writing.get(timeout=HELD)
        send(ctypes.c_ulong(threads[0]), ctypes.py_object(Sent))
        sent.set()

    threads, writing, sent = [], queue.SimpleQueue(), threading.Event()
    sender = threading.Thread(target=sends, daemon=True)
    sender.start()
    keep = Keep(tmp_path, always)
    outcomes = mapped(standing(before), lambda _episode, item: item, range(4), 1, keep=keep)
    sender.join(HELD)
    assert values(outcomes) == [0, 1, 2, 3]
    assert ["Sent" in (outcome.keep_error or "") for outcome in outcomes] == [
        False,
        True,
        False,
        False,
    ]
    assert files(tmp_path) == sorted(keep.written)
    assert sorted(outcome.kept for outcome in outcomes if outcome.kept) == sorted(keep.written)


# ---------------------------------------------------------------------------
# What is asked of the arguments, and of the writer.


def test_what_a_keep_is_given_is_looked_at_when_it_is_made(tmp_path):
    for options in ({"when": 3}, {"max_files": 1.5}, {"max_files": None}, {"max_bytes": "1"}):
        with pytest.raises(TypeError):
            Keep(tmp_path, **options)
    for options in ({"max_files": -1}, {"max_bytes": -1}):
        with pytest.raises(ValueError, match="zero or more"):
            Keep(tmp_path, **options)
    for directory in (None, 3):
        with pytest.raises(TypeError):
            Keep(directory)
    drawn = []
    items = (drawn.append(item) for item in range(3))
    for keep in (tmp_path, str(tmp_path), True):
        with pytest.raises(TypeError, match="keep is a Keep"):
            mapped(Environment.loads(IMAGE), deletes, items, keep=keep)
    assert drawn == [] and list(tmp_path.iterdir()) == []


def test_the_writer_serves_who_has_no_map(tmp_path):
    writer, told = Writer(tmp_path, 1, SIZE), []
    snapshot = forklite.loads(IMAGE).head
    for name in ("test_of_something", "another"):
        writer.write(name, snapshot, told)
    assert told == [str(tmp_path / "test_of_something" / "state.db")] == files(tmp_path)
    assert (writer.written, writer.left_out) == ([(told[0], SIZE)], 1)
