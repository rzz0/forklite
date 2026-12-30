"""What reaches the disk: which paths are allowed, the copy of a database that
is there, and the making of a new file. Nothing here writes to a file that was
there before."""

import contextlib
import os
import sqlite3
import time
from pathlib import Path

from .errors import Refused

# The files SQLite keeps beside a database. One of them that is there when a
# database is made under its name would be taken for that database's own.
COMPANIONS = ("-journal", "-wal", "-shm")

# The names Windows gives to devices, with any ending.
DEVICES = {"con", "prn", "aux", "nul", "conin$", "conout$"} | {
    f"{port}{number}" for port in ("com", "lpt") for number in "0123456789¹²³"
}


class Folders:
    """The folders a server was given. A path is allowed when it leads into
    one of them after every link in it was followed."""

    def __init__(self, folders):
        self.roots = []
        # Each folder as it was given and as it is with its links followed.
        self._spelled = []
        for folder in folders:
            root = Path(folder).resolve(strict=True)
            if not root.is_dir():
                raise NotADirectoryError(f"{folder} is not a folder")
            self.roots.append(root)
            self._spelled += [Path(os.path.abspath(folder)), root]
        if not self.roots:
            raise ValueError("a server needs at least one folder")

    def existing(self, text):
        """The path of a file that is there, to read."""
        with _path_errors():
            path = self._inside(text)
            if not path.exists():
                raise Refused(f"there is no file {path}")
            # A pipe would keep the reader waiting with no end.
            if not path.is_file():
                raise Refused(f"{path} is not a file")
            return path

    def new(self, text):
        """The path of a file that is not there yet, to write."""
        with _path_errors():
            return self._new(text)

    def _new(self, text):
        path = self._inside(text)
        _refuse_name(path.name)
        if not path.parent.is_dir():
            raise Refused(f"there is no folder {path.parent}; this server does not make folders")
        if os.path.lexists(path):
            raise Refused(f"{path} is there already and is never replaced; give a new name")
        for ending in COMPANIONS:
            beside = path.with_name(path.name + ending)
            if os.path.lexists(beside):
                raise Refused(
                    f"{beside} is there, and SQLite would take it for a part of the new database; "
                    "give another name"
                )
        return path

    def _inside(self, text):
        # Half of a surrogate pair is no text, and only Windows takes it in a name.
        if not text or any(ord(c) < 32 or 0xD800 <= ord(c) < 0xE000 for c in text):
            raise Refused("the path is empty or has a character that no name has")
        path = Path(text)
        if os.name == "nt":
            for part in path.parts[1:] if path.anchor else path.parts:
                if part != "..":
                    _refuse_name(part)
        if not path.is_absolute():
            if len(self.roots) > 1:
                raise Refused(f"give the whole path, in one of these folders: {self._names()}")
            path = self.roots[0] / path
        # By its text first. To follow a path is to open it, and on Windows the
        # path may name another computer, which would be spoken to.
        spelled = Path(os.path.normpath(path))
        if any(spelled.is_relative_to(folder) for folder in self._spelled):
            path = path.resolve()
            if any(path != root and path.is_relative_to(root) for root in self.roots):
                return path
        raise Refused(f"{text} is outside the folders of this server: {self._names()}")

    def _names(self):
        return ", ".join(str(root) for root in self.roots)


@contextlib.contextmanager
def _path_errors():
    """What the system says of a path it cannot follow, such as one too long."""
    try:
        yield
    except (OSError, RuntimeError, ValueError) as error:
        raise Refused(f"the path cannot be used: {error}") from error


def _refuse_name(name):
    """Refuses the names that on Windows are not those of a file of their own.
    `shop.db:x` is a hidden stream inside `shop.db`. An export refuses them on
    every system, since the file may be taken to another."""
    if ":" in name:
        raise Refused(f"{name!r} has a colon, which on Windows leads into another file")
    if name.split(".")[0].rstrip(" ").lower() in DEVICES:
        raise Refused(f"{name!r} is the name of a device on Windows")
    if name.endswith((".", " ")):
        raise Refused(f"{name!r} ends with a dot or a space, which Windows takes away")
    if name.lower().endswith(COMPANIONS):
        raise Refused(f"{name!r} is a name SQLite uses for a file it keeps beside a database")


def copy_database(path, *, max_bytes, wait):
    """The database at `path` as it was last committed, as bytes that forklite
    reads. `wait` is how many seconds to wait for a program that has it locked.

    The copy is SQLite's own backup, on a connection that only reads: the file
    may be in WAL mode, with what was committed still beside it.
    """
    _refuse_size(path.stat().st_size, max_bytes)
    give_up = time.monotonic() + wait

    def waited(_status, _remaining, _total):
        # Python's backup tries again with no end while the file is locked.
        if time.monotonic() > give_up:
            raise TimeoutError

    # On Windows a share is `file://server/...`, whose server SQLite refuses.
    address = path.as_uri()
    if not address.startswith("file:///"):
        address = address.replace("file://", "file:////", 1)
    try:
        with (
            contextlib.closing(
                sqlite3.connect(f"{address}?mode=ro", uri=True, timeout=0)
            ) as source,
            contextlib.closing(sqlite3.connect(":memory:")) as copy,
        ):
            # In one step, so that it is of one moment.
            source.backup(copy, pages=-1, progress=waited, sleep=0.05)
            (size,) = copy.execute(
                "SELECT page_count * page_size FROM pragma_page_count, pragma_page_size"
            ).fetchone()
            _refuse_size(size, max_bytes)
            image = bytearray(copy.serialize())
    except TimeoutError:
        raise Refused(
            f"{path.name} is in use: another program has kept it locked for {wait:g} s; try again "
            "when that program is done"
        ) from None
    except (sqlite3.Error, OSError) as error:
        raise Refused(_why_not_copied(path, error)) from error
    # The copy of a database in WAL mode says so in these two bytes, and
    # forklite refuses it. It has no WAL: all of it is in the image.
    if len(image) >= 100:
        image[18:20] = b"\x01\x01"
    return bytes(image)


def _refuse_size(size, max_bytes):
    if size > max_bytes:
        raise Refused(
            f"the database has {size} bytes and this server opens up to {max_bytes}; the person "
            "who started it sets that limit"
        )


def _why_not_copied(path, error):
    code = getattr(error, "sqlite_errorcode", None)
    primary = None if code is None else code & 0xFF
    if primary == sqlite3.SQLITE_NOTADB:
        return f"{path.name} is not a SQLite database, or it is encrypted"
    if primary == sqlite3.SQLITE_READONLY:
        return (
            f"the last program that wrote to {path.name} was cut in the middle; open the database "
            "with that program once, so that it is put right, and try again"
        )
    if primary in (sqlite3.SQLITE_BUSY, sqlite3.SQLITE_LOCKED):
        return f"{path.name} is in use by another program; try again when it is done"
    return f"{path.name} could not be copied: {error}"


def write_new(path, data):
    """Writes `data` to a file that this call makes. One that is there, or
    that another program makes at that moment, is left as it is."""
    try:
        file = open(path, "xb")
    except FileExistsError:
        raise Refused(f"{path} is there already and is never replaced; give a new name") from None
    except OSError as error:
        raise Refused(f"{path} could not be made: {error}") from error
    try:
        with file:
            file.write(data)
            file.flush()
            os.fsync(file.fileno())
    except BaseException as error:
        with contextlib.suppress(OSError):
            path.unlink()
        if isinstance(error, OSError):
            raise Refused(f"{path} could not be written: {error}") from error
        raise
