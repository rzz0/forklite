"""Python's own `sqlite3` on a branch of a snapshot.

    import forklite
    from forklite.stdlib import StdlibFork

    base = forklite.load("app.db").head
    fork = StdlibFork(base)
    conn = fork.connect()               # a `sqlite3.Connection`
    ...
    after = fork.snapshot()             # what was committed

The connection is the driver the application ships with, on the SQLite the
application ships with. Only the file under it is of this package: the pages
are shared with the snapshot, and what the connection writes is copied page by
page. So code that takes a connection of `sqlite3` can take this one. For
SQLAlchemy:

    engine = create_engine("sqlite://", creator=fork.connect, poolclass=StaticPool)

What the connection is held to is what holds any other of that module, and
nothing of the database the snapshot is of: no policy, limit, deadline or
quota, and `foreign_keys` is off until it is turned on.

It needs a Python whose `sqlite3` can load extensions, and a fork has one
connection at a time.
"""

import sqlite3

from . import Error, Snapshot, _forklite

__all__ = ["StdlibFork"]

_ENTRY_POINT = "forklite_host_init"
# `sqlite3.LEGACY_TRANSACTION_CONTROL`, which Python 3.11 has no name for.
_LEGACY = -1
_vfs = None


def _the_vfs():
    """The name of the VFS in the SQLite of `sqlite3`, which is told of it the
    first time. It is told by loading the extension module, which is in the
    process already, as an extension of SQLite. SQLite keeps a VFS for the
    whole process, so the connection that loads it is not needed after."""
    global _vfs
    if _vfs is None:
        # Not every Python is built with it.
        if not hasattr(sqlite3.Connection, "enable_load_extension"):
            raise Error(
                "the module sqlite3 of this Python cannot load extensions, which a connection "
                "on a fork needs; use a Python built with --enable-loadable-sqlite-extensions"
            )
        conn = sqlite3.connect(":memory:")
        try:
            conn.enable_load_extension(True)
            # In SQL, as the method takes no entry point before Python 3.12.
            conn.execute("SELECT load_extension(?, ?)", (_forklite.__file__, _ENTRY_POINT))
        finally:
            conn.close()
        _vfs = _forklite._HostFork.vfs_name()
    return _vfs


def _is_closed(conn):
    try:
        # It looks at whether the connection is open, and not at the thread.
        conn.total_changes
    except sqlite3.ProgrammingError:
        return True
    return False


def _held(factory):
    """`factory`, with connections that keep the database they were opened on.

    `deserialize` puts another in its place, and so does a second `__init__`.
    What is written after that is not in the fork, and once the connection is
    closed nothing tells that it happened: a snapshot would be of an older
    state, with no error."""
    if not isinstance(factory, type):
        raise TypeError("the factory of a connection on a fork is a class")

    class Connection(factory):
        def __init__(self, *args, **options):
            if getattr(self, "_forklite_opened", False):
                raise Error("a connection on a fork is opened once")
            self._forklite_opened = True
            super().__init__(*args, **options)

        def deserialize(self, *args, **options):
            raise Error(
                "`deserialize` would put another database in the place of the fork; load the "
                "image with `forklite.loads`, or copy into the fork with `backup`"
            )

    return Connection


class StdlibFork:
    """A writable branch of `snapshot`, for connections of `sqlite3`.

    It is a database that one connection at a time has open. When that is
    closed, the next finds what it committed, as in a file. Nothing written
    here reaches the snapshot or another branch.
    """

    __slots__ = ("_conn", "_fork")

    def __init__(self, snapshot):
        if not isinstance(snapshot, Snapshot):
            raise TypeError(f"a fork is made of a Snapshot, not of {type(snapshot).__name__}")
        self._fork = snapshot._host_fork()
        self._conn = None

    def connect(
        self,
        *,
        timeout=5.0,
        detect_types=0,
        isolation_level="",
        check_same_thread=True,
        factory=sqlite3.Connection,
        cached_statements=128,
        autocommit=_LEGACY,
    ):
        """Opens the database, with the options of `sqlite3.connect` but for
        `database` and `uri`. `autocommit` is of Python 3.12 or newer.

        Raises `Error` while another connection has it open: two would each
        write under the page cache of the other. For a second branch, make
        another `StdlibFork`. A cursor that was left before its last
        row has to be closed before the connection is: in the other order SQLite
        keeps the database open for as long as something refers to the cursor.

        The connection is of a class made from `factory`, which has to be a
        class, and refuses `deserialize`. Do not go past that, with the method
        of `sqlite3.Connection` or in a factory: once such a connection is
        closed, a snapshot is of an older state, with no error. Nor may a
        factory change the name it is given to open.

        The journal is in memory. In another mode that wants a file, a write
        fails with `unable to open database file`. So does one in the
        `__init__` of a factory, which runs before the mode is set, and
        `ATTACH` and `VACUUM INTO` with a plain path: name the VFS of the
        system, as in `file:/data/copy.db?vfs=unix`. Leave `journal_mode=OFF`
        alone: with it a rollback can damage the database, here as in any
        other, and a snapshot taken after that has the damage and no error.
        """
        self._look_for_another_database()
        options = {
            "timeout": timeout,
            "detect_types": detect_types,
            "isolation_level": isolation_level,
            "check_same_thread": check_same_thread,
            "factory": _held(factory),
            "cached_statements": cached_statements,
        }
        if autocommit != _LEGACY:
            options["autocommit"] = autocommit
        vfs = _the_vfs()
        name = self._fork.publish()
        if name is None:
            raise Error(
                "the fork is open on another connection, and has one at a time; close that one, "
                "or make another fork"
            )
        try:
            conn = sqlite3.connect(f"file:{name}?vfs={vfs}", uri=True, **options)
        finally:
            self._fork.unpublish()
        try:
            if not self._fork.is_open():
                raise Error("the factory opened another database than the fork")
            cursor = conn.cursor()
            # One with a row factory of the caller's gives rows of any kind.
            cursor.row_factory = None
            (mode,) = cursor.execute("PRAGMA journal_mode=MEMORY").fetchone()
            cursor.close()
            if mode != "memory":
                raise Error(f"the journal of the connection is in mode {mode}, and not in memory")
        except BaseException:
            conn.close()
            raise
        self._conn = conn
        return conn

    def snapshot(self):
        """What was committed, as a `Snapshot` of the database the first one
        was of. Later writes do not change it.

        Raises `TransactionOpenError` while a transaction that wrote, or
        that began as `IMMEDIATE` or `EXCLUSIVE`, is open, and after a
        write in the exclusive locking mode, until the connection is closed.
        """
        self._look_for_another_database()
        return self._fork.snapshot()

    def _look_for_another_database(self):
        # The connection refuses what does this, but the method of the class
        # `sqlite3.Connection` can still be called on it.
        if self._conn is not None and not self._fork.is_open() and not _is_closed(self._conn):
            raise Error(
                "the connection has another database in the place of the fork, as after "
                "`deserialize`. Load the image with `forklite.loads`"
            )
