"""Episodes over one database, for evaluating a program that writes SQL.

An :class:`Environment` is a database and a base, the snapshot
:meth:`Environment.episode` starts one at. An :class:`Episode` is a line of
snapshots of its own: each statement it runs moves it to the snapshot after
that statement, and what one episode does no other sees. A second episode can
start where one is, with :meth:`Episode.branch`, to try another continuation
from there.

    from forklite.env import Environment

    env = Environment.load("app.db")
    episode = env.episode()
    rows = episode.sql("SELECT name FROM users WHERE id = ?", (1,))
    before = episode.checkpoint()
    episode.sql("DELETE FROM users WHERE id = ?", (2,))
    changes = episode.diff()
    other = episode.branch()
    episode.rewind(before)
    episode.reset()

    def task(episode):
        episode.sql("UPDATE users SET name = upper(name)")
        return episode.sql("SELECT name FROM users ORDER BY id")

    results = env.run(task, episodes=4)

    def attempt(episode, statement):
        return episode.sql(statement)

    outcomes = env.map(attempt, ["SELECT count(*) FROM users", "SELECT * FROM missing"])

:meth:`Environment.map` gives an :class:`Outcome` for each item, a value or
what is left of an exception, so a call that fails does not end the others.
With a :class:`Keep` it writes the states of those that failed to files.

:meth:`Episode.record` gives a :class:`Record` of what an episode and its
branches do after it: the statements, how each ended, and the states they
moved between. There is none unless it is asked for.

The SQL of an episode is held to what its database was opened with: the
policy, the limits on what a statement returns, the deadline and the page
quota. :meth:`Environment.load`, :meth:`Environment.loads` and
:meth:`Environment.restore` open a database with a deadline of 30 seconds, the
policy ``"dml"`` and a quota of 16,384 pages unless told.
``Environment(database)`` takes a database as it is and adds nothing: one
opened with no deadline has none here.

A state that was saved is opened in one of two ways. ``Environment.load(state)``
makes it the base. ``Environment.restore(state, base)`` gives an episode at it,
whose base is the one it had.
"""

import operator
import os
import sys
import threading
import traceback
from _thread import start_new_thread
from concurrent.futures import ThreadPoolExecutor
from importlib import import_module
from queue import Empty, SimpleQueue
from types import GenericAlias

from . import Database, Error, Snapshot
from . import load as _load
from . import loads as _loads
from ._forklite import _Counts
from ._record import Record, RecordedEpisode, RecordedEvent, RecordedState
from ._writer import Writer as _Writer

__all__ = [
    "Environment",
    "Episode",
    "Keep",
    "Outcome",
    "Record",
    "RecordedEpisode",
    "RecordedEvent",
    "RecordedState",
]

# What `traceback` and `linecache` import when a text first needs it. If another
# thread sends an exception right then, Python can keep the lock of its imports,
# and the next text that imports something waits for good. Which come late goes
# by the release and by who built it: `codeop` does in the Python of Debian and
# Ubuntu, `importlib.util` from 3.14.9 on. Not every Python has them all. The
# codec of a source file may be any: these are the usual ones.
#
# The last five are for 3.15 on. There any text imports `_colorize`, and that of
# an attribute that is not there `inspect`. That of a module that is not found
# looks for one built for another Python: `importlib.readers` brings what that
# takes, some thirty modules with `zipfile` and `tempfile` among them,
# `_adapters` is for a module of a package, and `cp437` is the codec of the
# names in an archive, for a package that is in one. An older Python makes its
# texts without them and is spared the time they take to import.
for _late in (
    "_suggestions",
    "ast",
    "codeop",
    "difflib",
    "tokenize",
    "unicodedata",
    "encodings.ascii",
    "encodings.latin_1",
    "encodings.utf_8_sig",
    "importlib.util",
    *(
        (
            "_colorize",
            "encodings.cp437",
            "importlib.readers",
            "importlib.resources._adapters",
            "inspect",
        )
        if sys.version_info >= (3, 15)
        else ()
    ),
):
    try:
        import_module(_late)
    except ImportError:
        pass

# How long the thread that called `run` or `map` waits before it looks up, in seconds:
# before Python 3.14 it takes no interrupt on Windows while it waits.
_MOMENT = 0.05


class Environment:
    """A database and the snapshot its episodes start at.

    `base` is the head of the database at this moment unless one is given.
    It does not follow the head afterwards. A database under the policy
    ``"trusted"`` is refused, and so is a base of another database.
    """

    __slots__ = ("_base", "_database")

    def __init__(self, database, base=None):
        if not isinstance(database, Database):
            raise TypeError(f"an environment is of a Database, not of {type(database).__name__}")
        if database.policy == "trusted":
            raise ValueError(
                'the database is under the policy "trusted", which holds its SQL to nothing; '
                'an environment takes "read_only", "dml" and "dml_ddl"'
            )
        if base is None:
            base = database.head
        elif not isinstance(base, Snapshot):
            raise TypeError(f"the base is a Snapshot or None, not {type(base).__name__}")
        elif not base.is_of(database):
            raise ValueError("the base is a snapshot of another database")
        self._database = database
        self._base = base

    @classmethod
    def load(
        cls,
        path,
        *,
        pool_size=16,
        cache_pages=256,
        lookaside=True,
        policy="dml",
        max_rows=1_000_000,
        max_bytes=67_108_864,
        deadline=30.0,
        quota_pages=16_384,
    ):
        """An environment on a database of its own, read from a file."""
        return cls(
            _load(
                path,
                pool_size=pool_size,
                cache_pages=cache_pages,
                lookaside=lookaside,
                policy=policy,
                max_rows=max_rows,
                max_bytes=max_bytes,
                deadline=deadline,
                quota_pages=quota_pages,
            )
        )

    @classmethod
    def loads(
        cls,
        data,
        *,
        pool_size=16,
        cache_pages=256,
        lookaside=True,
        policy="dml",
        max_rows=1_000_000,
        max_bytes=67_108_864,
        deadline=30.0,
        quota_pages=16_384,
    ):
        """An environment on a database of its own, read from bytes."""
        return cls(
            _loads(
                data,
                pool_size=pool_size,
                cache_pages=cache_pages,
                lookaside=lookaside,
                policy=policy,
                max_rows=max_rows,
                max_bytes=max_bytes,
                deadline=deadline,
                quota_pages=quota_pages,
            )
        )

    @classmethod
    def restore(
        cls,
        state,
        base,
        *,
        pool_size=16,
        cache_pages=256,
        lookaside=True,
        policy="dml",
        max_rows=1_000_000,
        max_bytes=67_108_864,
        deadline=30.0,
        quota_pages=16_384,
    ):
        """An episode at `state`, in an environment of its own whose base is
        `base`. Both are paths of database files, such as the `path` of an
        image of `forklite.catalog`. A digest is no base: it can say whether a
        file is the one it was taken of, and that is for the caller to check.

        `diff` is then from `base` to `state`, and `reset` goes to `base`.
        `load` is the other way to open a state: there it is the base itself.

        The options are those of `load`. They hold the SQL and the schema of
        both files, and none is read from a file. The head of the new database
        is `base`, as after a `load` of it.

        That `state` was made from `base` is not checked, nor that the two
        are in this order: the diff is then exact as well, and is between the
        files that were given. Two files whose text is in two encodings are
        restored, and it is `diff` that raises.

        `state` is read first. An `OSError` or an `InvalidImageError` says
        which of the two files it is about.
        """
        database = _read(
            "state",
            state,
            pool_size=pool_size,
            cache_pages=cache_pages,
            lookaside=lookaside,
            policy=policy,
            max_rows=max_rows,
            max_bytes=max_bytes,
            deadline=deadline,
            quota_pages=quota_pages,
        )
        restored = database.head
        # The head is then a snapshot of this database, under its options, and
        # what `cls` takes for the base. The other database runs no SQL.
        database.promote(_read("base", base).head)
        episode = cls(database).episode()
        episode.rewind(restored)
        return episode

    @property
    def database(self):
        """The database the SQL of every episode is held by."""
        return self._database

    @property
    def base(self):
        """The snapshot `episode()` starts one at and every episode is reset
        to."""
        return self._base

    def episode(self):
        """A new episode, at the base."""
        return Episode(self)

    def run(self, task, episodes, workers=None):
        """Calls `task(episode)` for each of `episodes` new episodes, on
        `workers` threads, and returns what the calls returned, in the order
        the episodes were made.

        Without `workers` there are as many threads as the database keeps
        connections, `pool_size`, and one when it keeps none. If a call
        raises, no call begins after it, those that had begun are waited
        for, and the error of the earliest episode that failed is raised.

        What stops the calls in the same way and is raised when those that had
        begun are over: an error of `self.episode()`, which is called on the
        thread that called `run`, and an interrupt. Another interrupt that
        follows does not cut the wait short, unless it comes in the few steps
        in which `run` puts an interrupt away: then the next one may, with
        calls still under way. None begins after the first. If a call failed
        as well, the interrupt or the error of `self.episode()` is raised, and
        not the error of the call.
        """
        count = operator.index(episodes)
        if count < 0:
            raise ValueError(f"episodes is a count, zero or more, not {count}")
        if workers is None:
            workers = self._database.pool_size or 1
        else:
            workers = operator.index(workers)
            if workers < 1:
                raise ValueError(f"workers is a count, one or more, or None, not {workers}")
        if count == 0:
            return []
        calls = []
        begun, ended = [], []  # one item for each call, made or passed over
        over = SimpleQueue()  # a token when the last has ended
        stopped = False

        def call(episode):
            nonlocal stopped
            try:
                # Told before it looks, so that a call which finds `stopped`
                # not set is among those the calling thread then waits for.
                # And told in here: an exception that another thread sends can
                # come as `append` returns, and `ended` is to have the call.
                begun.append(None)
                if stopped:
                    return None
                return task(episode)
            except BaseException:
                stopped = True
                raise
            finally:
                ended.append(None)
                if len(ended) == count:
                    over.put(None)

        def came():
            """Waits for the token, for a moment, and returns whether it came."""
            try:
                _get(over, _MOMENT)
            except Empty:
                return False
            return True

        def make(pool):
            for _ in range(count):
                calls.append(pool.submit(call, self.episode()))
            # A call that is sent an exception as it is entered is in neither
            # list, and there is no token. Its future has the exception, so
            # the futures are asked too, the last first: while that one is not
            # done the others need not be.
            left = calls[:]
            while left and not came():
                while left and left[-1].done():
                    left.pop()

        def wait():
            """Waits until the calls that had begun are over."""
            # In this order: what has ended by now had begun by then.
            while len(ended) < len(begun):
                came()

        with ThreadPoolExecutor(max_workers=workers) as pool:
            # Waited for here and not by the pool, which on Windows takes an
            # interrupt when every call is made, and elsewhere leaves at once.
            # The loops are in functions: Python 3.12 can take an interrupt as
            # a loop goes round and pass over the `except` it is directly in.
            try:
                make(pool)
            except BaseException:
                stopped = True
                while True:
                    try:
                        wait()
                        break
                    except BaseException:
                        pass
                raise
        # Every call is over here, or was not made. After a failure the
        # first error in the order of the episodes is raised: a call that
        # was not made has none, and is passed over on the way to it.
        return [made.result() for made in calls]

    def map(
        self,
        task,
        items,
        workers=None,
        *,
        on_outcome=None,
        cancel=None,
        keep_exceptions=False,
        keep=None,
    ):
        """Calls `task(episode, item)` for each of `items`, with a new
        episode for each, on `workers` threads, and returns an `Outcome` for
        each, in the order of the items. An exception a call raises is the
        outcome of its item, and the other calls go on.

        Without `workers` there are as many threads as `run` has. They are
        started as calls begin, so that `n` items start `n + 1` at most. The
        items are drawn, and the episodes made with `self.episode()`, on the
        thread that called `map`, one item at a time, and the threads take them
        in their order. At most twice as many items as there are threads are
        drawn and not over, `on_outcome` included: one under way on each thread
        and one ready for it. A slow call keeps its thread and holds nothing
        else.

        `on_outcome(outcome, item, index, episode)` is called for each
        outcome when its call ends, on the thread that ran it and before that
        thread takes another item. Two of these can run at once.

        `cancel` is a `threading.Event`. Once it is set no item is drawn and
        no call begins, those that had begun are waited for, and the list has
        their outcomes: those of the first items, and none for the rest. The
        items that were drawn and had no call, at most twice as many as there
        are threads, are not given back to the iterator, here and below.

        What stops the calls in the same way and is raised when those that had
        begun are over: an error of `items`, of `self.episode()`, of
        `on_outcome` or of `cancel.is_set()`, the `RuntimeError` of a thread
        that cannot be started or ends as it begins, an exception of a call
        that is not an `Exception`, such as `SystemExit`, and an interrupt. An
        exception that another thread sends to one of these, as packages that
        limit the time of a call do, is one of the call if it comes in time,
        and stops the calls and is raised if it comes when the call is over.
        One that comes while the text of an exception is made is named in that
        text or lost: the code of Python that makes it catches some. One that
        comes while Python imports a module can leave the lock of its imports
        taken, and `map` then waits for good if a call or a text imports
        another. A text imports the codec of a source file it has a line of,
        unless that is UTF-8, ASCII or Latin-1 or was used before. It can also
        run code that imports, and no list made beforehand has that: to say
        more of an error, Python may import the module or the package it is
        about, once more if that failed, and read attributes of the object that
        lacks one. If there are several, one that is not an `Exception` is
        raised before one that is, and then the first. The outcomes so far are
        its attribute `outcomes`: a list in the order of the items with a place
        for each call that had begun, and `None` in the place of a call that
        has no outcome: it ended by an exception that is not an `Exception`, or
        one was sent before the outcome was made. An error that comes before
        `map` has set itself up, such as that of a wrong argument, has no
        `outcomes`.

        Another interrupt that follows does not cut the wait short, unless it
        comes in the few steps in which `map` puts an interrupt away: then it
        may leave at once, with calls still under way and without `outcomes`.

        The threads are daemon threads if the one that called `map` is, as
        those of `run` are. A process that ends while a daemon thread is in
        `map` does not wait for the calls; it does wait for those of `run`.

        An outcome holds the type, the message and the formatted text of an
        exception, and the exception loses its traceback, wherever else it is
        stored, and so do its cause, its context and those of a group: one that
        many calls raise would gather the frames of them all. If two threads
        raise the same one at once, the text of either can have lines of the
        other. With `keep_exceptions` the outcome holds the exception as well,
        and so the frames of its traceback and what is in them, the episode
        among it.

        `keep` is a `Keep`, which writes the snapshot the episode of a call is
        at to a file when the call ends, for the outcomes it is asked for. It
        does so on the thread that ran the call and before `on_outcome`, which
        finds the path in the outcome. A slow write holds that thread and
        nothing else. An `Exception` of the write or of the `when` of the
        `Keep` is told in the outcome, as `keep_error`, and stops nothing. So
        is one that another thread sends while one of the two runs, but for an
        `OSError` that is taken for one of the system as the directory is made
        or, after a write that failed, removed. One that is not an `Exception`
        stops the calls as one of a call does, and that call has its outcome.

        The exception that `keep_error` tells of loses its traceback, and so do
        those it came from. With `keep_exceptions` these keep theirs, for an
        outcome may hold them, but if `when` raises the very exception that
        another outcome holds, that one loses its own. The exception of the
        outcome `when` is asked about has after it the traceback, the cause and
        the context it had before, and so have those it came from.
        """
        if not callable(task):
            raise TypeError(f"the task is called for each item, and {type(task).__name__} is not")
        if on_outcome is not None and not callable(on_outcome):
            raise TypeError(
                f"on_outcome is called for each outcome, and {type(on_outcome).__name__} is not"
            )
        if cancel is not None and not isinstance(cancel, threading.Event):
            raise TypeError(f"cancel is a threading.Event or None, not {type(cancel).__name__}")
        if keep is not None and not isinstance(keep, Keep):
            raise TypeError(f"keep is a Keep or None, not {type(keep).__name__}")
        if workers is None:
            workers = self._database.pool_size or 1
        else:
            workers = operator.index(workers)
            if workers < 1:
                raise ValueError(f"workers is a count, one or more, or None, not {workers}")
        # A thread that ends a call finds the next item there, and the one
        # after it is drawn meanwhile.
        most = 2 * workers
        items = iter(items)

        # Python raises an interrupt in the calling thread, and an exception
        # that another thread sends with `PyThreadState_SetAsyncExc` in any,
        # between two steps: after a call, as a function begins or as a loop
        # goes round. One that comes as a lock is taken leaves it taken, and
        # one that comes as a call returns loses what it returned. So what
        # must not be lost is told by a queue or a list, in one call, or by a
        # name that is set with no call before the next step that matters.
        #
        # None of the functions below names one that leads back to it: a ring
        # of them would keep the task, the hook and what these hold until the
        # collector of cycles runs, which does not count the pages of a
        # snapshot. So `work` is handed to those that start a thread for it.
        ready = SimpleQueue()  # items with their episodes, and `None` after the last
        over = SimpleQueue()  # one token for each item let go and each thread gone
        turn = threading.RLock()  # for the thread that takes an item
        held = outcomes = []  # one for each call begun, `None` until it has one
        errors = []  # what stopped the calls
        raised = None  # the one of them that `map` raises
        asks = []  # the threads that were asked for
        gone = set()  # the queue of each of them that is over, or never was
        stopped = False

        def is_stopped():
            # Remembered: an event that is cleared again starts nothing. The
            # class of the event may be the caller's, and its check may fail.
            nonlocal stopped
            try:
                if cancel is not None and cancel.is_set():
                    stopped = True
            except BaseException as error:
                stop(error)
            return stopped

        def stop(error):
            nonlocal stopped
            stopped = True
            errors.append(error)

        # What the calling thread does. It takes no lock: `Thread.start` and
        # `Thread.join` do.

        def wait():
            """Waits for a token, for a moment, and returns how many came."""
            try:
                _get(over, _MOMENT)
            except Empty:
                ask_again()
                return 0
            return 1

        def draw():
            room = most
            while not is_stopped():
                if not room:
                    room = wait()
                    continue
                room -= 1
                try:
                    item = next(items)
                except StopIteration:
                    return
                drawn = item, self.episode()
                if not asks:
                    ask(work)
                ready.put(drawn)
                del item, drawn

        def end():
            """Waits until the calls are over, whatever comes meanwhile, and
            chooses the error to raise."""
            nonlocal asks, outcomes, raised
            while True:
                try:
                    while len(gone) < len(asks):
                        # Again if a thread was ended as it took it.
                        if ready.empty():
                            ready.put(None)
                        wait()
                    break
                except BaseException as error:
                    stop(error)
            # An exception that is kept has the frames of `call` and `work` in
            # its traceback, and they are not to have every outcome. A thread
            # that never ran keeps `work`, which leads to `asks`.
            outcomes, asks = None, []
            if errors:
                raised = next((one for one in errors if not _is_a(one, Exception)), errors[0])
                try:
                    # Not by the `__setattr__` of its class, which may refuse.
                    BaseException.__setattr__(raised, "outcomes", held)
                except Exception:
                    pass
                errors.clear()

        # How a thread comes to be: one of `_thread` starts it and sees it
        # begin, for `Thread.start` takes a lock and waits.

        def ask(work):
            nonlocal asks
            told, go = SimpleQueue(), SimpleQueue()
            thread = threading.Thread(target=work, args=(work, told))
            one = thread, told, go
            try:
                start_new_thread(start, one)
                asks += (one,)
                go.put(True)
            except BaseException:
                go.put(False)
                raise

        def ask_again():
            # Python 3.11 gives an exception that is sent to a thread to one
            # that it is starting, which may end before its first step. There
            # is a token for each that is started, and one `True` among them.
            for one in asks:
                thread, told, go = one
                if thread.ident is None and told not in gone:
                    go.put(False)
                    start_new_thread(start, one)

        def start(thread, told, go):
            if not go.get():
                return
            try:
                thread.start()
                while True:
                    alive = thread.is_alive()
                    try:
                        _get(told, _MOMENT if alive else 0)
                        return
                    except Empty:
                        if not alive:
                            raise RuntimeError("a thread of `map` ended as it began") from None
            except BaseException as error:
                stop(error)
                gone.add(told)

        # What the threads do.

        def work(work, told):
            nonlocal stopped
            try:
                told.put(None)
                take(work)
            except BaseException as error:
                # Of no call, which has its own: what `take` could not do, or
                # an exception that was sent and came too late for a call.
                stopped = True
                errors.append(error)
            finally:
                gone.add(told)
                over.put(None)

        def take(work):
            nonlocal stopped
            while True:
                # Looked at and given its place in one turn, so the calls
                # that had begun are always of the first items.
                try:
                    turn.acquire()
                    drawn = ready.get()
                    if drawn is None:
                        ready.put(None)
                        return
                    begins = not is_stopped()
                    if begins:
                        if len(asks) < workers:
                            ask(work)
                        index = len(outcomes)
                        outcomes.append(None)
                except BaseException:
                    # Before the turn is over: the item may be lost, and no
                    # other is to have its place.
                    stopped = True
                    raise
                finally:
                    turn.release()
                if begins:
                    call(index, *drawn)
                del drawn
                over.put(None)

        def call(index, item, episode):
            try:
                outcomes[index] = _outcome(task, episode, item, keep_exceptions)
                if keep is not None:
                    keep._see(outcomes[index], index, episode, keep_exceptions)
                if on_outcome is not None:
                    on_outcome(outcomes[index], item, index, episode)
            except BaseException as error:
                stop(error)

        try:
            try:
                draw()
            except BaseException as error:
                stop(error)
            end()
        except BaseException as interrupt:
            # One that came between those steps. Another that comes between
            # these leaves `map`, so the threads are told first.
            stopped = True
            ready.put(None)
            stop(interrupt)
            end()
        # Nothing is called from here on, so no interrupt comes.
        if raised is None:
            return held
        try:
            raise raised
        finally:
            # The frames in its traceback hold these names.
            raised = None


def _read(which, path, **options):
    """The database of a file. An error says which file it was, as the one
    `load` raises does not."""
    try:
        return _load(path, **options)
    except (OSError, Error) as error:
        error.args = (f"the {which}, {os.fspath(path)!r}: {error}",)
        raise


def _get(queue, seconds):
    """The next item of a queue that this thread alone takes from. Raises
    `Empty` if none comes in that time."""
    # For Python 3.11 and 3.12, whose `SimpleQueue.get` computes the time it has
    # left again as it begins, and waits without end if none is left by then. It
    # does not once a `get` has found the queue empty, so one is made first. A
    # signal whose handler raises nothing makes it compute the time again too:
    # one near the end of the wait can still leave it without an end.
    try:
        return queue.get(False)
    except Empty:
        pass
    return queue.get(timeout=seconds)


def _outcome(task, episode, item, keep_exceptions):
    try:
        value = task(episode, item)
    except Exception as error:
        # Not by a name: this frame is in the traceback, and would hold the
        # outcome that holds the exception.
        try:
            return Outcome(None, error, keep_exceptions)
        finally:
            if not keep_exceptions:
                _drop_tracebacks(error)
    return Outcome(value)


def _drop_tracebacks(error):
    """Takes the traceback off `error` and off every exception it came from.

    An exception that outlives its call, because a frame of the traceback
    holds it or because many calls raise the same one, would keep the frames
    of each of those calls, and the episodes in them. When two threads raise
    the same one at once, a text can have lines of the other call, or miss
    some of its own.
    """
    for one, *_ in _links(error):
        BaseException.with_traceback(one, None)


def _links(error):
    """`error` and every exception it came from, each with its traceback, its
    cause, its context and whether that is shown."""
    seen, left, links = set(), [error], []
    while left:
        one = left.pop()
        if one is None or id(one) in seen:
            continue
        seen.add(id(one))
        # By `BaseException` and not by what its class may have in its place.
        links.append((one, *[link.__get__(one) for link in _LINKS]))
        left += links[-1][2:4]
        if _is_a(one, BaseExceptionGroup):
            left += BaseExceptionGroup.exceptions.__get__(one)
    return links


# In the order they are put back in: to set a cause hides the context.
_LINKS = (
    BaseException.__traceback__,
    BaseException.__cause__,
    BaseException.__context__,
    BaseException.__suppress_context__,
)


def _is_a(error, kind):
    # As `except` sees it. `isinstance` also asks the error for its
    # `__class__`, which may say another or fail.
    return issubclass(type(error), kind)


def _name(kind):
    # Not by its metaclass, which may have something else in its place.
    return type.__dict__["__qualname__"].__get__(kind)


# Both run code of the class of the error, which may fail. What is caught may
# also be an exception that was sent, and nothing else would tell of it.


def _message(error):
    try:
        # A string of Python: `str()` lets one of a class of its own by.
        return str.__str__(str(error))
    except Exception as other:
        return f"<the exception has no message: its str() failed with {_name(type(other))}>"


def _text(error):
    """The exception as Python prints it, or what can be told of it."""
    try:
        return "".join(traceback.format_exception(error))
    except Exception as other:
        failed = _name(type(other))
    message = f"{_name(type(error))}: {_message(error)}\n"
    try:
        # The frames alone, for which Python asks nothing of the error. From
        # 3.15 on the text fails for a package that fails to import a module of
        # its own: Python imports the package again to look for that module.
        frames = "".join(traceback.format_tb(BaseException.__traceback__.__get__(error)))
    except Exception:
        return f"{message}<the exception has no traceback: its text failed with {failed}>\n"
    return (
        f"Traceback (most recent call last):\n{frames}{message}"
        f"<there is no more of the exception: its text failed with {failed}>\n"
    )


class Keep:
    """Which states of the calls of `Environment.map` are kept in files, and
    what was kept.

    `when(outcome)` says whether the state of that call is kept. Without it
    those are kept whose outcome is not `ok`. It is called on the thread of
    the call, and two of these can run at once.

    The state is the snapshot the episode of the call is at when the call
    ends, before `when` is asked. It is written to `state.db` in a new
    directory of its own below `directory`, which is made if it is not there.
    That of the item at index 3 is `item-000003`, or that and another number,
    such as `item-000003-2`, if something has the name: nothing that is there
    is replaced or removed. The file is the database, all of it, and nothing
    says beside it what was run.

    At most `max_files` files are written, and `max_bytes` bytes, each file
    counted with the `size_bytes` of its snapshot. A state that is over what
    is left is left out. The budget is of this object: two calls of `map` that
    are given it share it, and what was in the directory is not in it.
    """

    __slots__ = ("_when", "_writer")

    def __init__(self, directory, when=None, max_files=20, max_bytes=268_435_456):
        if when is not None and not callable(when):
            raise TypeError(f"when is called for each outcome, and {type(when).__name__} is not")
        max_files, max_bytes = operator.index(max_files), operator.index(max_bytes)
        if max_files < 0 or max_bytes < 0:
            raise ValueError(
                f"max_files and max_bytes are zero or more, not {max_files} and {max_bytes}"
            )
        self._when = when
        self._writer = _Writer(directory, max_files, max_bytes)

    @property
    def written(self):
        """The paths of the files that were written, in a tuple."""
        return tuple([path for path, _ in self._writer.written])

    @property
    def bytes_written(self):
        """The size of those files together."""
        return sum([size for _, size in self._writer.written])

    @property
    def left_out(self):
        """How many states were not written because they were over what was
        left of the budget."""
        return self._writer.left_out

    def _see(self, outcome, index, episode, keep_exceptions):
        if self._when is None and outcome.ok:
            return
        # A `when` that raises the exception the outcome keeps, and catches it
        # or not, leaves its frame in the traceback, and the outcome with it.
        told, links = [], _links(outcome._exception)
        try:
            # Before `when`, which may have a way to the episode.
            state = episode.checkpoint()
            if self._when is None or self._when(outcome):
                self._writer.write(f"item-{index:06}", state, told)
        except Exception as error:
            try:
                outcome._keep_error = _text(error)
            finally:
                if keep_exceptions:
                    # Another outcome may hold those it came from.
                    BaseException.with_traceback(error, None)
                else:
                    _drop_tracebacks(error)
        finally:
            if told:
                outcome._kept = told[0]
            for one, *was in links:
                for link, value in zip(_LINKS, was):
                    link.__set__(one, value)


class Outcome:
    """What became of one item of `Environment.map`: the value its call
    returned, or the exception it raised. `ok` says which.

    Outcomes are made by `map`. One holds the value as the call returned it,
    and of an exception its type and two texts, and what a `Keep` did, in a
    path and a text. It holds nothing else: not the item, not the episode and,
    unless `map` was told `keep_exceptions`, not the exception.
    """

    __slots__ = (
        "_error_message",
        "_error_text",
        "_error_type",
        "_exception",
        "_keep_error",
        "_kept",
        "_value",
    )

    __class_getitem__ = classmethod(GenericAlias)

    def __init__(self, value, error=None, keep_exception=False):
        self._value = value
        self._exception = error if keep_exception else None
        self._error_type = self._error_message = self._error_text = None
        self._kept = self._keep_error = None
        if error is not None:
            self._error_type = type(error)
            self._error_message, self._error_text = _message(error), _text(error)

    def __repr__(self):
        if self.ok:
            return f"Outcome(value={self._value!r})"
        return (
            f"Outcome(error_type={_name(self._error_type)}, "
            f"error_message={self._error_message!r})"
        )

    @property
    def ok(self):
        """True if the call returned, whatever it returned; false if it
        raised."""
        return self._error_type is None

    @property
    def value(self):
        """What the call returned, `None` included. The outcome of a call
        that raised has no value: asking for it raises `AttributeError`."""
        if not self.ok:
            raise AttributeError(
                f"the call returned no value, it raised "
                f"{_name(self._error_type)}: {self._error_message}"
            )
        return self._value

    @property
    def error_type(self):
        """The class of the exception the call raised, or `None`."""
        return self._error_type

    @property
    def error_message(self):
        """`str()` of the exception the call raised, or `None`."""
        return self._error_message

    @property
    def error_text(self):
        """The exception the call raised with its traceback, as Python prints
        it, or `None`."""
        return self._error_text

    @property
    def kept(self):
        """The path of the file the state of the call was kept in, or `None`
        if it was not."""
        return self._kept

    @property
    def keep_error(self):
        """What went wrong as the state was to be kept, in the `when` or in
        the write, with its traceback as Python prints it, or `None`. A state
        that was left out for the budget is no error."""
        return self._keep_error

    @property
    def exception(self):
        """The exception the call raised, if `map` was told
        `keep_exceptions`, and `None` otherwise."""
        return self._exception


class Episode:
    """A line of snapshots that starts at the base of its environment, or
    where another episode was if it is a branch of that one.

    An episode is at one snapshot at a time. It is for one thread at a time:
    two threads that run statements on one episode at once each start from
    the snapshot they found, and the statement of one of them is lost.
    """

    __slots__ = ("_counts", "_current", "_environment", "_number", "_record")

    def __init__(self, environment):
        if not isinstance(environment, Environment):
            raise TypeError(
                f"an episode is of an Environment, not of {type(environment).__name__}"
            )
        self._environment = environment
        self._current = environment.base
        self._counts = _Counts()
        # The record the episode is in, if any, and its number there.
        self._record = None
        self._number = None

    @property
    def environment(self):
        """The environment the episode is of."""
        return self._environment

    def sql(self, statement, params=None):
        """Runs one statement on the snapshot the episode is at, returns its
        rows and moves the episode to the snapshot after it.

        The statement is held to what the database was opened with. One that
        fails, for whatever reason, raises and leaves the episode where it
        was, with nothing of what it wrote. One that writes nothing leaves
        the episode at the same snapshot.
        """
        rows, after = self._statement(statement, params)
        # The last thing, with no call after it: Python raises an interrupt,
        # or an exception that another thread sends, when a call returns, and
        # one that is raised here is to find the episode where it was. So a
        # record has the event before the episode moves. It can then have one
        # of a move that was not made, and lacks none of a move that was.
        self._current = after
        return rows

    def sql_preview(self, statement, params=None, *, max_rows=100, max_bytes=1_048_576):
        """As `sql`, but returns the first rows and says whether they are all
        of them, as a `QueryPreview`: what `Snapshot.query_preview` gives.

        Only the rows handed back are cut. A statement that writes runs to its
        end, and the episode moves to where `sql` would move it. One that
        SQLite says only reads is stopped at the limit, and what it would do
        or fail at past it does not happen.

        It does not call `sql`: a subclass with a `sql` of its own has to have
        this one too.
        """
        preview, after = self._statement(statement, params, (max_rows, max_bytes))
        self._current = after  # the last thing, as in `sql`
        return preview

    def _statement(self, statement, params, limits=None):
        """Runs a statement on the snapshot the episode is at, counts it and
        puts it in the record. Returns what it gave, with `limits` a preview,
        and the snapshot after it, which the caller moves the episode to."""
        record = self._record
        here = self._current
        began = self._counts.now()
        transaction = after = None
        try:
            with here.begin() as transaction:
                if limits is None:
                    rows = transaction.query(statement, params)
                else:
                    max_rows, max_bytes = limits
                    rows = transaction.query_preview(
                        statement, params, max_rows=max_rows, max_bytes=max_bytes
                    )
            after = transaction.snapshot
        finally:
            counts = self._counts.add(transaction, began)
            if record is not None:
                # The error is under no name here: this frame is in its
                # traceback, and the two would hold each other.
                try:
                    record._add(
                        "sql",
                        self._number,
                        here._mark(),
                        None if after is None else after._mark(),
                        (
                            statement,
                            params,
                            counts,
                            sys.exception() if after is None else None,
                            after is not None and (limits is None or rows.finished),
                        ),
                    )
                except (MemoryError, RecursionError):
                    # The statement ran, and its caller is to have what it
                    # gave. The record ends here. This one call is of the
                    # extension: it needs no memory, and can be made where the
                    # stack has no room for a function of Python.
                    record._left_out.add()
            # Nor is the snapshot, which a traceback that is kept would keep.
            here = None
        return rows, after

    def checkpoint(self):
        """The snapshot the episode is at. It never changes, and it is kept
        for as long as the caller keeps it."""
        return self._current

    def branch(self):
        """A new episode of the same environment, at the snapshot this one is
        at. From there each moves without the other.

        The snapshot is shared: nothing is copied and no version is made. The
        base is shared too: `reset` puts the new episode at the base of the
        environment and not at where it was made, and its `diff` is from the
        base. For the way back to where it was made, take a `checkpoint` of
        it before it moves, and `rewind` to that.

        It is an episode like any other and not a `Fork`: it has no
        connection of its own and nothing to close. An episode of a subclass
        gives one of that subclass, made by calling the class with the
        environment alone and not by `Environment.episode`, so what the
        subclass adds starts anew. A branch of an episode with a `Record` is
        in that record.
        """
        branch = type(self)(self._environment)
        branch._current = self._current
        record = self._record
        if record is not None:
            try:
                here = branch._current._mark()
                branch._number = record._add("branch", self._number, here, here)
            except (MemoryError, RecursionError):
                record._left_out.add()  # as in `sql`
            branch._record = record
        return branch

    def rewind(self, snapshot):
        """Puts the episode at `snapshot`, any snapshot of the database of
        its environment.

        What is asked of the snapshot is its database, not where it came
        from: one made by another episode, or by the program itself, is
        taken. A snapshot of another database raises `ValueError`.
        """
        # By `type`, as `isinstance` believes the `__class__` of an object.
        if not issubclass(type(snapshot), Snapshot):
            raise TypeError(
                f"an episode is rewound to a Snapshot, not to {type(snapshot).__name__}"
            )
        if not snapshot.is_of(self._environment.database):
            raise ValueError("the snapshot is of another database than the episode")
        record = self._record
        if record is not None:
            try:
                record._add("rewind", self._number, self._current._mark(), snapshot._mark())
            except (MemoryError, RecursionError):
                record._left_out.add()  # as in `sql`
        self._current = snapshot

    def reset(self):
        """Puts the episode at the base of its environment."""
        base = self._environment.base
        record = self._record
        if record is not None:
            try:
                record._add("reset", self._number, self._current._mark(), base._mark())
            except (MemoryError, RecursionError):
                record._left_out.add()  # as in `sql`
        self._current = base

    def record(self, *, max_events=10_000):
        """Keeps what the episode does from now on, and what its branches do,
        and returns the `Record` that has it. Nothing from before is in it.

        Each call of `sql`, `rewind`, `reset` and `branch` that does what it
        is there for is an event; of `sql`, each call whatever became of it. A
        call of `sql_preview` is one of `sql`, here and in the record. A
        `rewind` that raises, as to a snapshot of another database, is none.
        The record has the states the events left and reached as numbers, and
        for each state the one it was made from. It keeps no snapshot: a state
        that is to be gone back to needs a `checkpoint`.

        `max_events` of them are kept, and those that come after are counted
        and not kept. That is the only bound: each statement is kept whole,
        however long. The parameters of a statement are not kept, nor what the
        exception of one with parameters said. Values that are written in a
        statement, or in the message of one without parameters, are in the
        record, which is therefore to be treated as the data is.

        An episode has one record. A second call returns the one there is,
        which goes on with the `max_events` it has. A branch that was made
        before the record was turned on is not in it.
        """
        max_events = operator.index(max_events)
        if max_events < 0:
            raise ValueError("max_events is the number of events to keep, not less than 0")
        if self._record is None:
            database = self._environment.database
            timed, bounded = database.deadline is not None, database.quota_pages is not None
            record = Record(self._current._mark(), max_events, timed, bounded)
            self._number = 1
            self._record = record
        return self._record

    def diff(self):
        """What differs between the base and the snapshot the episode is at,
        as `base.diff(checkpoint())`."""
        return self._environment.base.diff(self._current)

    def stats(self):
        """What the episode did so far, and how far it is from the base, as a
        `dict` with four keys.

        A call of `sql_preview` counts as one of `sql` does.

        `statements` is how many calls of `sql` handed their statement to
        SQLite, whatever became of it: one that fails, is refused, is stopped
        by the deadline or is over a limit or the quota counts as one that
        returns does. A call that raises before that does not count: its
        statement is not a `str` or has a NUL character, its parameters are
        not a sequence or a mapping of values SQLite has, a limit of a preview
        is not a number it can be, or there was no connection to be had. Too
        few or too many parameters are found by asking SQLite, so that call
        counts.

        `refused` is how many of `statements` the policy refused: those that
        raised `SqliteError` with the code `SQLITE_AUTH`, or with the message
        `not authorized to use function`. A `SAVEPOINT` that a page quota
        refuses is among them.

        `sql_seconds` is the time spent inside `sql`, from the start of each
        call to its end. The wait for a connection, one of the pool or a new
        one, is in it, and so are the calls that are not in `statements`. The
        time between two calls is not.

        `pages_changed` is how many pages of 4 KiB of the snapshot the
        episode is at are not shared with the base. It says what was copied
        and not which rows differ, and is not the memory the episode holds
        alone: a checkpoint or a branch may share these pages.

        The first three are of the work: `rewind` and `reset` keep them, and
        a `branch` starts at zero. The last is of where the episode is and
        moves with it. A call from another thread is counted too, also one
        whose statement is lost because two ran at once. What a subclass
        does in a `sql` of its own is counted if it calls this one.
        """
        statements, refused, seconds = self._counts.read()
        return {
            "statements": statements,
            "refused": refused,
            "sql_seconds": seconds,
            "pages_changed": self._current._pages_not_shared_with(self._environment.base),
        }
