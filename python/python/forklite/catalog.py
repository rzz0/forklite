"""A directory of database images, each saved under a name and found by it.

    import forklite
    from forklite.catalog import Catalog

    catalog = Catalog("images")
    catalog.put("base", forklite.load("app.db").head)
    image = catalog.get("base")
    db = forklite.load(image.path, policy="dml", deadline=5.0)

A :class:`Catalog` holds no state but the path of its directory, so any
number of threads and processes can use one directory. :meth:`Catalog.get`
gives an :class:`Image`, which says where the file is and what was put, and
opens no database. No option of a database is kept: each is given at `load`.
"""

import errno
import hashlib
import json
import os
import re
import secrets
import stat
import time
from contextlib import suppress
from dataclasses import dataclass

from . import InvalidImageError, Snapshot

if os.name == "nt":
    import msvcrt
else:
    import fcntl

__all__ = ["Catalog", "Image"]

# What is in the directory, for a name and the token of one `put`:
#
#   image-<name>.json             the manifest: which put the name is at
#   image-<name>.<token>/image.db the image that put wrote
#   image-<name>.<token>.tmp      the draft: the manifest of a put under way
#   catalog.lock                  what a call locks for its turn
#
# A name is what its manifest says, and a put is published by its draft being
# renamed to the manifest. Every call takes a turn for what it does to any of
# these, and for looking at them. Only the image and the draft are written
# between two turns, since that can take long, and the put keeps a lock on the
# draft meanwhile. So in a turn whatever is not the current put and has no
# draft, or one that nobody has locked, is of a put that is over: it was
# interrupted, or it failed and has not had the turn in which it clears up.
#
# Both are locks of the system on an open file. It frees them when the file is
# closed or the process ends, in whatever way. That `catalog.lock` is there
# says nothing. Only a child that a process forked in that moment, and that
# outlives it, has the open file and so the lock still.
#
# A file at the place of `image-<name>.<token>`, or a link to a directory, was
# made by no put. It is left alone.
#
# On Windows no order of the steps does without a turn, not even to look. A
# file that is renamed over is not found there for a moment, and one that is
# renamed while another process removes it by its old name can be lost.
#
# The prefix keeps every name clear of those Windows reserves, as `con.json`
# may be, and the form of a name keeps two of them apart on every system.
_NAME = "[a-z0-9](?:[a-z0-9._-]{0,62}[a-z0-9])?"
_TOKEN = "[0-9a-f]{16}"
_IMAGE = "image.db"
# What a put can leave in the directory of its image: that, and the file
# `Snapshot.save` writes before it has the name.
_OF_A_PUT = re.compile(r"image\.db|fork[0-9]{4}\.tmp")

# How long a call waits for its turn, in seconds. A put lists the directory in
# its turn, which is the most of it: a fraction of a second even with tens of
# thousands of images. One that is not over by then is of a process that stands
# still.
_PATIENCE = 60


@dataclass(frozen=True, slots=True)
class Image:
    """An image as it was put: its name, the path of its file, the size of
    the snapshot in bytes and the SHA-256 of those bytes, in hexadecimal."""

    name: str
    path: str
    size_bytes: int
    sha256: str


class Catalog:
    """The images in `directory`, which the first `put` makes if it is not
    there.

    A name is 1 to 64 of the characters ``a-z 0-9 . _ -``, with a letter or a
    digit at both ends. Any other raises `ValueError`, on every system.
    """

    __slots__ = ("_directory",)

    def __init__(self, directory):
        # The process may change its working directory before a call.
        self._directory = os.path.abspath(os.fsdecode(directory))

    def put(self, name, snapshot, *, replace=False):
        """Saves `snapshot` under `name`.

        Raises `FileExistsError` if the name is taken, unless `replace` is
        true: then the name goes from the old image to the new one in one
        step, and the old image is removed after it. One that cannot be
        removed, because it is open on Windows, is left for the next `put` or
        `remove` of the name.

        An `OSError` means that the name is as it was.
        """
        name = _checked(name)
        if not isinstance(snapshot, Snapshot):
            raise TypeError(f"an image is of a Snapshot, not of {type(snapshot).__name__}")
        token = secrets.token_hex(8)
        draft, folder = self._draft(name, token), self._folder(name, token)
        try:
            os.makedirs(self._directory, exist_ok=True)
        except FileExistsError:  # which would say that the name is taken
            raise NotADirectoryError(
                errno.ENOTDIR, "the path of the catalog is not a directory", self._directory
            ) from None
        try:
            with self._in_turn("ab", self._begin, name, draft, replace) as file:
                manifest = {
                    "forklite_image": 1,
                    "name": name,
                    "put": token,
                    "size_bytes": snapshot.size_bytes,
                    # Of the snapshot and not of the file, so that it says what
                    # was to be written whatever became of that.
                    "sha256": hashlib.sha256(snapshot.to_bytes()).hexdigest(),
                }
                json.dump(manifest, file)
                file.flush()
                os.fsync(file.fileno())  # as `save` does for the image
                os.mkdir(folder)
                snapshot.save(os.path.join(folder, _IMAGE))
                self._in_turn("ab", self._publish, name, token, file, replace)
        except TimeoutError:
            # It would wait as long again to clear up. The draft is closed, so
            # the next call for the name does it.
            raise
        except BaseException:
            # The draft is there if and only if it was not published.
            if os.path.lexists(draft):
                with suppress(OSError):
                    self._in_turn("ab", self._discard, name, token)
            raise

    def get(self, name):
        """The `Image` of `name`. It looks at the size of the file and does
        not read it, so it does not check the digest.

        Raises `FileNotFoundError` if no image has the name, and
        `InvalidImageError` if the file is not there with the size that was
        put, or if the manifest is not one this name was given.
        """
        name = _checked(name)
        return self._in_turn("rb", self._get, name)

    def names(self):
        """The names that are taken, sorted."""
        entries = self._in_turn("rb", self._entries)
        found = (re.fullmatch(rf"image-({_NAME})\.json", entry) for entry in entries)
        return sorted(match[1] for match in found if match)

    def remove(self, name):
        """Removes `name` and its image, and what a call for the name that was
        interrupted or failed left.

        Raises `FileNotFoundError` if there is none of these. After any other
        `OSError` the name can be gone and a file be left, such as one that is
        open on Windows: the same call later removes that.
        """
        name = _checked(name)
        if not os.path.isdir(self._directory):
            raise _absent(name)
        self._in_turn("ab", self._remove, name)

    def _in_turn(self, mode, call, *args):
        """Makes the call while it has the directory to itself, but for the
        images that are being written. To look it is enough to read the file,
        and if that is not there nothing was ever put."""
        path = os.path.join(self._directory, "catalog.lock")
        if mode == "rb" and not os.path.exists(path):
            return call(*args)
        # A `with` on the file itself: it is closed wherever an interrupt comes,
        # even if the exception is kept.
        with open(path, mode) as file:
            try:
                end = time.monotonic() + _PATIENCE
                while not _lock(file):
                    if time.monotonic() > end:
                        raise TimeoutError(
                            errno.ETIMEDOUT, "another call has had its turn for a minute", path
                        )
                    time.sleep(0.002)
                return call(*args)
            finally:
                _unlock(file)

    # The rest is for a call that has its turn.

    def _begin(self, name, draft, replace):
        """The draft of a put, open and locked."""
        self._refuse_if_taken(name, replace)
        file = open(draft, "x", encoding="ascii")
        try:
            _lock(file)
            return file
        except BaseException:
            file.close()
            raise

    def _publish(self, name, token, file, replace):
        self._refuse_if_taken(name, replace)
        file.close()  # Windows renames no file that is open
        os.replace(self._draft(name, token), self._manifest(name))
        # It is published, whatever is left of the others.
        with suppress(OSError):
            self._clear(name, self._left(name, token))

    def _get(self, name):
        found = self._read(name)
        if not found:
            raise _absent(name)
        token, size, digest = found
        path = os.path.join(self._folder(name, token), _IMAGE)
        with suppress(OSError):
            if os.path.getsize(path) == size:
                return Image(name, path, size, digest)
        raise InvalidImageError(f"{path} is not there with the {size} bytes that were put")

    def _remove(self, name):
        there = self._read(name)
        if there:
            os.unlink(self._manifest(name))
        left = self._left(name)
        if not there and not left:
            raise _absent(name)
        self._clear(name, left)

    def _refuse_if_taken(self, name, replace):
        if self._read(name) and not replace:
            raise FileExistsError(
                errno.EEXIST, "an image has the name, and replace is false", name
            )

    def _read(self, name):
        """What the manifest of the name says: the token of the put, the size
        and the digest. `None` if there is none."""
        path = self._manifest(name)
        try:
            with open(path, "rb") as file:
                data = file.read(4096)
        except FileNotFoundError:
            return None
        except (IsADirectoryError, PermissionError):  # the second on Windows
            if not os.path.isdir(path):
                raise
            data = b""
        with suppress(ValueError, RecursionError):
            match json.loads(data):
                case {
                    "forklite_image": 1,
                    "name": str(named),
                    "put": str(token),
                    "size_bytes": int(size),
                    "sha256": str(digest),
                } if (
                    # The token becomes a part of a path.
                    named == name
                    and re.fullmatch(_TOKEN, token)
                    and re.fullmatch("[0-9a-f]{64}", digest)
                ):
                    return token, size, digest
        raise InvalidImageError(f"{path} is not a manifest the catalog wrote for {name!r}")

    def _left(self, name, current=None):
        """The tokens of what is left of the name by puts that are over,
        without the `current` one."""
        form = re.compile(rf"image-{re.escape(name)}\.({_TOKEN})(\.tmp)?")
        found = {
            match[1]
            for match in map(form.fullmatch, self._entries())
            if match and (match[2] or _is_directory(self._folder(name, match[1])))
        }
        return [one for one in found if one != current and not _is_locked(self._draft(name, one))]

    def _clear(self, name, tokens):
        """Removes what is left of these puts, and then raises the first error
        there was."""
        first = None
        for token in tokens:
            try:
                self._discard(name, token)
            except OSError as error:
                first = first or error
        if first:
            raise first

    def _discard(self, name, token):
        """Removes the image of a put that is not the current one, and then
        its draft."""
        folder = self._folder(name, token)
        if _is_directory(folder):
            for entry in os.listdir(folder):
                if _OF_A_PUT.fullmatch(entry):
                    os.unlink(os.path.join(folder, entry))
            os.rmdir(folder)
        with suppress(FileNotFoundError):
            os.unlink(self._draft(name, token))

    def _entries(self):
        try:
            return os.listdir(self._directory)
        except FileNotFoundError:
            return []

    def _manifest(self, name):
        return os.path.join(self._directory, f"image-{name}.json")

    def _folder(self, name, token):
        return os.path.join(self._directory, f"image-{name}.{token}")

    def _draft(self, name, token):
        return self._folder(name, token) + ".tmp"


def _checked(name):
    if not isinstance(name, str):
        raise TypeError(f"the name of an image is a str, not {type(name).__name__}")
    match = re.fullmatch(_NAME, name)
    if not match:
        raise ValueError(
            f"{name!r} is not a name for an image: it is 1 to 64 of a-z, 0-9, '.', '_' and '-', "
            "with a letter or a digit at both ends"
        )
    # A plain `str`, whatever a subclass makes of itself in a path.
    return match[0]


def _absent(name):
    return FileNotFoundError(errno.ENOENT, "no image has the name", name)


def _is_directory(path):
    """Whether it is one itself, and not a link to one that can be anywhere."""
    try:
        status = os.lstat(path)
    except FileNotFoundError:
        return False
    # A junction of Windows has the mode of a directory. This bit of its tag
    # says that it stands for another path, as the one of a folder that is kept
    # in step with a cloud does not.
    surrogate = getattr(status, "st_reparse_tag", 0) & 0x20000000
    return stat.S_ISDIR(status.st_mode) and not surrogate


# A lock is of the one opening of the file: another, on another thread as in
# another process, does not get it. Python has no single call for it.


def _lock(file):
    """Locks an open file if nothing else has. Whether it did."""
    try:
        if os.name == "nt":
            file.seek(0, os.SEEK_SET)
            msvcrt.locking(file.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except (BlockingIOError, PermissionError):
        return False
    return True


def _unlock(file):
    # And not only by closing it: a process that was forked in this moment has
    # it open too.
    if os.name == "nt":
        file.seek(0, os.SEEK_SET)
        with suppress(PermissionError):  # it had not locked it
            msvcrt.locking(file.fileno(), msvcrt.LK_UNLCK, 1)
    else:
        fcntl.flock(file, fcntl.LOCK_UN)


def _is_locked(path):
    try:
        with open(path, "rb") as file:
            return not _lock(file)
    except FileNotFoundError:
        return False
