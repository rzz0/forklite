"""What the measurements ran on, and how busy it was. It is published, so it
has no name of the user, of the computer, of its processor or of a directory,
and no build of its system."""

import ctypes
import hashlib
import os
import platform
import sqlite3
import subprocess
import sys
import time
from pathlib import Path

import forklite

from make_wheel import LIBRARY, WORK, digest_of, git
from processes import public, system

WHEEL = WORK / "wheel.txt"


def digest_of_the_package():
    package = Path(forklite.__file__).parent
    files = [f for f in package.rglob("*") if f.is_file() and "__pycache__" not in f.parts]
    return digest_of({f.relative_to(package.parent).as_posix(): f.read_bytes() for f in files})


def wheel():
    """The name and the commit of the wheel, or `None` if what is installed,
    a file of Python included, is not what make_wheel.py built."""
    if not WHEEL.is_file():
        return None
    name, commit, digest = WHEEL.read_text().split()
    return (name, commit) if digest == digest_of_the_package() else None


def scripts():
    """The commit of these scripts, and whether they or the library differ from it."""
    try:
        changed = git("status", "--porcelain", "--", "bench/python", *LIBRARY)
        state = "WITH CHANGES that are not in it" if changed else "with no change"
        return f"{git('rev-parse', 'HEAD')}, {state}"
    except (OSError, subprocess.CalledProcessError):
        return "not known, there is no git here"


def memory_gib():
    """The memory of the machine, rounded."""
    if sys.platform == "win32":
        kilobytes = ctypes.c_uint64()
        ctypes.windll.kernel32.GetPhysicallyInstalledSystemMemory(ctypes.byref(kilobytes))
        return round(kilobytes.value / 2**20)
    return round(os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES") / 2**30)


def plain(note):
    """The note, if nothing would be taken out of it. What stands in the place of a
    word says that the word was there, so such a note is refused and not mended."""
    if public(note) != note:
        sys.exit(
            "--note: something in it is a path, or could tell whose computer this is, "
            "and the record is published: say it in other words, with no /"
        )
    return note


def head(note):
    said = plain(note) if note else "not said"
    built = wheel()
    return [
        f"recorded: {time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())}",
        f"machine: {os.cpu_count()} logical processors, {memory_gib()} GiB of memory",
        f"system: {system()}",
        f"python: {platform.python_version()}",
        f"sqlite of python: {sqlite3.sqlite_version}",
        f"sqlite of forklite: {forklite.sqlite_version()}",
        "wheel: "
        + (f"{built[0]}, library at {built[1]}" if built else "NOT KNOWN, not by make_wheel.py"),
        f"scripts: {scripts()}",
        f"also running: {said}",
    ]


def _processor_seconds():
    """Seconds the processors were busy and seconds there were, since the
    system started, over all of them; or `None` where that is not told."""
    if sys.platform == "win32":
        idle, kernel, user = (ctypes.c_uint64() for _ in range(3))
        ctypes.windll.kernel32.GetSystemTimes(*map(ctypes.byref, (idle, kernel, user)))
        there = kernel.value + user.value  # the idle time is in that of the kernel
        return (there - idle.value) / 1e7, there / 1e7
    if sys.platform == "linux":
        ticks = [int(n) for n in Path("/proc/stat").read_text().splitlines()[0].split()[1:9]]
        there = sum(ticks) / os.sysconf("SC_CLK_TCK")
        return there - (ticks[3] + ticks[4]) / os.sysconf("SC_CLK_TCK"), there
    return None


class Others:
    """How much of the processors something else used while this was open."""

    def __init__(self):
        self.system, self.own = _processor_seconds(), time.process_time()

    def share(self):
        now = _processor_seconds()
        if now is None:
            return "not told by this system"
        there = now[1] - self.system[1]
        used = now[0] - self.system[0] - (time.process_time() - self.own)
        return f"{max(used, 0) / there:.0%}" if there else "not told in so short a time"


def in_use(seconds):
    """What share of the processors is in use while this process waits."""
    others = Others()
    time.sleep(seconds)
    return others.share()
