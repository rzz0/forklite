"""Forkable in-memory SQLite databases with copy-on-write snapshots.

A :class:`Database` points at a head :class:`Snapshot`. A snapshot never
changes: running a statement on one returns a new snapshot, and the two share
every page the statement did not write.

    import forklite

    db = forklite.load("app.db")
    base = db.head
    rows = base.query("SELECT name FROM users WHERE id = ?", (1,))
    child = base.execute("UPDATE users SET name = ? WHERE id = ?", ("Ada", 1))
    with base.begin() as tx:
        tx.execute("DELETE FROM users WHERE id = ?", (2,))
        left = tx.query("SELECT count(*) FROM users")
    other = tx.snapshot
    db.promote(child)
    changes = base.diff(child)

``execute`` and ``begin`` run on connections the database keeps and reuses.
A :class:`Fork` is a branch with a connection of its own, for work that holds
one or changes its settings. ``diff`` says what differs between two
snapshots, as a :class:`Diff`.
"""

from ._forklite import (
    ClosedError,
    Database,
    Diff,
    DiffRow,
    Error,
    Fork,
    InvalidImageError,
    SchemaRow,
    Snapshot,
    SqliteError,
    TableDiff,
    Transaction,
    TransactionOpenError,
    __version__,
    load,
    loads,
    sqlite_version,
)

__all__ = [
    "ClosedError",
    "Database",
    "Diff",
    "DiffRow",
    "Error",
    "Fork",
    "InvalidImageError",
    "SchemaRow",
    "Snapshot",
    "SqliteError",
    "TableDiff",
    "Transaction",
    "TransactionOpenError",
    "__version__",
    "load",
    "loads",
    "sqlite_version",
]
