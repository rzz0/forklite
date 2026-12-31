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
snapshots, as a :class:`Diff`; ``diff_summary`` counts it,
``diff_preview`` shows its first rows, and ``diff_coverage`` says what a diff
looks at.

The SQL of those calls is held to a policy, ``"dml_ddl"`` unless the database
is opened with another: it reads and writes the tables of the database and
changes its schema, and reaches nothing else. What one statement returns is
bounded too, by ``max_rows`` and ``max_bytes``, and one that returns more
raises :class:`LimitError`, as does a ``diff`` that has more.
``query_preview`` gives the first rows of a statement in its place, as a
:class:`QueryPreview` that says whether there are more. A
:class:`Fork` is under no policy and has no limit: it is for SQL the program
wrote itself.

:mod:`forklite.env` is a layer over these for evaluating a program that
writes SQL: one base, and many episodes that each go their own way from it.
:mod:`forklite.catalog` keeps snapshots under names in a directory,
:mod:`forklite.testing` checks in a test which rows changed, and
:mod:`forklite.stdlib` opens a branch as a connection of Python's `sqlite3`.
"""

from ._forklite import (
    ClosedError,
    Database,
    Diff,
    DiffCoverage,
    DiffPreview,
    DiffRow,
    DiffSummary,
    Error,
    Fork,
    InvalidImageError,
    LimitError,
    QueryPreview,
    SchemaRow,
    Snapshot,
    SqliteError,
    TableCoverage,
    TableDiff,
    TablePreview,
    TableSummary,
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
    "DiffCoverage",
    "DiffPreview",
    "DiffRow",
    "DiffSummary",
    "Error",
    "Fork",
    "InvalidImageError",
    "LimitError",
    "QueryPreview",
    "SchemaRow",
    "Snapshot",
    "SqliteError",
    "TableCoverage",
    "TableDiff",
    "TablePreview",
    "TableSummary",
    "Transaction",
    "TransactionOpenError",
    "__version__",
    "load",
    "loads",
    "sqlite_version",
]
