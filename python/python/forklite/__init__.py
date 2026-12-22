"""Forkable in-memory SQLite databases with copy-on-write snapshots."""

from ._forklite import __version__, sqlite_version

__all__ = ["__version__", "sqlite_version"]
