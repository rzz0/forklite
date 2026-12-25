"""One outcome for each item, and no failure that ends the others.

What runs on threads is put in order by events and barriers. No wait is
without an end: a call that waits for what never comes fails after `HELD`
seconds, and a `map` that does not return fails its test after `WAIT`, or
after `WAIT_AGAIN` if three before it still have not.
"""

import _thread
import contextlib
import ctypes
import dis
import gc
import inspect
import itertools
import pickle
import queue
import sqlite3
import subprocess
import sys
import textwrap
import threading
import weakref
from typing import get_args, get_origin

import pytest

import forklite
from forklite.env import Environment, Episode, Outcome

ROWS = 30
COUNT = "SELECT count(*) FROM t"
# Long, for a machine that is slow: only what hangs is to reach these. Three
# that do are to end within the five minutes the tests have.
WAIT = 60
# A `map` that hangs hangs in most of these tests: the file is to end all the
# same, and it is red by then.
WAIT_AGAIN = 1
HELD = 30


def image():
    conn = sqlite3.connect(":memory:", isolation_level=None)
    conn.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, pad TEXT)")
    conn.executemany("INSERT INTO t VALUES (?, 'p')", [(n,) for n in range(1, ROWS + 1)])
    data = conn.serialize()
    conn.close()
    return data


IMAGE = image()
DATABASE = forklite.loads(IMAGE)


# The threads of the calls that ran out of their wait.
late = []


def within(call):
    """What `call` returns or raises, called on a thread of its own. If that
    takes too long the test fails and the thread is left."""
    ended = queue.SimpleQueue()

    def work():
        try:
            ended.put((call(), None))
        except BaseException as error:
            ended.put((None, error))

    thread = threading.Thread(target=work, daemon=True)
    # One that is slow, on a machine that is, is not to take the next with it.
    hung = sum(other.is_alive() for other in late) >= 3
    thread.start()
    try:
        value, error = ended.get(timeout=WAIT_AGAIN if hung else WAIT)
    except queue.Empty:
        late.append(thread)
        pytest.fail("`map` did not return")
    if error is not None:
        raise error
    return value


def mapped(env, *args, **options):
    return within(lambda: env.map(*args, **options))


def held(event):
    assert event.wait(HELD), f"waited {HELD} seconds for what did not come"


def events(count):
    return [threading.Event() for _ in range(count)]


def values(outcomes):
    """The values, of outcomes that all have one: an assertion that failed on
    another thread is an outcome, and is shown here."""
    for outcome in outcomes:
        assert outcome.ok, outcome.error_text
    return [outcome.value for outcome in outcomes]


class Boom(Exception):
    pass


class Sent(Exception):
    """What a package that puts a limit on the time of a thread sends to it,
    with `PyThreadState_SetAsyncExc`."""


@contextlib.contextmanager
def without_the_collector():
    """For a test that sends an exception to a thread and waits for it. The
    collector runs code of others in whichever thread it comes, as hypothesis
    has a function in `gc.callbacks`, and what is raised there is printed and
    goes nowhere: the exception would never come to the test. It is entered
    before the thread starts, so none is in a collection."""
    on = gc.isenabled()
    gc.disable()
    try:
        yield
    finally:
        if on:
            gc.enable()


class Halt(BaseException):
    """Neither an `Exception` nor one of those Python has."""


# ---------------------------------------------------------------------------
# What an outcome says.


def test_the_outcomes_are_in_the_order_of_the_items_and_not_of_the_calls():
    env = Environment.loads(IMAGE)
    count = 6
    ended, order = events(count + 1), []
    ended[count].set()

    def task(episode, item):
        # Each call ends after the one of the next item.
        held(ended[item + 1])
        episode.sql("DELETE FROM t WHERE id <= ?", (item,))
        order.append(item)
        return item, episode.sql(COUNT)

    outcomes = mapped(
        env,
        task,
        range(count),
        workers=count,
        on_outcome=lambda outcome, item, index, episode: ended[item].set(),
    )
    assert type(outcomes) is list and {type(outcome) for outcome in outcomes} == {Outcome}
    assert values(outcomes) == [(n, [(ROWS - n,)]) for n in range(count)]
    assert order == list(reversed(range(count)))


@pytest.mark.parametrize("workers", [1, 4, None])
def test_a_call_that_fails_is_the_outcome_of_its_item_alone(workers):
    env = Environment.loads(IMAGE)

    def task(episode, item):
        if item % 3 == 1:
            raise Boom(f"item {item}")
        if item % 3 == 2:
            return episode.sql("DROP TABLE t")
        return episode.sql("DELETE FROM t WHERE id > ? RETURNING id", (ROWS - 1,))

    outcomes = mapped(env, task, iter(range(60)), workers)
    assert len(outcomes) == 60
    for item, outcome in enumerate(outcomes):
        assert outcome.ok is (item % 3 == 0)
        if outcome.ok:
            assert outcome.value == [(ROWS,)]
        elif item % 3 == 1:
            assert (outcome.error_type, outcome.error_message) == (Boom, f"item {item}")
        else:
            assert outcome.error_type is forklite.SqliteError
            assert "not authorized" in outcome.error_message
    assert mapped(env, task, [], workers) == []


def test_a_value_is_a_value_whatever_it_is():
    env = Environment.loads(IMAGE)
    # Nothing, what is false, and an exception that was returned.
    returned = [None, False, 0, "", [], Boom("returned"), Boom, KeyboardInterrupt()]
    outcomes = mapped(env, lambda _episode, item: item, returned)
    for outcome, value in zip(outcomes, returned, strict=True):
        assert outcome.ok is True and outcome.value is value
        assert outcome.error_type is None and outcome.exception is None
        assert outcome.error_message is None and outcome.error_text is None
    assert repr(outcomes[0]) == "Outcome(value=None)"


def test_an_exception_is_told_by_its_type_its_message_and_its_text():
    env = Environment.loads(IMAGE)

    def task(_episode, item):
        try:
            raise KeyError(item)
        except KeyError as error:
            raise Boom("no such thing") from error

    (outcome,) = mapped(env, task, ["thing"])
    assert outcome.ok is False
    assert outcome.error_type is Boom and outcome.error_message == "no such thing"
    # The text of Python, the exception it came from and the lines among it.
    assert outcome.error_text.startswith("Traceback (most recent call last):\n")
    assert "KeyError: 'thing'\n" in outcome.error_text
    assert 'raise Boom("no such thing") from error\n' in outcome.error_text
    assert outcome.error_text.endswith("Boom: no such thing\n")
    # It has no value, and does not say `None` where a value is asked for.
    with pytest.raises(AttributeError, match="Boom: no such thing"):
        outcome.value
    assert outcome.exception is None
    assert repr(outcome) == "Outcome(error_type=Boom, error_message='no such thing')"
    for name in ("ok", "value", "error_type", "exception", "other"):
        with pytest.raises(AttributeError):
            setattr(outcome, name, None)


def test_an_exit_that_comes_of_the_words_of_an_exception_is_an_exit():
    class Leaves(Exception):
        def __str__(self):
            raise SystemExit(4)

    def task(_episode, _item):
        raise Leaves

    with pytest.raises(SystemExit) as ended:
        mapped(Environment.loads(IMAGE), task, [0])
    assert ended.value.code == 4 and ended.value.outcomes == [None]


def test_an_exception_that_cannot_say_what_it_is_is_an_outcome_too():
    class Mute(Exception):
        def __str__(self):
            raise Boom("no words")

    def task(_episode, item):
        if item == 1:
            raise Mute
        return item

    outcomes = mapped(Environment.loads(IMAGE), task, range(3))
    assert [outcome.ok for outcome in outcomes] == [True, False, True]
    assert outcomes[1].error_type is Mute and "str() failed" in outcomes[1].error_message
    assert "Mute" in outcomes[1].error_text


class Unnamed(type):
    """A class that does not say its name."""

    def __getattribute__(cls, name):
        if name in ("__name__", "__qualname__"):
            raise Boom("no name")
        return super().__getattribute__(name)


class Nameless(Exception, metaclass=Unnamed):
    pass


class Wordy(Nameless):
    """Its words are of a class of their own, and it has no other text."""

    class Words(str):
        def __format__(self, spec):
            raise Boom("no format")

    def __str__(self):
        return self.Words("words")


class Shut(ExceptionGroup):
    """Does not say what is in it."""

    @property
    def exceptions(self):
        raise Boom("shut")


class Lying(Exception):
    """Says it is a group."""

    __class__ = ExceptionGroup


class Faceless(Exception):
    @property
    def __class__(self):
        raise Boom("no class")


class Sealed(Exception):
    """Has something else where `BaseException` has what `map` asks for."""

    def refuse(self, *_args):
        raise Boom("sealed")

    with_traceback = refuse
    __cause__ = __context__ = property(refuse)


def told(call):
    """What `call` returned, and of what it raised the class and the values
    in its outcomes: Pytest fails on an error like those above."""

    def caught():
        try:
            return call(), None
        except BaseException as error:
            left = getattr(error, "outcomes", [])
            return None, (type(error), [one and one.value for one in left])

    return within(caught)


# By name, for the same reason.
ODD = {
    "nameless": lambda: Nameless("words"),
    "wordy": Wordy,
    "shut": lambda: Shut("words", [Boom("inside")]),
    "lying": lambda: Lying("words"),
    "faceless": lambda: Faceless("words"),
    "sealed": lambda: Sealed("words"),
}


@pytest.mark.parametrize("odd", ODD)
def test_no_class_of_an_exception_makes_it_more_than_the_outcome_of_its_item(odd):
    error = ODD[odd]()

    def task(_episode, item):
        if item == 1:
            raise error
        return item

    outcomes, raised = told(lambda: Environment.loads(IMAGE).map(task, range(3), 1))
    assert raised is None, "an ordinary failure stopped the calls"
    assert [outcome.ok for outcome in outcomes] == [True, False, True]
    failure = outcomes[1]
    assert failure.error_type is type(error) and error.__traceback__ is None
    assert type(failure.error_message) is str and failure.error_message.startswith("words")
    assert type(failure.error_text) is str and "words" in failure.error_text
    assert "words" in repr(failure)
    with pytest.raises(AttributeError, match="words"):
        failure.value


def test_an_exit_that_does_not_say_its_class_is_raised_with_the_outcomes():
    class Faceless(Halt):
        @property
        def __class__(self):
            raise Boom("no class")

    def task(_episode, item):
        if item == 1:
            raise Faceless
        return item

    _, raised = told(lambda: Environment.loads(IMAGE).map(task, range(3), 1))
    assert raised == (Faceless, [0, None])


def test_a_group_that_does_not_say_what_is_in_it_gathers_no_frames():
    env = tracing()
    inside = Boom("inside")

    def task(episode, item):
        writes(episode)
        try:
            raise inside
        except Boom:
            pass
        raise Shut("words", [inside])

    left, (outcomes, raised) = pages_left(env, lambda: told(lambda: env.map(task, range(5), 1)))
    assert raised is None and len(outcomes) == 5
    assert left == 0 and inside.__traceback__ is None


def test_an_outcome_can_be_written_with_the_type_of_its_value():
    assert get_origin(Outcome[int]) is Outcome and get_args(Outcome[int]) == (int,)


def test_an_outcome_can_be_pickled():
    outcomes = mapped(Environment.loads(IMAGE), lambda _episode, item: 6 // item, [3, 0])
    value, failure = pickle.loads(pickle.dumps(outcomes))
    assert value.ok and value.value == 2
    assert not failure.ok and failure.error_type is ZeroDivisionError
    assert failure.error_text == outcomes[1].error_text


# ---------------------------------------------------------------------------
# What an outcome keeps.


class Traced(Episode):
    """An episode a weak reference can be made to."""

    __slots__ = ("__weakref__",)


class Tracing(Environment):
    __slots__ = ("made", "made_on")

    def episode(self):
        self.made_on.append(threading.get_ident())
        made = Traced(self)
        self.made.append(weakref.ref(made))
        return made


def tracing(**options):
    env = Tracing(forklite.loads(IMAGE, policy="dml", **options))
    env.made, env.made_on = [], []
    return env


class Thing:
    """What a frame of a task holds, or an item."""


def live_pages(env):
    gc.collect()
    return env.database.stats()["live_pages"]


def test_an_outcome_keeps_no_episode_no_snapshot_no_exception_and_no_frame():
    env = tracing()
    before = live_pages(env)
    refs, turns = [], itertools.count()

    def task(episode, item):
        inside, error = Thing(), Boom("gone")
        refs.extend(weakref.ref(thing) for thing in (item, inside, error))
        episode.sql("UPDATE t SET pad = ?", ("z" * 5_000,))
        if next(turns) % 2:
            raise error
        return "kept"

    # The items are of the iterator and of `map`, and of nobody else.
    outcomes = mapped(env, task, (Thing() for _ in range(8)), workers=2)
    assert [outcome.ok for outcome in outcomes].count(True) == 4
    gc.collect()
    assert [ref() for ref in refs] == [None] * 24
    assert [ref() for ref in env.made] == [None] * 8
    assert live_pages(env) == before


def test_what_a_call_made_is_let_go_while_the_others_run():
    env = tracing()
    base = live_pages(env)
    seen = []

    def task(episode, item):
        # With one thread only this call has written. The episode of the
        # next item may be there, at the base.
        gc.collect()
        assert [ref() is None for ref in env.made[: item + 1]] == [True] * item + [False]
        assert live_pages(env) == base
        episode.sql("UPDATE t SET pad = ?", ("z" * 5_000,))
        if item % 2:
            raise Boom

    def save(outcome, item, index, episode):
        assert outcome.error_type in (None, Boom), outcome.error_text
        # The state is there for the hook to write, and goes after it.
        assert episode.checkpoint().query("SELECT sum(length(pad)) FROM t") == [(5_000 * ROWS,)]
        seen.append(index)

    mapped(env, task, range(6), workers=1, on_outcome=save)
    assert seen == list(range(6))


def test_the_episode_drawn_last_is_let_go_while_an_earlier_one_is_in_use():
    env = tracing()
    gone = threading.Event()
    refs = []

    def items():
        yield 0
        yield 1
        # Asked for a third, by the thread that drew the second.
        held(gone)

    def task(_episode, item):
        if item == 0:
            held(gone)

    def hook(_outcome, item, _index, episode):
        if item == 1:
            refs.append(weakref.ref(episode, lambda _: gone.set()))

    assert values(mapped(env, task, items(), 2, on_outcome=hook)) == [None, None]


def test_an_exception_is_kept_when_it_is_asked_for():
    env = tracing()
    raised = []

    def task(episode, item):
        if item:
            raised.append(Boom("asked for"))
            raise raised[-1]
        return episode.sql("DROP TABLE t")

    refused, boom = mapped(env, task, [0, 1], workers=1, keep_exceptions=True)
    # What the message does not say, and the frames with what they hold.
    assert refused.exception.code == sqlite3.SQLITE_AUTH
    assert boom.exception is raised[0]
    frames = inspect.getinnerframes(boom.exception.__traceback__)
    assert frames[-1].frame.f_locals["episode"] is env.made[1]()
    assert boom.error_type is Boom and boom.error_message == "asked for"
    (kept,) = mapped(env, lambda _episode, item: item, [None], keep_exceptions=True)
    assert kept.ok and kept.value is None and kept.exception is None


def pages_left(env, call):
    """The pages that `call` leaves alive, and what it returns, with the
    collector of cycles off: what goes only with it does not go."""
    before = live_pages(env)
    gc.disable()
    try:
        kept = call()
        return env.database.stats()["live_pages"] - before, kept
    finally:
        gc.enable()


def writes(episode):
    episode.sql("UPDATE t SET pad = ?", ("z" * 5_000,))


@pytest.mark.parametrize("workers", [1, 4])
def test_an_exception_that_many_calls_raise_does_not_gather_their_frames(workers):
    env = tracing()
    closed = Boom("closed")

    def task(episode, item):
        writes(episode)
        raise closed

    left, outcomes = pages_left(env, lambda: mapped(env, task, range(200), workers))
    assert left == 0 and [ref() for ref in env.made] == [None] * 200
    assert {(outcome.error_type, outcome.error_message) for outcome in outcomes} == {
        (Boom, "closed")
    }
    # No text has more than the lines of the calls that were under way.
    assert max(outcome.error_text.count("in task") for outcome in outcomes) <= workers
    # It loses its traceback, which is what held them.
    assert closed.__traceback__ is None


def raises_the_last(error):
    last = error
    raise last


def raises_from_the_last(error):
    try:
        raises_the_last(error)
    except Boom as caught:
        last = caught
    raise ValueError("again") from last


def raises_in_place_of_the_last(error):
    try:
        raises_the_last(error)
    except Boom as caught:
        last = caught
        raise ValueError(str(last))


def raises_a_group(error):
    try:
        raises_from_the_last(error)
    except ValueError as caught:
        last = caught
    raise ExceptionGroup("all", [ExceptionGroup("some", [last]), Boom("other")])


@pytest.mark.parametrize(
    "way",
    [raises_the_last, raises_from_the_last, raises_in_place_of_the_last, raises_a_group],
)
def test_an_exception_in_a_cycle_with_its_frame_goes_with_its_call(way):
    env = tracing()

    def task(episode, item):
        # In the frame of the episode, as a loop that tries again has it.
        writes(episode)
        last = None
        try:
            way(Boom(f"item {item}"))
        except Exception as error:
            last = error
        raise last

    left, outcomes = pages_left(env, lambda: mapped(env, task, range(20), 2))
    assert left == 0 and [ref() for ref in env.made] == [None] * 20
    # The text was made before the tracebacks went.
    for item, outcome in enumerate(outcomes):
        assert not outcome.ok and f"Boom: item {item}\n" in outcome.error_text
        assert "in raises_the_last" in outcome.error_text


def test_exceptions_that_came_of_each_other_are_an_outcome_like_any():
    def task(_episode, item):
        first, second = Boom("first"), Boom("second")
        first.__cause__, second.__cause__ = second, first
        raise first

    (outcome,) = mapped(Environment.loads(IMAGE), task, [0])
    assert (outcome.error_type, outcome.error_message) == (Boom, "first")


@pytest.mark.parametrize("where", ["items", "task", "wait"])
def test_what_map_raised_goes_with_the_last_name_for_it(where, monkeypatch):
    env = tracing()
    begun = threading.Event()

    class Raised(KeyboardInterrupt):
        """What a weak reference can be made to."""

    def items():
        yield 0
        if where == "items":
            held(begun)
            raise Raised

    def task(_episode, _item):
        begun.set()
        if where == "task":
            raise Raised

    class Waits(queue.SimpleQueue):
        """Interrupted once while it waits for the calls."""

        def get(self, *args, **options):
            if where == "wait" and options and not interrupted:
                interrupted.append(None)
                raise Raised
            return super().get(*args, **options)

    interrupted = []
    monkeypatch.setattr("forklite.env.SimpleQueue", Waits)

    def call():
        # Its traceback has the frames of `map`, which had every outcome.
        gc.disable()
        try:
            env.map(task, items(), 1)
        except Raised as error:
            return weakref.ref(error)
        finally:
            left.append(None)

    left = []
    gc.collect()
    try:
        assert within(call)() is None and left
    finally:
        gc.enable()


class Unmade(Environment):
    """Makes one episode and no second."""

    def episode(self):
        if hasattr(self, "made"):
            raise Boom("no episode")
        self.made = True
        return super().episode()


class Asks(threading.Event):
    """A cancel that fails when it is asked for the `last` time."""

    def __init__(self, last):
        super().__init__()
        self.left = itertools.count(1 - last)

    def is_set(self):
        if next(self.left) == 0:
            raise Boom("the cancel")
        return super().is_set()


WAYS_OUT = {
    "return": None,
    "no items": None,
    "failures": None,
    "cancel": None,
    "items": Boom,
    "episode": Boom,
    "hook": Boom,
    "hook exit": Halt,
    "task exit": Halt,
    "cancel fails at once": Boom,
    "cancel fails": Boom,
    "interrupt": KeyboardInterrupt,
    "no starter": RuntimeError,
    "no thread": RuntimeError,
    "sent": Sent,
}


@pytest.mark.parametrize("way", WAYS_OUT)
def test_what_map_was_given_goes_with_it_without_the_collector(way, monkeypatch):
    send = ctypes.pythonapi.PyThreadState_SetAsyncExc
    done, called, let_go = [], [], queue.SimpleQueue()

    class Queue(queue.SimpleQueue):
        def get(self, *args, **options):
            if way == "interrupt" and options and threading.get_ident() == done[0]:
                if len(done) == 1:
                    done.append(None)
                    raise KeyboardInterrupt
            return super().get(*args, **options)

        def put(self, token):
            super().put(token)
            if way == "sent" and called == [threading.get_ident()]:
                # Its call is over: this comes to `map`.
                called.append(None)
                send(ctypes.c_ulong(called[0]), ctypes.py_object(Sent))

    def refuse(*_args):
        raise RuntimeError("can't start new thread")

    def call():
        kept = Thing()

        def task(_episode, item):
            if way == "task exit" and item == 2:
                raise Halt
            if way == "failures":
                raise Boom
            return item

        def hook(_outcome, item, _index, _episode, kept=kept):
            if way.startswith("hook") and item == 2:
                raise WAYS_OUT[way]
            if way == "cancel":
                cancel.set()
            if not called:
                called.append(threading.get_ident())

        def items():
            yield from range(0 if way == "no items" else 6)
            if way == "items":
                raise Boom

        refs.extend(weakref.ref(one, let_go.put) for one in (task, hook, kept))
        done.append(threading.get_ident())
        cancel = Asks({"cancel fails at once": 1, "cancel fails": 4}.get(way, 0))
        env = (Unmade if way == "episode" else Environment).loads(IMAGE)
        if way == "no starter":
            monkeypatch.setattr("forklite.env.start_new_thread", refuse)
        if way == "no thread":
            monkeypatch.setattr(threading.Thread, "start", refuse)
        try:
            # One thread for what is sent: Python 3.11 may give it to one that
            # this one is starting.
            workers = 1 if way == "sent" else 2
            env.map(task, items(), workers, on_outcome=hook, cancel=cancel)
        except (Boom, Halt, KeyboardInterrupt, RuntimeError, Sent) as error:
            assert error.outcomes is not None
            return type(error)
        finally:
            monkeypatch.undo()

    refs = []
    monkeypatch.setattr("forklite.env.SimpleQueue", Queue)
    gc.collect()
    gc.disable()
    try:
        assert within(call) is WAYS_OUT[way]
        # A thread that said it is over has a few steps left to its end.
        for _ in refs:
            let_go.get(timeout=1)
    except queue.Empty:
        pytest.fail(f"{[ref() for ref in refs]} wait for the collector")
    finally:
        gc.enable()


def test_an_outcome_with_its_exception_keeps_no_other_outcome():
    env = tracing()

    def task(episode, item):
        writes(episode)
        raise Boom(item)

    def call():
        return mapped(env, task, range(50), 2, keep_exceptions=True)[20]

    _, outcome = pages_left(env, call)
    assert outcome.exception.args == (20,)
    alive = [index for index, ref in enumerate(env.made) if ref() is not None]
    # The frames are those of its own call.
    assert alive == [20]


# ---------------------------------------------------------------------------
# The items, the episodes and the threads.


@pytest.mark.parametrize("held_in", ["task", "hook"])
@pytest.mark.parametrize(("workers", "threads"), [(1, 1), (3, 3), (None, 2)])
def test_twice_as_many_items_as_threads_are_drawn_and_not_over(workers, threads, held_in):
    env = Environment.loads(IMAGE, pool_size=2)
    most, count = 2 * threads, 200
    full, too_many = threading.Event(), threading.Event()
    over, waited = [], []

    def items():
        for item in range(count):
            # `over` has a call before `map` counts it, so what this finds
            # is never less than what `map` may draw.
            if item - len(over) >= most:
                too_many.set()
            if item == most - 1:
                full.set()
            yield item

    def hold(where, item):
        # The first call on each thread is under way until as many items as
        # may be are drawn, and a moment more, for one too many to come.
        if where == held_in and item < threads:
            held(full)
            waited.append(too_many.wait(0.3))

    def task(_episode, item):
        hold("task", item)
        return item

    def hook(_outcome, item, _index, _episode):
        hold("hook", item)
        over.append(item)

    assert values(mapped(env, task, items(), workers, on_outcome=hook)) == list(range(count))
    assert waited == [False] * threads and not too_many.is_set()


@pytest.mark.parametrize("slow", [0, 7])
def test_a_slow_item_does_not_hold_the_items_after_it(slow):
    env = Environment.loads(IMAGE)
    count = 200
    others = threading.Event()
    over = []

    def task(_episode, item):
        if item == slow:
            held(others)
        return item

    def hook(_outcome, item, _index, _episode):
        over.append(item)
        if len(over) == count - 1:
            others.set()

    # Every other call ends while that one is under way.
    outcomes = mapped(env, task, iter(range(count)), 2, on_outcome=hook)
    assert values(outcomes) == list(range(count))
    assert over[-1] == slow


def test_an_item_is_let_go_before_another_is_drawn_in_its_place():
    env = Environment.loads(IMAGE)
    third = threading.Event()
    refs, early = [], []

    def going(_ref):
        # On the thread that lets it go, which waits here a moment.
        early.append(third.wait(0.3))

    def items():
        for item in range(4):
            if item == 2:
                third.set()
            thing = Thing()
            if item == 0:
                refs.append(weakref.ref(thing, going))
            yield thing
            del thing

    # With one thread two items are drawn and not over at most.
    values(mapped(env, lambda _episode, _item: None, items(), 1))
    assert early == [False]


def test_nothing_but_the_outcomes_grows_with_the_items(monkeypatch):
    env = tracing()
    others, drawn = threading.Event(), threading.Event()
    threads, count = 2, 400
    lock = threading.Lock()
    alive, most_alive, over = [0], [], []

    def gone(_ref):
        with lock:
            alive[0] -= 1

    refs = []

    def items():
        for _ in range(count):
            drawn.set()
            with lock:
                # Items, and the episodes made for them.
                most_alive.append((alive[0], sum(ref() is not None for ref in env.made)))
                alive[0] += 1
            thing = Thing()
            refs.append(weakref.ref(thing, gone))
            yield thing
            del thing

    def task(episode, _item):
        episode.sql("UPDATE t SET pad = 'q'")
        # The first call is under way until every other is over.
        if episode is env.made[0]():
            held(others)
        elif len(over) % 2:
            raise Boom

    def hook(_outcome, _item, _index, _episode):
        with lock:
            over.append(None)
            if len(over) == count - 1:
                others.set()

    class Queue(queue.SimpleQueue):
        """Holds a thread where its call is over for `map`, until an item is
        drawn in the place of the one it had."""

        def put(self, token):
            drawn.clear()
            super().put(token)
            if token is None:
                drawn.wait(0.02)

    monkeypatch.setattr("forklite.env.SimpleQueue", Queue)
    outcomes = mapped(env, task, items(), threads, on_outcome=hook)
    assert len(outcomes) == count and outcomes[0].ok, outcomes[0]
    # Before an item is drawn there is room for it.
    assert max(items for items, _ in most_alive) < 2 * threads
    assert max(episodes for _, episodes in most_alive) < 2 * threads


def test_there_are_as_many_threads_as_run_has():
    env = Environment.loads(IMAGE, pool_size=3)

    def meet(parties, workers, wait):
        barrier = threading.Barrier(parties, timeout=wait)

        def task(_episode, _item):
            barrier.wait()
            return threading.get_ident()

        return mapped(env, task, range(parties), workers)

    for workers, threads in ((None, 3), (5, 5), (1, 1)):
        assert len(set(values(meet(threads, workers, HELD)))) == threads
        one_more = meet(threads + 1, workers, 0.5)
        assert {outcome.error_type for outcome in one_more} == {threading.BrokenBarrierError}
    env = Environment.loads(IMAGE, pool_size=0)
    assert len(set(values(meet(1, None, HELD)))) == 1
    assert not any(outcome.ok for outcome in meet(2, None, 0.5))


def test_an_item_has_its_place_before_the_next_is_taken(monkeypatch):
    env = Environment.loads(IMAGE)
    later, never = threading.Event(), threading.Event()
    caller, first, places, held_at_the_end = [], [], [], []

    class Asked(threading.Event):
        """Notes the thread that took the first item: it looks at this."""

        def is_set(self):
            if not first and threading.get_ident() not in caller:
                first.append(threading.get_ident())
            return False

    def trace(frame, _event, _arg):
        if frame.f_code.co_filename != forklite.env.__file__:
            return None
        if frame.f_code.co_name == "work":
            # The others go on between the steps that tell of the end.
            held_at_the_end.append(frame)
            never.wait(0.005)
        elif first == [threading.get_ident()]:
            # Wherever that thread can be passed by the call of the second
            # item, it is.
            later.wait(0.1)
        return trace

    def task(_episode, item):
        if item == 1:
            later.set()
        return item

    def hook(outcome, item, index, _episode):
        places.append((outcome.value, item, index))

    def call():
        caller.append(threading.get_ident())
        # For the threads that start from here on.
        tracer = threading.gettrace()
        threading.settrace(trace)
        try:
            return env.map(task, range(4), 2, on_outcome=hook, cancel=Asked())
        finally:
            threading.settrace(tracer)

    # The calling thread is told of the end, and does not find it out.
    monkeypatch.setattr("forklite.env._MOMENT", 3 * WAIT)
    assert values(within(call)) == [0, 1, 2, 3]
    assert later.is_set() and sorted(places) == [(item, item, item) for item in range(4)]
    assert held_at_the_end, "no function of `map` has this name"


def test_the_threads_are_threads_like_any_and_none_is_left():
    env = Environment.loads(IMAGE)
    barrier = threading.Barrier(3, timeout=HELD)
    seen, kinds = set(), set()

    def task(_episode, _item):
        # A task that logs a line asks for its thread too.
        kinds.add(type(threading.current_thread()))
        seen.update(set(threading.enumerate()) - before)
        barrier.wait()

    def call():
        before.update(threading.enumerate())
        for _ in range(20):
            values(env.map(task, range(3), 3))
        return set(threading.enumerate()) - before

    before = set()
    seen |= within(call)
    # Python makes an object of another class for a thread it did not start,
    # and before Python 3.13 keeps it for good.
    assert {type(thread) for thread in seen} == kinds == {threading.Thread}
    assert len(seen) == 60
    for thread in seen:
        thread.join(HELD)
    assert not set(threading.enumerate()) & seen


def test_the_threads_are_daemons_when_those_of_run_are():
    # In a process of its own: one that is no daemon and hangs would hold the
    # tests at their end.
    body = """
    import sqlite3, threading
    from forklite.env import Environment

    conn = sqlite3.connect(":memory:")
    conn.execute("CREATE TABLE t(a)")
    env = Environment.loads(conn.serialize())
    barrier = threading.Barrier(2, timeout=5)

    def task(episode, item=None):
        barrier.wait()
        return threading.current_thread().daemon, threading.Thread().daemon

    def calls():
        run = env.run(task, 2, 2)
        print(run, [outcome.value for outcome in env.map(task, range(2), 2)] == run)

    for daemon in (False, True):
        thread = threading.Thread(target=calls, daemon=daemon)
        thread.start()
        thread.join()
    """
    done = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(body)],
        capture_output=True,
        text=True,
        timeout=3 * WAIT,
    )
    plain, daemon = [(False, False)] * 2, [(True, True)] * 2
    assert (done.returncode, done.stdout) == (0, f"{plain} True\n{daemon} True\n"), done.stderr


@pytest.mark.parametrize("started", [None, 0, 1])
def test_a_thread_that_cannot_be_started_is_an_error_that_is_raised(started, monkeypatch):
    env = Environment.loads(IMAGE)
    calls = []

    def refuse(*_args):
        raise RuntimeError("can't start new thread")

    def start(thread, start=threading.Thread.start):
        if len(begun) == started:
            refuse()
        begun.append(thread)
        start(thread)

    def call():
        # The thread this is called on has been started.
        if started is None:
            monkeypatch.setattr("forklite.env.start_new_thread", refuse)
        else:
            monkeypatch.setattr(threading.Thread, "start", start)
        try:
            return env.map(lambda _episode, item: calls.append(item), range(1_000_000), 3)
        finally:
            monkeypatch.undo()

    begun = []
    with pytest.raises(RuntimeError, match="can't start new thread") as failed:
        within(call)
    assert len(failed.value.outcomes) == len(calls) < 1_000_000
    for thread in begun:
        thread.join(HELD)
        assert not thread.is_alive()


def test_each_call_has_a_new_episode_that_the_environment_made():
    env = tracing()
    kept = {}

    def task(episode, item):
        kept[item] = episode
        assert episode.checkpoint().same_as(env.base)
        episode.sql("DELETE FROM t WHERE id <= ?", (item,))
        return episode.sql(COUNT)

    caller = []

    def call():
        caller.append(threading.get_ident())
        return env.map(task, iter(range(12)), 4)

    assert values(within(call)) == [[(ROWS - item,)] for item in range(12)]
    # In the order of the items, on the thread that called `map`.
    assert [ref() for ref in env.made] == [kept[item] for item in range(12)]
    assert set(env.made_on) == set(caller)
    assert env.database.head.same_as(env.base)


# ---------------------------------------------------------------------------
# What stops the calls.


def stopping(env, begun, stop, where):
    """Runs `begun` calls that are all under way when `stop` raises, `where`
    it is told, and returns the error `map` raised.

    The calls that did not raise hold on until `map` has returned, which it
    must not, and end after a moment. Then no other call may have begun."""
    returned, stopped = threading.Event(), threading.Event()
    barrier = threading.Barrier(begun, timeout=HELD)
    all_begun = threading.Event()
    calls, ended, early = [], [], []

    def raises():
        stopped.set()
        stop()

    def task(_episode, item):
        calls.append(item)
        barrier.wait()
        all_begun.set()
        if where == "task" and item == 1:
            raises()
        if where == "hook" and item == 1:
            return item
        held(stopped)
        early.append(returned.wait(0.3))
        ended.append(item)
        return item

    def hook(_outcome, item, _index, _episode):
        if where == "hook" and item == 1:
            raises()

    def items():
        yield from range(begun)
        if where == "items":
            held(all_begun)
            raises()
        # There is room for as many again: drawn or not, no call of them
        # begins.
        yield from range(begun, 100)

    def call():
        try:
            return env.map(task, items(), begun, on_outcome=hook)
        finally:
            returned.set()

    with pytest.raises(BaseException) as failed:
        within(call)
    assert sorted(calls) == list(range(begun)), failed.value
    assert early == [False] * (begun - (where != "items")), "raised before the calls were over"
    assert sorted(ended) == [item for item in range(begun) if where == "items" or item != 1]
    return failed.value


@pytest.mark.parametrize("kind", [Boom, Halt, KeyboardInterrupt])
def test_an_error_of_the_iterator_is_raised_with_the_outcomes_so_far(kind):
    error = kind("the items")

    def stop():
        raise error

    assert stopping(Environment.loads(IMAGE), 3, stop, "items") is error
    assert values(error.outcomes) == [0, 1, 2]


@pytest.mark.parametrize("kind", [KeyboardInterrupt, SystemExit, GeneratorExit, Halt])
def test_what_is_not_an_exception_is_raised_and_not_an_outcome(kind):
    error = kind("the task")

    def stop():
        raise error

    assert stopping(Environment.loads(IMAGE), 3, stop, "task") is error
    # The item has no outcome, and those after it are not left out for that.
    assert len(error.outcomes) == 3 and error.outcomes[1] is None
    assert values(error.outcomes[::2]) == [0, 2]


@pytest.mark.parametrize("kind", [Boom, Halt])
def test_an_error_of_the_hook_stops_the_calls_and_is_raised(kind):
    error = kind("the hook")

    def stop():
        raise error

    assert stopping(Environment.loads(IMAGE), 3, stop, "hook") is error
    # The call was over before the hook, and its outcome is there.
    assert values(error.outcomes) == [0, 1, 2]


def test_an_error_of_an_episode_that_is_not_made_is_raised():
    class Few(Environment):
        __slots__ = ("left",)

        def episode(self):
            self.left -= 1
            if self.left < 0:
                held(third)
                raise Boom("no more")
            return super().episode()

    def task(_episode, item):
        if item == 2:
            third.set()
        return item

    third = threading.Event()
    env = Few(forklite.loads(IMAGE))
    env.left = 3
    with pytest.raises(Boom, match="no more") as failed:
        mapped(env, task, range(10), workers=1)
    assert values(failed.value.outcomes) == [0, 1, 2]


def test_an_episode_that_ends_an_iteration_does_not_end_the_items():
    class Ends(Environment):
        __slots__ = ()

        def episode(self):
            return next(iter([]))

    with pytest.raises(StopIteration) as failed:
        mapped(Ends(DATABASE), lambda _episode, item: item, range(3))
    assert failed.value.outcomes == []


def test_of_two_errors_the_one_that_is_not_an_exception_is_raised():
    env = Environment.loads(IMAGE)
    begun, failed = threading.Event(), threading.Event()

    def task(_episode, _item):
        begun.set()
        held(failed)
        raise SystemExit(3)

    def items():
        yield 0
        held(begun)
        failed.set()
        raise Boom

    with pytest.raises(SystemExit) as ended:
        mapped(env, task, items(), workers=1)
    assert ended.value.code == 3 and ended.value.outcomes == [None]


class Noted(threading.Event):
    """A cancel that says when the thread in `first`, whose call failed, looks
    at it again, for the item that is ready: its error has been taken note of
    by then."""

    def __init__(self, first, noted):
        super().__init__()
        self.first, self.noted = first, noted

    def is_set(self):
        if self.first == [threading.get_ident()]:
            self.noted.set()
        return False


def test_the_hook_is_called_for_a_call_that_ends_after_an_error():
    under_way = threading.Barrier(2, timeout=HELD)
    drawn, noted = threading.Event(), threading.Event()
    first, hooked = [], []

    def items():
        yield from range(3)
        drawn.set()

    def task(_episode, item):
        under_way.wait()
        held(noted if item else drawn)
        return item

    def hook(outcome, item, _index, _episode):
        hooked.append((item, outcome.value))
        if item == 0:
            first.append(threading.get_ident())
            raise Boom

    env = Environment.loads(IMAGE)
    with pytest.raises(Boom) as failed:
        mapped(env, task, items(), 2, on_outcome=hook, cancel=Noted(first, noted))
    assert values(failed.value.outcomes) == [0, 1] and hooked == [(0, 0), (1, 1)]


@pytest.mark.parametrize("kind", [Boom, Halt])
def test_of_two_errors_of_one_kind_the_first_is_raised(kind):
    env = Environment.loads(IMAGE)
    under_way = threading.Barrier(2, timeout=HELD)
    drawn, noted = threading.Event(), threading.Event()
    first = []

    def items():
        yield from range(3)
        drawn.set()

    def hook(_outcome, item, _index, _episode):
        under_way.wait()
        held(drawn)
        if item == 0:
            first.append(threading.get_ident())
            raise kind("the first")
        held(noted)
        raise kind("the second")

    cancel = Noted(first, noted)
    with pytest.raises(kind, match="the first"):
        mapped(env, lambda _episode, item: item, items(), 2, on_outcome=hook, cancel=cancel)


def test_what_was_ready_goes_when_the_calls_stop():
    env = tracing()
    ready = threading.Event()
    under_way = threading.Barrier(2, timeout=HELD)
    refs = []

    def items():
        for _ in range(3):
            thing = Thing()
            refs.append(weakref.ref(thing))
            yield thing
            del thing
        # The third is drawn, and both threads have a call.
        ready.set()

    def task(_episode, _item):
        under_way.wait()
        held(ready)
        raise Halt

    with pytest.raises(Halt) as failed:
        mapped(env, task, items(), 2)
    assert len(failed.value.outcomes) == 2
    gc.collect()
    assert refs[2]() is None and env.made[2]() is None


def test_what_ended_after_the_item_that_stops_the_calls_is_not_left_out():
    env = Environment.loads(IMAGE)
    others = threading.Event()

    def task(_episode, item):
        if item == 0:
            held(others)
            raise SystemExit
        return item

    def hook(_outcome, item, _index, _episode):
        if item == 50:
            others.set()

    with pytest.raises(SystemExit) as ended:
        mapped(env, task, range(100_000), 2, on_outcome=hook)
    first, *rest = ended.value.outcomes
    assert first is None and 50 <= len(rest) < 99_999
    assert values(rest) == list(range(1, len(rest) + 1))


@pytest.mark.parametrize("kind", [Boom, Halt])
@pytest.mark.parametrize(("at", "workers"), [(1, 1), (3, 1), (1, 3), (3, 3)])
def test_an_error_of_the_cancel_stops_the_calls_and_is_raised(at, workers, kind):
    error = kind("the cancel")
    caller, calls = [], []
    asked = itertools.count(1)

    class Broken(threading.Event):
        def is_set(self):
            # The threads ask one at a time. Which of them is the third is
            # not certain: it may be the first of them or another.
            if threading.get_ident() not in caller and next(asked) == at:
                raise error
            return False

    def call():
        caller.append(threading.get_ident())
        return env.map(
            lambda _episode, item: calls.append(item), range(100_000), workers, cancel=Broken()
        )

    env = Environment.loads(IMAGE)
    with pytest.raises(kind) as failed:
        within(call)
    assert failed.value is error
    # Each item before it has its outcome, and no call began after.
    assert sorted(calls) == list(range(at - 1))
    assert values(error.outcomes) == [None] * (at - 1)


def test_an_error_of_the_cancel_on_the_calling_thread_is_raised_too():
    error = Boom("the cancel")

    class Broken(threading.Event):
        def is_set(self):
            raise error

    with pytest.raises(Boom) as failed:
        mapped(Environment.loads(IMAGE), lambda _episode, item: item, range(3), cancel=Broken())
    assert failed.value is error and error.outcomes == []


@pytest.mark.parametrize("which", [0, 1])
def test_a_thread_that_fails_in_a_way_nobody_thought_of_ends_the_calls(which, monkeypatch):
    error = Boom("nobody thought of")
    under_way = threading.Barrier(2, timeout=HELD)
    failed, returned = threading.Event(), threading.Event()
    failing, calls, early = [], [], []

    class Queue(queue.SimpleQueue):
        """Fails once, when the thread that had that item lets go of it."""

        def put(self, token):
            if failing == [threading.get_ident()] and not failed.is_set():
                failed.set()
                raise error
            super().put(token)

    def task(_episode, item):
        calls.append(item)
        if item < 2:
            under_way.wait()
            if item == which:
                failing.append(threading.get_ident())
            else:
                # Under way when the other thread is gone.
                held(failed)
                early.append(returned.wait(0.3))
        return item

    def call():
        try:
            return env.map(task, range(100_000), 2)
        finally:
            returned.set()

    env = Environment.loads(IMAGE)
    monkeypatch.setattr("forklite.env.SimpleQueue", Queue)
    with pytest.raises(Boom) as ended:
        within(call)
    assert ended.value is error and early == [False]
    assert values(error.outcomes) == sorted(calls) == list(range(len(calls)))
    assert len(calls) < 100_000


def test_a_thread_that_loses_its_item_gives_its_place_to_no_other(monkeypatch):
    """The calls stop before another thread takes the next item."""
    error = Boom("lost")
    later, failed = threading.Event(), threading.Event()
    ended_late = []

    class Queue(queue.SimpleQueue):
        """Loses the second item as a thread takes it."""

        def get(self, *args, **options):
            token = super().get(*args, **options)
            if type(token) is tuple and token[0] == 1:
                failed.set()
                raise error
            return token

    def trace(frame, event, _arg):
        if frame.f_code.co_filename != forklite.env.__file__:
            return None
        if event == "exception" and frame.f_code.co_name == "work":
            # Out of its turn, and not yet where it says what ended it.
            ended_late.append(later.wait(0.3))
        return trace

    def task(_episode, item):
        if item == 0:
            held(failed)
        else:
            later.set()
        return item

    def call():
        tracer = threading.gettrace()
        threading.settrace(trace)
        try:
            return env.map(task, range(4), 2)
        finally:
            threading.settrace(tracer)

    env = Environment.loads(IMAGE)
    monkeypatch.setattr("forklite.env.SimpleQueue", Queue)
    with pytest.raises(Boom) as ended:
        within(call)
    assert ended.value is error and values(error.outcomes) == [0]
    assert ended_late == [False]


@pytest.mark.parametrize("before", [True, False])
def test_a_thread_that_fails_as_it_says_it_began_is_waited_for_once(before, monkeypatch):
    """It is counted by itself and by what started it, and is one."""
    under_way, failed, returned = events(3)
    first, early = [], []

    class Queue(queue.SimpleQueue):
        """Fails when the second thread says, with its first token, that it
        began: before it is told, or after."""

        def put(self, token):
            thread = threading.current_thread()
            if token is None and first and thread not in first and not failed.is_set():
                if not before:
                    super().put(token)
                failed.set()
                raise Boom
            super().put(token)

    def task(_episode, item):
        held(failed)
        early.append(returned.wait(0.3))
        return item

    class Asked(threading.Event):
        def is_set(self):
            if threading.current_thread() is not caller[0] and not first:
                first.append(threading.current_thread())
            return False

    caller = []

    def call():
        caller.append(threading.current_thread())
        try:
            return Environment.loads(IMAGE).map(task, range(9), 2, cancel=Asked())
        finally:
            returned.set()

    monkeypatch.setattr("forklite.env.SimpleQueue", Queue)
    with pytest.raises(Boom) as ended:
        within(call)
    assert early == [False] and values(ended.value.outcomes) == [0]


@pytest.mark.parametrize("lost", [{1}, {2}, {1, 2, 3}])
def test_a_start_that_came_to_nothing_is_made_again(lost, monkeypatch):
    # An exception can be sent to the thread that starts one, before its first
    # step.
    asked = itertools.count(1)
    both = threading.Barrier(2, timeout=HELD)

    def start(*args, start=_thread.start_new_thread):
        if next(asked) not in lost:
            start(*args)

    monkeypatch.setattr("forklite.env.start_new_thread", start)
    outcomes = mapped(Environment.loads(IMAGE), lambda _episode, item: both.wait() and item, [0] * 4, 2)
    assert values(outcomes) == [0] * 4


class Late(queue.SimpleQueue):
    """That of Python 3.11 and 3.12 at its worst, on any version.

    There a `get` with a timeout waits without end if its time was over as it
    began, unless one before it found the queue empty and nothing was put in
    since. Here the time always is."""

    def __init__(self):
        super().__init__()
        self.found_empty = False

    def put(self, token):
        self.found_empty = False
        super().put(token)

    def get(self, block=True, timeout=None):
        if timeout and not self.found_empty:
            timeout = None
        try:
            return super().get(block, timeout)
        except queue.Empty:
            self.found_empty = True
            raise


def test_the_caller_looks_up_though_the_time_was_over_as_its_wait_began(monkeypatch):
    looked = threading.Event()
    asked = itertools.count(1)
    caller = []

    class Asked(threading.Event):
        def is_set(self):
            # Before each of the two items there is room for, and before the
            # first wait. After that only if a wait came to its end.
            if threading.get_ident() in caller and next(asked) == 4:
                looked.set()
            return False

    def task(_episode, item):
        held(looked)
        return item

    def call():
        caller.append(threading.get_ident())
        return Environment.loads(IMAGE).map(task, range(3), 1, cancel=Asked())

    monkeypatch.setattr("forklite.env.SimpleQueue", Late)
    assert values(within(call)) == [0, 1, 2]


def test_a_thread_that_ends_untold_is_found_though_the_time_was_over(monkeypatch):
    def call():
        # The threads of `map` do nothing, and end while they are waited for.
        monkeypatch.setattr(threading.Thread, "run", lambda _thread: never.wait(0.2))
        try:
            return Environment.loads(IMAGE).map(lambda _episode, item: item, range(3), 1)
        finally:
            monkeypatch.undo()

    never = threading.Event()
    monkeypatch.setattr("forklite.env.SimpleQueue", Late)
    with pytest.raises(RuntimeError, match="ended as it began") as failed:
        within(call)
    assert failed.value.outcomes == []


def test_a_start_that_is_slow_starts_one_thread(monkeypatch):
    slow, ended = threading.Event(), queue.SimpleQueue()
    asked, seen = [], set()

    def start(function, args, start=_thread.start_new_thread):
        asked.append(args)
        first = len(asked) == 1

        def later():
            if first:
                held(slow)
            function(*args)
            ended.put(None)

        start(later, ())

    def task(_episode, item):
        seen.add(threading.current_thread())
        if item == 0:
            # The slow one goes on now, and all that start one end.
            slow.set()
            for _ in asked:
                ended.get(timeout=HELD)
        return item

    monkeypatch.setattr("forklite.env._MOMENT", 0.01)
    monkeypatch.setattr("forklite.env.start_new_thread", start)
    assert values(mapped(Environment.loads(IMAGE), task, range(9), 1)) == list(range(9))
    assert len(asked) >= 2 and len(seen) == 1


def test_few_items_start_few_threads(monkeypatch):
    started = []

    def start(thread, start=threading.Thread.start):
        started.append(thread)
        start(thread)

    def call():
        monkeypatch.setattr(threading.Thread, "start", start)
        try:
            return env.map(lambda _episode, item: item, range(count), 64)
        finally:
            monkeypatch.undo()

    env = Environment.loads(IMAGE)
    for count in (0, 1, 3):
        started.clear()
        assert values(within(call)) == list(range(count))
        assert len(started) <= (count + 1 if count else 0)


def test_an_error_that_takes_no_attribute_is_raised_all_the_same():
    class Closed(Exception):
        def __setattr__(self, name, value):
            raise TypeError("closed")

    begun = threading.Event()

    def items():
        yield 1
        held(begun)
        raise Closed("as it is")

    def task(_episode, item):
        begun.set()
        return item

    with pytest.raises(Closed, match="as it is") as failed:
        mapped(Environment.loads(IMAGE), task, items(), 1)
    assert values(failed.value.outcomes) == [1]


def test_an_interrupt_of_the_calling_thread_stops_the_calls():
    # The interrupt goes to the main thread, so `map` is called there, in a
    # process of its own that is ended if it does not end.
    body = """
    import _thread, sqlite3, threading
    from forklite.env import Environment

    conn = sqlite3.connect(":memory:")
    conn.execute("CREATE TABLE t(a)")
    env = Environment.loads(conn.serialize())
    begun = threading.Barrier(2, timeout=5)
    never = threading.Event()
    calls, ended = [], []

    def task(episode, item):
        calls.append(item)
        if item < 2:
            begun.wait()
            if item == 0:
                _thread.interrupt_main()
            else:
                # Under way while the main thread takes the interrupt.
                never.wait(0.5)
            ended.append(item)
        return item

    try:
        env.map(task, range(100_000), 2)
    except KeyboardInterrupt as error:
        assert sorted(ended) == [0, 1], ended
        assert len(calls) < 100_000, "every call was made"
        values = [outcome.value for outcome in error.outcomes]
        assert values == list(range(len(calls))), (values, calls)
        print("interrupted")
    """
    done = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(body)],
        capture_output=True,
        text=True,
        timeout=3 * WAIT,
    )
    assert (done.returncode, done.stdout) == (0, "interrupted\n"), done.stdout + done.stderr


def test_every_interrupt_waits_for_the_calls_and_leaves_with_the_outcomes():
    body = """
    import _thread, sqlite3, threading
    from forklite.env import Environment

    conn = sqlite3.connect(":memory:")
    conn.execute("CREATE TABLE t(a)")
    env = Environment.loads(conn.serialize())
    begun = threading.Barrier(3, timeout=5)
    never = threading.Event()
    ended = []

    def task(episode, item):
        begun.wait()
        # One after another, each while a later call is under way.
        never.wait(0.3 * (item + 1))
        _thread.interrupt_main()
        never.wait(0.1)
        ended.append(item)
        return item

    try:
        env.map(task, range(3), 3)
    except KeyboardInterrupt as error:
        assert ended == [0, 1, 2], ended
        assert [outcome.value for outcome in error.outcomes] == [0, 1, 2]
        print("interrupted")
    """
    done = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(body)],
        capture_output=True,
        text=True,
        timeout=3 * WAIT,
    )
    assert (done.returncode, done.stdout) == (0, "interrupted\n"), done.stdout + done.stderr


class Interrupted(Environment):
    """A `map` of four items whose calling thread is interrupted. It is the
    environment and the iterator too, to have an error of each.

    Python takes an interrupt when a call returns, when a function begins and
    when a loop goes round. One is raised at the first such place the calling
    thread comes to, in `map` or in Python code that `map` calls, or at the
    second, and so on: at `place`, and at the `more` places it comes to after
    that. With `after` the places are those that come after an ordinary error
    of the iterator, of the hook or of `episode()`.

    The first call on each thread is under way until `map` leaves, or the
    calling thread waits after the interrupt, or waits twice without one. So a
    `map` that leaves too early does so with calls under way, always, and
    `early` says that the interrupt came while the other items were ready.
    """

    def __init__(self, place, workers=2, after=None, more=0):
        super().__init__(DATABASE)
        self.wanted = range(place, place + 1 + more)
        self.workers, self.after = workers, after
        self.failed, self.early = after is None, after is not None
        self.places = self.raised = self.waits = self.drawn = 0
        self.begun, self.over, self.under_way = [], [], None
        self.all_begun, self.go = threading.Event(), threading.Event()
        self.takes, self.others = {}, set()

    def fail(self, where):
        if self.after == where:
            held(self.all_begun)
            self.failed = True
            raise Boom(where)

    def __iter__(self):
        return self

    def __next__(self):
        if self.drawn == 3:
            self.fail("items")
        if self.drawn == 4:
            raise StopIteration
        self.drawn += 1
        return self.drawn - 1

    def episode(self):
        if self.drawn == 4:
            self.fail("episode")
        return super().episode()

    def task(self, _episode, item):
        self.begun.append(item)
        if len(self.begun) == self.workers:
            self.all_begun.set()
        try:
            if self.after != "hook" or item != 1:
                held(self.go)
        finally:
            # Over too if that wait ran out: the outcome says so, and `map`
            # did not leave before it.
            self.over.append(item)
        return item

    def hook(self, _outcome, item, _index, _episode):
        if item == 1:
            self.fail("hook")

    def trace(self, frame, event, _arg):
        if frame.f_code.co_name == "_remove":
            # Of a weak reference to a thread that went. What is raised there
            # is printed and goes nowhere.
            return None
        frame.f_trace_opcodes = True
        if event == "call":
            self.takes[frame] = True
        if event == "opcode":
            # Before a step: what counts is the one that was made.
            if self.takes.get(frame) and self.failed:
                self.places += 1
                if self.places in self.wanted:
                    self.raised += 1
                    self.early = self.early or not self.go.is_set()
                    self.takes.clear()
                    raise KeyboardInterrupt
            step = dis.opname[frame.f_code.co_code[frame.f_lasti]]
            self.takes[frame] = step.startswith(("CALL", "RESUME", "JUMP_BACKWARD", "POP_JUMP_B"))
        return self.trace

    def profile(self, frame, event, arg):
        if event == "c_call" and arg.__name__ == "get" and self.failed:
            self.waits += 1
            # A wait that finds nothing is two calls of `get`: this is the
            # first of the second wait.
            if self.raised or self.waits == 3:
                self.go.set()
        if event.endswith("call") and 0 < self.raised < len(self.wanted):
            # What a trace raises ends the trace, and another is to come.
            sys.settrace(self.trace)
            while frame is not None and frame.f_code is not Interrupted.call.__code__:
                frame.f_trace, frame.f_trace_opcodes = self.trace, True
                self.takes[frame] = True
                frame = frame.f_back

    def call(self):
        cancel = threading.Event()
        before = set(threading.enumerate())
        tracer, profiler = sys.gettrace(), sys.getprofile()
        sys.setprofile(self.profile)
        sys.settrace(self.trace)
        try:
            return self.map(self.task, self, self.workers, on_outcome=self.hook, cancel=cancel)
        finally:
            sys.setprofile(profiler)
            sys.settrace(tracer)
            self.under_way = sorted(set(self.begun) - set(self.over))
            self.others = set(threading.enumerate()) - before
            self.go.set()

    def ends(self):
        """What `map` returned or raised, when its threads have ended."""
        try:
            return within(self.call)
        except BaseException as error:
            return error
        finally:
            for thread in self.others:
                thread.join(HELD)
                assert not thread.is_alive()


def every_place(rehearse):
    """Calls `rehearse(place)` for each place there is, and returns how many
    there are, or were: it depends on how often the thread has to wait."""
    # The collector runs code of others wherever it comes, and what is raised
    # there is printed and goes nowhere.
    gc.disable()
    try:
        # First with no interrupt: a `map` that waits for good has no last
        # place.
        rehearse(0)
        place = missed = 0
        while missed < 10:
            place += 1
            missed = 0 if rehearse(place) else missed + 1
    finally:
        gc.enable()
    return place - missed


@pytest.mark.parametrize(
    ("workers", "after"), [(1, None), (2, None), (2, "items"), (2, "hook"), (2, "episode")]
)
def test_an_interrupt_at_any_place_of_the_calling_thread_ends_the_calls(
    workers, after, monkeypatch
):
    # One that leaves a lock taken shows as a `map` that hangs.
    monkeypatch.setattr("forklite.env._MOMENT", 0.002)

    def rehearse(place):
        run = Interrupted(place, workers, after)
        ended = run.ends()
        assert run.under_way == [], (place, "left with calls under way")
        if run.raised:
            assert type(ended) is KeyboardInterrupt, (place, ended)
            assert values(getattr(ended, "outcomes", [])) == sorted(run.begun), place
        elif after is not None:
            assert type(ended) is Boom and values(ended.outcomes) == [0, 1]
        else:
            assert values(ended) == [0, 1, 2, 3]
        if run.early:
            assert len(run.begun) <= workers, place
        return run.raised

    assert every_place(rehearse) > (40 if after is None else 10)


def test_an_interrupt_as_a_thread_starts_starts_none(monkeypatch):
    left = threading.Event()
    calls, begun = [], queue.SimpleQueue()

    def interrupted(function, args, start=_thread.start_new_thread):
        def later():
            before = set(threading.enumerate())
            left.wait(HELD)
            function(*args)
            begun.put(set(threading.enumerate()) - before)

        start(later, ())
        raise KeyboardInterrupt

    def call():
        try:
            Environment.loads(IMAGE).map(lambda _episode, item: calls.append(item), range(3), 2)
        finally:
            left.set()

    # What starts it is under way when `map` leaves, and starts nothing.
    monkeypatch.setattr("forklite.env.start_new_thread", interrupted)
    with pytest.raises(KeyboardInterrupt) as ended:
        within(call)
    assert ended.value.outcomes == []
    assert begun.get(timeout=HELD) == set() and calls == []


@pytest.mark.parametrize("more", [1, 3])
def test_interrupts_at_places_in_a_row_leave_no_thread_behind(more, monkeypatch):
    monkeypatch.setattr("forklite.env._MOMENT", 0.002)

    def rehearse(place):
        run = Interrupted(place, 2, "items", more)
        ended = run.ends()
        # It may have left with the calls under way, and no other began.
        assert type(ended) is (KeyboardInterrupt if run.raised else Boom), (place, ended)
        assert len(run.begun) == 2, place
        return run.raised

    assert every_place(rehearse) > 10


class Hit(Interrupted):
    """A `map` of four items one of whose threads is sent an exception.

    It takes one where the calling thread takes an interrupt. `place` is
    counted over all the threads, from the first step of the first of them."""

    def __init__(self, place, workers):
        super().__init__(place, workers)
        self.count = itertools.count(1)
        self.left = threading.Event()

    def task(self, _episode, item):
        self.begun.append(item)
        self.over.append(item)
        return item

    def hook(self, _outcome, _item, _index, _episode):
        pass

    def trace(self, frame, event, _arg):
        above = frame
        while above is not None and above.f_code.co_filename != forklite.env.__file__:
            above = above.f_back
        if above is None and frame.f_code.co_name != "run" or frame.f_code.co_name == "_remove":
            # What Python does before and after, and for a weak reference.
            return None
        frame.f_trace_opcodes = True
        if event == "call":
            self.takes[frame] = True
        if event == "opcode":
            if self.takes.get(frame) and next(self.count) in self.wanted:
                self.raised += 1
                self.takes.clear()
                raise Sent
            step = dis.opname[frame.f_code.co_code[frame.f_lasti]]
            self.takes[frame] = step.startswith(("CALL", "RESUME", "JUMP_BACKWARD", "POP_JUMP_B"))
        return self.trace

    def call(self):
        before = set(threading.enumerate())
        tracer = threading.gettrace()
        threading.settrace(self.trace)
        try:
            return self.map(self.task, self, self.workers, on_outcome=self.hook)
        finally:
            threading.settrace(tracer)
            self.others = set(threading.enumerate()) - before


# Python 3.12.13 ends with an access violation when the steps of two threads
# are traced, with no native code but its own. 3.13.13 does not.
traceable = pytest.mark.skipif(
    sys.version_info[:2] == (3, 12), reason="Python 3.12 fails when it traces two threads"
)


@pytest.mark.parametrize("workers", [1, *(pytest.param(n, marks=traceable) for n in (2, 3))])
def test_an_exception_sent_to_a_thread_at_any_place_leaves_no_item_out(workers, monkeypatch):
    monkeypatch.setattr("forklite.env._MOMENT", 0.002)
    # One that comes before the first step of `map` in the thread is printed.
    monkeypatch.setattr("threading.excepthook", lambda _args: None)
    ways = set()

    def rehearse(place):
        run = Hit(place, workers)
        ended = run.ends()
        if type(ended) is list:
            outcomes = ended
            assert len(outcomes) == 4, (place, outcomes)
            assert None not in outcomes, (place, outcomes)
        else:
            assert type(ended) in (Sent, RuntimeError), (place, ended)
            outcomes = ended.outcomes
            # Those that had begun, and of them the first.
            assert set(run.begun) <= set(range(len(outcomes))), (place, outcomes, run.begun)
        ways.add(type(ended))
        for index, outcome in enumerate(outcomes):
            if outcome is not None:
                assert outcome.error_type is Sent or outcome.value == index, (place, outcomes)
        return run.raised

    assert every_place(rehearse) > 40
    assert ways == {list, Sent, RuntimeError}


@pytest.mark.parametrize("workers", [1, 2])
def test_an_exception_sent_when_a_call_is_over_leaves_no_item_out(workers, monkeypatch):
    # The real one, which comes wherever it does: what holds, holds there.
    send = ctypes.pythonapi.PyThreadState_SetAsyncExc
    monkeypatch.setattr("threading.excepthook", lambda _args: None)
    env = Environment.loads(IMAGE)

    def rehearse(count=30):
        threads = []

        def task(_episode, item):
            threads.append(threading.get_ident())
            return item

        def items():
            sent = False
            for item in range(count):
                if threads and not sent:
                    sent = send(ctypes.c_ulong(threads[-1]), ctypes.py_object(Sent))
                yield item

        try:
            outcomes = mapped(env, task, items(), workers)
            assert len(outcomes) == count and None not in outcomes
        except Sent as error:
            outcomes = error.outcomes
            assert len(threads) <= len(outcomes)
        for index, outcome in enumerate(outcomes):
            assert outcome is None or outcome.error_type is Sent or outcome.value == index

    for _ in range(100):
        rehearse()


# ---------------------------------------------------------------------------
# A cancel.


@pytest.mark.parametrize("by", ["task", "hook"])
def test_nothing_begins_after_a_cancel(by):
    env = Environment.loads(IMAGE)
    cancel = threading.Event()
    calls, drawn = [], []

    def items():
        for item in range(1_000):
            drawn.append(item)
            yield item

    def task(_episode, item):
        calls.append(item)
        if by == "task" and item == 4:
            cancel.set()
        return item

    def hook(_outcome, item, _index, _episode):
        if by == "hook" and item == 4:
            cancel.set()

    outcomes = mapped(env, task, items(), workers=1, on_outcome=hook, cancel=cancel)
    # The call that was under way has its outcome like any other.
    assert values(outcomes) == calls == [0, 1, 2, 3, 4]
    # Four were over when the last of these was drawn, and two more fit.
    assert len(drawn) <= 4 + 2


def test_an_item_that_is_ready_does_not_begin_after_a_cancel():
    env = Environment.loads(IMAGE)
    cancel, drawing, third = threading.Event(), threading.Event(), threading.Event()
    under_way = threading.Barrier(2, timeout=HELD)
    late = []

    def items():
        yield from range(3)
        # The calling thread is here when the cancel comes, and it is for
        # the threads to look at it: two calls are under way and one ready.
        drawing.set()
        late.append(third.wait(0.3))
        yield 3

    def task(_episode, item):
        if item == 2:
            third.set()
            return item
        under_way.wait()
        held(drawing)
        cancel.set()
        return item

    assert values(mapped(env, task, items(), 2, cancel=cancel)) == [0, 1]
    assert late == [False]


def test_the_outcomes_at_a_cancel_have_no_gap_where_a_slow_item_is():
    env = Environment.loads(IMAGE)
    cancel = threading.Event()
    calls = []

    def task(_episode, item):
        calls.append(item)
        # Under way while others end, and when the cancel comes.
        if item == 0:
            held(cancel)
        return item

    def hook(_outcome, item, _index, _episode):
        if item == 50:
            cancel.set()

    outcomes = mapped(env, task, range(100_000), 3, on_outcome=hook, cancel=cancel)
    assert values(outcomes) == sorted(calls) == list(range(len(calls)))
    assert 51 <= len(calls) < 100_000


def test_a_cancel_that_only_the_threads_see_ends_the_wait_of_the_caller(monkeypatch):
    caller = []

    class Seen(threading.Event):
        def is_set(self):
            return threading.get_ident() not in caller

    def call():
        caller.append(threading.get_ident())
        # It waits for room, and no call will ever make any.
        return env.map(lambda _episode, item: item, range(100), 2, cancel=Seen())

    # It is told, and does not find it out.
    monkeypatch.setattr("forklite.env._MOMENT", 3 * WAIT)
    env = Environment.loads(IMAGE)
    assert within(call) == []


def test_an_exit_is_raised_though_a_cancel_came_with_it():
    cancel = threading.Event()

    def hook(_outcome, _item, _index, _episode):
        cancel.set()
        raise SystemExit

    with pytest.raises(SystemExit) as ended:
        mapped(
            Environment.loads(IMAGE),
            lambda _episode, item: item,
            range(9),
            1,
            on_outcome=hook,
            cancel=cancel,
        )
    assert values(ended.value.outcomes) == [0]


def test_the_calls_under_way_at_a_cancel_are_waited_for():
    env = Environment.loads(IMAGE)
    cancel, returned = threading.Event(), threading.Event()
    barrier = threading.Barrier(3, timeout=HELD)
    calls, hooked = [], []

    def task(_episode, item):
        calls.append(item)
        barrier.wait()
        cancel.set()
        return returned.wait(0.3)

    def call():
        try:
            return env.map(
                task,
                range(100),
                3,
                on_outcome=lambda _outcome, item, _index, _episode: hooked.append(item),
                cancel=cancel,
            )
        finally:
            returned.set()

    assert values(within(call)) == [False] * 3
    assert sorted(calls) == sorted(hooked) == [0, 1, 2]


def test_a_cancel_that_is_taken_back_starts_nothing():
    class Blink(threading.Event):
        """Set for one of those who ask, and for nobody after."""

        def is_set(self):
            asked.append(None)
            return len(asked) == 8

    asked = []
    outcomes = mapped(
        Environment.loads(IMAGE), lambda _episode, item: item, range(100), 2, cancel=Blink()
    )
    assert values(outcomes) == list(range(len(outcomes))) and len(outcomes) < 8


def test_a_cancel_before_the_first_call_draws_nothing():
    cancel = threading.Event()
    cancel.set()
    drawn = []
    items = (drawn.append(item) for item in range(10))
    assert mapped(Environment.loads(IMAGE), drawn.append, items, cancel=cancel) == []
    assert drawn == []


# ---------------------------------------------------------------------------
# The hook.


def test_the_hook_is_called_once_for_each_outcome_as_it_comes_where_it_was_made():
    env = Environment.loads(IMAGE)
    names = ["a", "b", "b", "c", "a"]
    count = len(names)
    hooked = events(count + 1)
    hooked[count].set()
    lock = threading.Lock()
    ran, seen = {}, []

    def task(episode, item):
        index, name = item
        # Each call ends when the hook of the next item was called.
        held(hooked[index + 1])
        with lock:
            ran[index] = threading.get_ident(), episode
        if index == 2:
            raise Boom(name)
        return name

    def hook(outcome, item, index, episode):
        with lock:
            seen.append((index, item, outcome))
            assert ran[index] == (threading.get_ident(), episode)
        hooked[index].set()

    items = list(enumerate(names))
    outcomes = mapped(env, task, items, count, on_outcome=hook)
    # The last item first, though it is the last of the list.
    assert [index for index, _, _ in seen] == [4, 3, 2, 1, 0]
    for index, item, outcome in seen:
        assert item is items[index] and outcome is outcomes[index]
    assert [outcome.ok for outcome in outcomes] == [True, True, False, True, True]


def test_the_hook_is_called_while_an_earlier_item_is_under_way():
    env = Environment.loads(IMAGE)
    second = threading.Event()

    def task(_episode, item):
        if item == 0:
            held(second)
        return item

    def hook(_outcome, item, _index, _episode):
        if item == 1:
            second.set()

    assert values(mapped(env, task, range(3), 2, on_outcome=hook)) == [0, 1, 2]


# ---------------------------------------------------------------------------
# What is asked of the arguments.


def test_what_map_is_given_is_looked_at_before_an_item_is_drawn():
    env = Environment.loads(IMAGE)
    drawn = []
    items = (drawn.append(item) for item in range(3))

    def task(_episode, item):
        return item

    for workers in (0, -1):
        with pytest.raises(ValueError, match="workers"):
            mapped(env, task, items, workers)
    for options in (
        {"workers": 1.5},
        {"workers": "2"},
        {"on_outcome": 3},
        {"cancel": True},
        {"cancel": lambda: False},
    ):
        with pytest.raises(TypeError):
            mapped(env, task, items, **options)
    with pytest.raises(TypeError, match="task"):
        mapped(env, None, items)
    with pytest.raises(TypeError):
        mapped(env, task, 3)
    assert drawn == []
