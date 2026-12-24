"""What writes snapshots to files of their own, within a budget.

It knows a directory, a name and a snapshot, or the two a failure is between.
What a snapshot is of, whether it is to be kept and what an error of the write
means is for who calls it.
"""

import json
import os
import re
import threading
from datetime import UTC, datetime
from itertools import count
from pathlib import Path

from ._forklite import __version__, sqlite_version

# What `failure.json` says it is. Another number if a reader of this one could
# not read what is written.
_LAYOUT = 1

# The most characters of the path of a file on Windows, unless it was set to
# take more. It is held to everywhere: a directory may be copied there.
_LONGEST_PATH = 259
# What may come after the name of a directory: a number, and the longest name
# SQLite gives a file beside a database that is opened.
_AFTER_A_NAME = len("-281474976710655/before.db-journal")
_LONGEST_NAME = 100
_SHORTEST_CUT = 8

_UNSAFE = re.compile("[^a-z0-9_-]+")
_RESERVED = re.compile("con|prn|aux|nul|com[0-9]|lpt[0-9]")


class Writer:
    """Writes snapshots below `directory`, at most `max_files` files and
    `max_bytes` bytes of them, from any number of threads.

    Each goes into a directory of its own, `<name>/state.db`, which is made
    for it. That is what keeps it off the files of others: `Snapshot.save`
    replaces a file that is there, and a system makes a directory only where
    nothing has the name, whoever asks at the same time. `save` sees to it
    that the file is whole or absent.

    The two snapshots of a failure go into one directory, and count as one
    file with the bytes of both.
    """

    def __init__(self, directory, max_files, max_bytes):
        # The process may change its working directory before a write.
        self._directory = os.path.abspath(Path(directory))
        self._files_left = max_files
        self._bytes_left = max_bytes
        self._turn = threading.RLock()  # for the budget, and for no write
        self.written = []  # the path and the size of each file
        self.left_out_by = {"max_files": 0, "max_bytes": 0}

    @property
    def left_out(self):
        return sum(self.left_out_by.values())

    # An exception can be sent to the thread of a write. It comes as a call
    # returns, as a function begins or as a loop goes round, so between two
    # steps with none of these nothing is lost. The worst one can do is to
    # leave a directory with no file, or less of the budget than there is.

    def write(self, name, snapshot, told):
        """Writes `snapshot` and adds the path of the file to the list `told`,
        or counts it as left out if it is over what is left of the budget.

        An error of the write is raised. One can be raised with the file there
        and its path in `told`, if it came from elsewhere as the write ended.
        """
        self._write(name, snapshot.size_bytes, snapshot.save, "state.db", (), told)

    def write_failure(self, name, before, after, told, note=None):
        """Writes the snapshots a failure is between to `before.db` and
        `after.db`, and then `failure.json`, whose path it adds to the list
        `told`: where that file is, the two are there and whole. If the two
        together are over what is left of the budget, neither is written and
        the failure is counted as left out.

        `name` is any text, such as that of a test. The directory has what of
        it every system takes, cut, in lower case, for some systems take two
        names that differ in case for one. `failure.json` has it whole. It
        also has the number of its layout, the versions of the package and of
        its SQLite, the time in UTC, the bytes of the two files, how many
        failures this writer had left out by then, under the limit they were
        over, and `note`, a short text or `None`. It has no SQL and no changes,
        and its own bytes are not in the budget.

        Call this once the failure is known. Until then its snapshots share
        their pages with others, and nothing is copied.

        An error of the write is raised, as that of `write` is, and is never
        the error of the test. So that it does not take its place, call this
        when that one has been reported, or catch what this raises and tell it
        beside. What was written of the failure is then removed. A file that
        cannot be stays, with no `failure.json`, and in the budget.
        """
        states = {"before.db": before, "after.db": after}
        sizes = {file: snapshot.size_bytes for file, snapshot in states.items()}
        text = json.dumps(
            {
                "layout": _LAYOUT,
                "forklite": __version__,
                "sqlite": sqlite_version(),
                "time": datetime.now(UTC).isoformat(timespec="seconds"),
                "name": name,
                "bytes": sizes,
                "left_out": self.left_out_by,
                "note": note,
            },
            indent=2,
        )

        def fill(path):
            directory = os.path.dirname(path)
            for file, snapshot in states.items():
                snapshot.save(os.path.join(directory, file))
            # Under another name until it is whole.
            with open(f"{path}.tmp", "x", encoding="ascii", newline="\n") as out:
                out.write(f"{text}\n")
            os.rename(f"{path}.tmp", path)

        # No system counts more characters than there are bytes.
        room = _LONGEST_PATH - len(os.fsencode(self._directory)) - 1 - _AFTER_A_NAME
        name = _directory_name(name, max(_SHORTEST_CUT, min(room, _LONGEST_NAME)))
        partial = (*states, "failure.json.tmp")
        self._write(name, sum(sizes.values()), fill, "failure.json", partial, told)

    def _write(self, name, size, fill, last, partial, told):
        """Makes a directory in which `fill(path)` writes the file `last`,
        whole or not at all, and may write those named in `partial` first."""
        if not self._take(size):
            return
        directory = path = None
        there = False
        try:
            os.makedirs(self._directory, exist_ok=True)
            directory = self._new_directory(name)
            path = os.path.join(directory, last)
            fill(path)
            there = True
        finally:
            if there or path is not None and os.path.isfile(path):
                self.written += ((path, size),)
                told += (path,)
            elif directory is None or _is_removed(directory, partial):
                self._give_back(size)

    def _new_directory(self, name):
        """Makes a directory with the name, or with a number after it if
        something has that: the first that is free, or after a hundred of them
        any."""
        for number in count(1):
            if number > 100:
                # Not one after the other, for each would be asked for.
                number = int.from_bytes(os.urandom(6))
            directory = os.path.join(self._directory, name if number == 1 else f"{name}-{number}")
            try:
                os.mkdir(directory)
            except FileExistsError:
                continue
            return directory

    # Before the write and not after it, so that the writes under way are in
    # the budget too.

    def _take(self, size):
        try:
            self._turn.acquire()
            if self._files_left < 1 or self._bytes_left < size:
                self.left_out_by["max_files" if self._files_left < 1 else "max_bytes"] += 1
                return False
            self._files_left -= 1
            self._bytes_left -= size
            return True
        finally:
            self._turn.release()

    def _give_back(self, size):
        try:
            self._turn.acquire()
            self._files_left += 1
            self._bytes_left += size
        finally:
            self._turn.release()


def _directory_name(name, length):
    """What is left of a name for a directory on every system: letters and
    digits of ASCII, `_` and `-`, at most `length` of them, or one more if it
    would be that of a device of Windows."""
    name = _UNSAFE.sub("_", name.lower()).strip("_-")[:length].rstrip("_-") or "unnamed"
    return f"_{name}" if _RESERVED.fullmatch(name) else name


def _is_removed(directory, partial):
    for file in partial:
        try:
            os.unlink(os.path.join(directory, file))
        except OSError:
            pass
    # Not if a write that failed left something in it, which is then in the
    # budget for good: a directory that is not empty is not removed.
    try:
        os.rmdir(directory)
    except OSError:
        return False
    return True
