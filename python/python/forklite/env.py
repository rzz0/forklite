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

The SQL of an episode is held to what its database was opened with: the
policy, the limits on what a statement returns, the deadline and the page
quota. :meth:`Environment.load` and :meth:`Environment.loads` open a database
with a deadline of 30 seconds, the policy ``"dml"`` and a quota of 16,384
pages unless told. ``Environment(database)`` takes a database as it is and
adds nothing: one opened with no deadline has none here.
"""

import operator
import threading
from concurrent.futures import ThreadPoolExecutor

from . import Database, Snapshot
from . import load as _load
from . import loads as _loads

__all__ = ["Environment", "Episode"]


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
        failed = threading.Event()

        def call(episode):
            if failed.is_set():
                return None
            try:
                return task(episode)
            except BaseException:
                failed.set()
                raise

        with ThreadPoolExecutor(max_workers=workers) as pool:
            calls = [pool.submit(call, self.episode()) for _ in range(count)]
        # Every call is over here, or was not made. After a failure the
        # first error in the order of the episodes is raised: a call that
        # was not made has none, and is passed over on the way to it.
        return [made.result() for made in calls]


class Episode:
    """A line of snapshots that starts at the base of its environment, or
    where another episode was if it is a branch of that one.

    An episode is at one snapshot at a time. It is for one thread at a time:
    two threads that run statements on one episode at once each start from
    the snapshot they found, and the statement of one of them is lost.
    """

    __slots__ = ("_current", "_environment")

    def __init__(self, environment):
        if not isinstance(environment, Environment):
            raise TypeError(
                f"an episode is of an Environment, not of {type(environment).__name__}"
            )
        self._environment = environment
        self._current = environment.base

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
        with self._current.begin() as transaction:
            rows = transaction.query(statement, params)
        self._current = transaction.snapshot
        return rows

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
        subclass adds starts anew.
        """
        branch = type(self)(self._environment)
        branch._current = self._current
        return branch

    def rewind(self, snapshot):
        """Puts the episode at `snapshot`, any snapshot of the database of
        its environment.

        What is asked of the snapshot is its database, not where it came
        from: one made by another episode, or by the program itself, is
        taken. A snapshot of another database raises `ValueError`.
        """
        if not isinstance(snapshot, Snapshot):
            raise TypeError(
                f"an episode is rewound to a Snapshot, not to {type(snapshot).__name__}"
            )
        if not snapshot.is_of(self._environment.database):
            raise ValueError("the snapshot is of another database than the episode")
        self._current = snapshot

    def reset(self):
        """Puts the episode at the base of its environment."""
        self._current = self._environment.base

    def diff(self):
        """What differs between the base and the snapshot the episode is at,
        as `base.diff(checkpoint())`."""
        return self._environment.base.diff(self._current)
