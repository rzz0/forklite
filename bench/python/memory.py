"""How the memory of one process is read, on Windows and on Linux.

    python bench/python/memory.py        # the self-test

Every figure is what the system says of a process, in bytes and under one of
these words. A system that does not have a figure leaves its word out.

    word            Windows                 Linux
    resident        the working set         VmRSS
    private         PrivateWorkingSetSize   RssAnon: resident and of no other process
    committed       PrivateUsage            -: promised to the process, resident or not
    in proportion   -                       Pss: a shared page divided among its users

What a library counts as allocated is a figure of another kind: `allocated` has
the pages of forklite. The memory of the process is more by the interpreter, by
what the allocator has not given back, and by what the library holds beside the
pages it counts: a page has two counters with it, and the heap rounds the block
up. So what a base costs is read from what loading it added to the process, next
to what it added on another way to hold the base, and not from this count.

A peak is `committed` and `resident` on Windows and `resident` on Linux. The
system keeps the highest of the whole life of a process, so a phase needs a
count that starts with it: a new job object on Windows, which has the peak of
what is committed, and `clear_refs` on Linux. Where the system refuses that, the
peak of a phase is given only if it rose above the one from before it.

`four_points` reads the memory of a process that runs tests. Nothing here
samples from a thread, and no time is taken.
"""

import ctypes
import gc
import mmap
import multiprocessing
import os
import sys
import tempfile
import traceback
from collections import deque

MIB = 1024 * 1024
LIMIT = 600  # seconds to wait for a process
NOT_ABOVE_LOAD = "not above the load peak"
NOT_ABOVE_IMPORTS = "not above the peak of the imports"

if sys.platform == "win32":
    from ctypes import wintypes

    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _kernel32.GetCurrentProcess.restype = wintypes.HANDLE
    _kernel32.OpenProcess.restype = wintypes.HANDLE
    _kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    _kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    _kernel32.K32GetProcessMemoryInfo.argtypes = [
        wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD,
    ]
    _kernel32.CreateJobObjectW.restype = wintypes.HANDLE
    _kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
    _kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    _kernel32.QueryInformationJobObject.argtypes = [
        wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD, ctypes.c_void_p,
    ]
    _QUERY_LIMITED_INFORMATION = 0x1000
    _EXTENDED_LIMIT_INFORMATION = 9

    class _Counters(ctypes.Structure):
        """PROCESS_MEMORY_COUNTERS_EX2. The last two came with a late Windows 10."""

        _fields_ = [
            ("cb", wintypes.DWORD),
            ("PageFaultCount", wintypes.DWORD),
            ("PeakWorkingSetSize", ctypes.c_size_t),
            ("WorkingSetSize", ctypes.c_size_t),
            ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
            ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
            ("PagefileUsage", ctypes.c_size_t),
            ("PeakPagefileUsage", ctypes.c_size_t),
            ("PrivateUsage", ctypes.c_size_t),
            ("PrivateWorkingSetSize", ctypes.c_size_t),
            ("SharedCommitUsage", ctypes.c_uint64),
        ]

    class _JobLimits(ctypes.Structure):
        """JOBOBJECT_EXTENDED_LIMIT_INFORMATION. Only the peaks are read."""

        _fields_ = [
            ("PerProcessUserTimeLimit", ctypes.c_int64),
            ("PerJobUserTimeLimit", ctypes.c_int64),
            ("LimitFlags", wintypes.DWORD),
            ("MinimumWorkingSetSize", ctypes.c_size_t),
            ("MaximumWorkingSetSize", ctypes.c_size_t),
            ("ActiveProcessLimit", wintypes.DWORD),
            ("Affinity", ctypes.c_size_t),
            ("PriorityClass", wintypes.DWORD),
            ("SchedulingClass", wintypes.DWORD),
            ("IoInfo", ctypes.c_uint64 * 6),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]

    class _MemoryStatus(ctypes.Structure):
        """MEMORYSTATUSEX."""

        _fields_ = [
            ("dwLength", wintypes.DWORD),
            ("dwMemoryLoad", wintypes.DWORD),
            ("ullTotalPhys", ctypes.c_uint64),
            ("ullAvailPhys", ctypes.c_uint64),
            ("ullTotalPageFile", ctypes.c_uint64),
            ("ullAvailPageFile", ctypes.c_uint64),
            ("ullTotalVirtual", ctypes.c_uint64),
            ("ullAvailVirtual", ctypes.c_uint64),
            ("ullAvailExtendedVirtual", ctypes.c_uint64),
        ]

    def _checked(ok):
        if not ok:
            raise ctypes.WinError(ctypes.get_last_error())
        return ok

    def _counters(pid=None):
        """The counters, and whether PrivateWorkingSetSize is one of them."""
        handle = _kernel32.GetCurrentProcess()
        if pid is not None:
            handle = _checked(_kernel32.OpenProcess(_QUERY_LIMITED_INFORMATION, False, pid))
        counters = _Counters()
        ex2, ex = ctypes.sizeof(_Counters), _Counters.PrivateWorkingSetSize.offset
        try:
            for size in (ex2, ex):
                counters.cb = size
                if _kernel32.K32GetProcessMemoryInfo(handle, ctypes.byref(counters), size):
                    return counters, size == ex2
            raise ctypes.WinError(ctypes.get_last_error())
        finally:
            if pid is not None:
                _kernel32.CloseHandle(handle)

    def read(pid=None):
        """What a process holds now: this one, or the one with this id."""
        counters, has_private = _counters(pid)
        found = {"resident": counters.WorkingSetSize, "committed": counters.PrivateUsage}
        if has_private:
            found["private"] = counters.PrivateWorkingSetSize
        return found

    def lifetime_peak():
        """The highest this process ever was."""
        counters, _ = _counters()
        return {"committed": counters.PeakPagefileUsage, "resident": counters.PeakWorkingSetSize}

    def _new_count():
        """Starts a count and returns what reads the peaks it has.

        A process can join a job inside the one it is in, so each phase has a
        job of its own. A process started in the phase would be in it too.
        """
        job = _checked(_kernel32.CreateJobObjectW(None, None))
        if not _kernel32.AssignProcessToJobObject(job, _kernel32.GetCurrentProcess()):
            error = ctypes.WinError(ctypes.get_last_error())
            _kernel32.CloseHandle(job)
            raise error

        def peaks():
            limits = _JobLimits()
            _checked(_kernel32.QueryInformationJobObject(
                job, _EXTENDED_LIMIT_INFORMATION, ctypes.byref(limits), ctypes.sizeof(limits), None
            ))
            return {"committed": limits.PeakProcessMemoryUsed}

        return peaks

    def free():
        """The memory a new process can have: what is free, or what may be committed if less."""
        status = _MemoryStatus(dwLength=ctypes.sizeof(_MemoryStatus))
        _checked(_kernel32.GlobalMemoryStatusEx(ctypes.byref(status)))
        return min(status.ullAvailPhys, status.ullAvailPageFile)

    def processor_times():
        """How long the processors were idle, and how long there was, since the start."""
        idle, kernel, user = ctypes.c_uint64(), ctypes.c_uint64(), ctypes.c_uint64()
        _checked(_kernel32.GetSystemTimes(*map(ctypes.byref, (idle, kernel, user))))
        return idle.value, kernel.value + user.value  # the kernel's has the idle one in it

elif sys.platform == "linux":

    def _kilobytes(path, *names):
        """The lines `Name:  123 kB` of a file of /proc, in bytes."""
        with open(path, encoding="ascii", errors="replace") as lines:
            found = dict(line.split(":", 1) for line in lines if ":" in line)
        if not found.keys() >= set(names):
            raise ProcessLookupError(f"{path} lacks one of {names}, as that of a dead process")
        return [int(found[name].split()[0]) * 1024 for name in names]

    def read(pid=None):
        """What a process holds now: this one, or the one with this id."""
        proc = f"/proc/{pid or 'self'}"
        resident, private = _kilobytes(f"{proc}/status", "VmRSS", "RssAnon")
        (proportion,) = _kilobytes(f"{proc}/smaps_rollup", "Pss")
        return {"resident": resident, "private": private, "in proportion": proportion}

    def lifetime_peak():
        """The highest this process ever was, or since the last count that was started."""
        (peak,) = _kilobytes("/proc/self/status", "VmHWM")
        return {"resident": peak}

    def _new_count():
        """Starts a count and returns what reads the peaks it has."""
        with open("/proc/self/clear_refs", "w", encoding="ascii") as clear:
            clear.write("5")
        return lifetime_peak

    def free():
        """The memory a new process can have without swapping, as the kernel estimates it."""
        (available,) = _kilobytes("/proc/meminfo", "MemAvailable")
        return available

    def processor_times():
        """How long the processors were idle, and how long there was, since the start."""
        with open("/proc/stat", encoding="ascii") as lines:
            times = [int(time) for time in lines.readline().split()[1:9]]
        return times[3] + times[4], sum(times)

else:
    raise SystemExit(f"memory.py reads the memory of Windows and Linux, not of {sys.platform}")


def allocated():
    """The pages forklite counts in this process, in bytes. None if it is not imported."""
    forklite = sys.modules.get("forklite")
    return forklite and forklite.Database().stats()["live_pages"] * 4096


def rose(before, now, otherwise):
    """The peaks of `now`, and the words `otherwise` for one no higher than that of `before`."""
    return {word: peak if peak > before[word] else otherwise for word, peak in now.items()}


def phase(new_count=_new_count):
    """Starts a phase. The function it returns gives the peaks from here to its call."""
    before = lifetime_peak()
    try:
        counted = new_count()
    except OSError:
        counted = dict
    return lambda: rose(before, lifetime_peak(), NOT_ABOVE_LOAD) | counted()


def four_points(load, way, test, tests, held=1):
    """The memory of this process, at four points of running `tests` tests.

    `load()` returns the base. `way` is how a test gets its state, two callables:
    `give(base)` returns a state and `take_back(state)` ends it. `test(state,
    number)` is the test. The state of a test is taken back before the next one
    is given, or after `held` tests, so that the third point has the last `held`
    states in it and the fourth none.

    Call it by `in_fresh_process`, once in a process.
    """
    give, take_back = way
    points = {}

    def point(name):
        gc.collect()
        points[name] = read() | {"allocated": allocated()}

    point("after the imports")
    imports = lifetime_peak()
    base = load()
    peak_of_load = rose(imports, lifetime_peak(), NOT_ABOVE_IMPORTS)
    point("after the load")
    peak_of_tests = phase()
    states = deque()
    for number in range(tests):
        if len(states) == held:
            take_back(states.popleft())
        states.append(give(base))
        test(states[-1], number)
    peak_of_tests = peak_of_tests()
    point("after the tests")
    while states:
        take_back(states.popleft())
    point("after what the tests made is dropped")
    return {"points": points, "peak of the load": peak_of_load, "peak of the tests": peak_of_tests}


def receive(pipe, limit=LIMIT):
    """What the process at the other end sends. An OSError or EOFError if nothing comes."""
    if not pipe.poll(limit):
        raise TimeoutError(f"no answer in {limit} s")
    return pipe.recv()


def end(process, limit=LIMIT):
    """Waits for the end of a process that was told to end."""
    process.join(limit)
    if process.exitcode != 0:
        if process.exitcode is None:
            process.kill()
            raise TimeoutError(f"no end in {limit} s")
        raise ChildProcessError(f"exit code {process.exitcode}")


def _answer(pipe, function, args):
    try:
        pipe.send((True, function(*args)))
    except BaseException:
        pipe.send((False, traceback.format_exc()))


def in_fresh_process(function, *args, limit=LIMIT):
    """What `function(*args)` returns in a new interpreter, which is no copy of this one.

    The new process imports the module `function` is in, and that of each
    callable in `args`: none of them can be a lambda.
    """
    context = multiprocessing.get_context("spawn")
    ours, theirs = context.Pipe()
    process = context.Process(target=_answer, args=(theirs, function, args))
    process.start()
    theirs.close()
    try:
        worked, answer = receive(ours, limit)
        end(process)
    except (EOFError, OSError) as error:
        process.kill()
        worked, answer = False, f"{type(error).__name__} {error}"
    if not worked:
        raise RuntimeError(f"in the process of {function.__name__}: {answer}")
    return answer


# The self-test: memory of a known size, and what is read of it.


def _touched(mib):
    """So many MiB, each page written to."""
    block = bytearray(mib * MIB)
    block[::4096] = b"x" * len(block[::4096])
    return block


def _refused():
    raise OSError("no count of its own")


def _two_phases(new_count):
    """The peaks above the start of a phase of 300 MiB and of one of 100, with 50 held in both."""
    kept = _touched(50)
    found = []
    for mib in (300, 100):
        start, peaks = read(), phase(new_count)
        _touched(mib)
        found.append({
            word: peak if isinstance(peak, str) else peak - start[word]
            for word, peak in peaks().items()
        })
    del kept
    return found


def _held_and_given_back():
    """What 100 MiB add to each word: asked for, written to, given back."""
    before = read()
    block = bytes(100 * MIB)  # the system backs these zeros when they are touched
    asked = read()
    del block
    block = _touched(100)
    written = read()
    del block
    return [{word: now[word] - before[word] for word in now} for now in (asked, written, read())]


def _maps(path, pipe):
    """Reads every page of a file it maps, and waits."""
    before = read()
    with open(path, "rb") as file, mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as pages:
        sum(pages[::4096])
        pipe.send((os.getpid(), before))
        pipe.recv()


def _shared():
    """What a file of 100 MiB that two processes map adds to both together."""
    context = multiprocessing.get_context("spawn")
    with tempfile.TemporaryDirectory() as directory:
        path = os.path.join(directory, "shared")
        with open(path, "wb") as file:
            file.write(_touched(100))
        pipes, processes = [], []
        for _ in range(2):
            ours, theirs = context.Pipe()
            processes.append(context.Process(target=_maps, args=(path, theirs), daemon=True))
            processes[-1].start()
            theirs.close()
            pipes.append(ours)
        started = [receive(pipe) for pipe in pipes]
        now = [(read(pid), before) for pid, before in started]
        for pipe, process in zip(pipes, processes):
            pipe.send("end")
            end(process)
    return {word: sum(after[word] - before[word] for after, before in now) for word in now[0][0]}


def self_test(say=print):
    """Reads memory of a known size. True if every figure is within 10 MiB of it."""
    counted = "committed" if sys.platform == "win32" else "resident"
    results = []

    def expect(what, figure, mib):
        if isinstance(figure, str) or isinstance(mib, str):
            right, shown = figure == mib, figure
        else:
            right, shown = abs(figure - mib * MIB) <= 10 * MIB, f"{figure / MIB:.1f} MiB"
        results.append(right)
        say(f"{'ok   ' if right else 'WRONG'}  {what}: {shown}, expected {mib}")

    first, second = in_fresh_process(_two_phases, _new_count)
    expect(f"peak of a phase of 300 MiB, {counted}", first[counted], 300)
    expect(f"peak of a phase of 100 MiB after it, {counted}", second[counted], 100)
    first, second = in_fresh_process(_two_phases, _refused)
    expect("the first phase, with no count of its own", first[counted], 300)
    expect("the second, with no count of its own", second[counted], NOT_ABOVE_LOAD)

    asked, written, given_back = in_fresh_process(_held_and_given_back)
    for word in written:
        expect(f"100 MiB asked for, {word}", asked[word], 100 if word == "committed" else 0)
        expect(f"100 MiB written to, {word}", written[word], 100)
        expect(f"100 MiB given back, {word}", given_back[word], 0)

    shared = {"resident": 200, "private": 0, "committed": 0, "in proportion": 100}
    for word, figure in in_fresh_process(_shared).items():
        expect(f"a file of 100 MiB that two processes map, sum of {word}", figure, shared[word])
    return all(results)


if __name__ == "__main__":
    sys.exit(not self_test())
