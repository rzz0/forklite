"""Forkable in-memory SQLite databases with copy-on-write snapshots.

A :class:`Database` points at a head :class:`Snapshot`. A snapshot never
changes, and any number of them can be read at once.

    import forklite

    db = forklite.load("app.db")
    base = db.head
    rows = base.query("SELECT name FROM users WHERE id = ?", (1,))
"""

from ._forklite import (
    Database,
    Error,
    InvalidImageError,
    Snapshot,
    SqliteError,
    __version__,
    load,
    loads,
    sqlite_version,
)

__all__ = [
    "Database",
    "Error",
    "InvalidImageError",
    "Snapshot",
    "SqliteError",
    "__version__",
    "load",
    "loads",
    "sqlite_version",
]
