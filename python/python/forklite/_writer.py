"""What writes snapshots to files of their own, within a budget.

It knows a directory, a name and a snapshot. What the snapshot is of, whether
it is to be kept and what an error of the write means is for who calls it.
"""

import os
import threading
from itertools import count
from pathlib import Path


class Writer:
    """Writes snapshots below `directory`, at most `max_files` files and
    `max_bytes` bytes of them, from any number of threads.

    Each goes into a directory of its own, `<name>/state.db`, which is made
    for it. That is what keeps it off the files of others: `Snapshot.save`
    replaces a file that is there, and a system makes a directory only where
    nothing has the name, whoever asks at the same time. `save` sees to it
    that the file is whole or absent.
    """

    def __init__(self, directory, max_files, max_bytes):
        # The process may change its working directory before a write.
        self._directory = os.path.abspath(Path(directory))
        self._files_left = max_files
        self._bytes_left = max_bytes
        self._turn = threading.RLock()  # for the budget, and for no write
        self.written = []  # the path and the size of each file
        self.left_out = 0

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
        size = snapshot.size_bytes
        if not self._take(size):
            return
        directory = path = None
        there = False
        try:
            os.makedirs(self._directory, exist_ok=True)
            directory = self._new_directory(name)
            path = os.path.join(directory, "state.db")
            snapshot.save(path)
            there = True
        finally:
            if there or path is not None and os.path.isfile(path):
                self.written += ((path, size),)
                told += (path,)
            elif directory is None or _is_removed(directory):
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
                self.left_out += 1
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


def _is_removed(directory):
    # Not if a write that failed left something in it, which is then in the
    # budget for good: a directory that is not empty is not removed.
    try:
        os.rmdir(directory)
    except OSError:
        return False
    return True
