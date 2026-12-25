"""What many processes cost that each load one base: time to load, and memory.

    python bench/python/processes.py BASE.db [BASE.db ...] --commit SHA --note TEXT
    python bench/python/processes.py SMALL.db --commit SHA --trial

Run it with the Python of an environment that has a release wheel of forklite,
and with nothing else running. `--commit` is the commit the wheel was built at,
which a wheel does not say, and `--note` what else the machine was doing. A run
writes one file, by default `bench/results/python/processes_<system>.txt`, and
never over one that is there. It has no path in it, no name of the user or of the
computer, no model of this machine's processor and no build of its system: what
`--note` says of them is taken out. A trial takes bases of up to 100 MiB and writes
to `bench/out/python/`.

A cell is one base, one arm and a number of processes. The processes are started
fresh and import the same modules. Then each loads the base, all at once, and
when the last has it each does the same reads, all at once. A cell runs in every
round, in an order drawn anew from the seed, once for the time and once, in
other processes, for the memory: between the steps they wait, and this process
reads the memory of all of them in one sweep (memory.py). The rows every process
read are held to those of the file by a checksum, made when the clock has stopped.

The file has a head, a ROW for each cell of each round with the figure of every
process, and tables with the median of the rounds and [the least .. the most].
"""

import argparse
import datetime
import functools
import hashlib
import importlib.metadata
import mmap
import multiprocessing
import os
import platform
import random
import re
import sqlite3
import statistics
import sys
import time
import zlib
from contextlib import closing
from pathlib import Path
from urllib.parse import quote

import forklite
import memory
from memory import MIB, receive

HERE = Path(__file__).resolve().parent
POINT_READS = 1_000
NOT_ABOVE = memory.NOT_ABOVE_IMPORTS
RESERVE = 1024 * MIB  # of what is free, kept out of what the processes may take


# The arms: each opens the base at a path, and returns what holds it and how to
# query it. All read on one connection that is kept, which is what someone who
# reads many rows does: with forklite that is a fork, and not a query of the
# snapshot, which takes a connection from the pool for each call. All have read
# the schema when they return: a fork does as it opens, and SQLite when it is
# first asked for a table.


def forked(database):
    fork = database.head.fork()
    return (database, fork), fork.query


def load(path):
    return forked(forklite.load(path))


def loads(path):
    return forked(forklite.loads(Path(path).read_bytes()))


def fetching(connection):
    connection.execute("SELECT 1 FROM sqlite_schema LIMIT 1").fetchall()
    return connection, lambda sql, params: connection.execute(sql, params).fetchall()


def deserialize_bytes(path):
    connection = sqlite3.connect(":memory:")
    connection.deserialize(Path(path).read_bytes())
    return fetching(connection)


def deserialize_mapping(path):
    """SQLite copies from the pages of the file, with no `bytes` in between."""
    connection = sqlite3.connect(":memory:")
    with open(path, "rb") as file, mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as pages:
        connection.deserialize(pages)
    return fetching(connection)


def immutable(path):
    """The standard module on the file itself. `Path.as_uri` would import more in one arm alone."""
    root = "" if path.startswith("/") else "/"
    return sqlite3.connect(f"file://{root}{quote(path, safe='/:')}?immutable=1", uri=True)


def mapped(path):
    connection = immutable(path)
    size = os.path.getsize(path)
    (granted,) = connection.execute(f"PRAGMA mmap_size={size}").fetchone()
    if granted < size:
        raise RuntimeError(f"this SQLite maps {granted} bytes at most, and the base has {size}")
    return fetching(connection)


ARMS = {
    "forklite.load": load,
    "forklite.loads": loads,
    "deserialize, mapping": deserialize_mapping,
    "deserialize, bytes": deserialize_bytes,
    "stock on the file": mapped,
}
MAP_THE_FILE = ("deserialize, mapping", "stock on the file")


def checksum_of(answers):
    checksum = 0
    for rows in answers:
        checksum = zlib.crc32(repr(rows).encode(), checksum)
    return checksum


def reads_of(path):
    """The reads every process does: rows spread over all tables, and one table whole.

    They are drawn from a seed of their own, so they are the same in every run.
    With them is the checksum of their rows, as the standard module reads them.
    """
    rng = random.Random(0)
    with closing(immutable(path.resolve().as_posix())) as stock:
        names = stock.execute(
            "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type = 'table'"
            " AND NOT wr AND name NOT LIKE 'sqlite!_%' ESCAPE '!' ORDER BY name"
        ).fetchall()
        spans = []
        for (name,) in names:
            table = '"' + name.replace('"', '""') + '"'
            columns = [d[0] for d in stock.execute(f"SELECT * FROM {table} LIMIT 0").description]
            free = {"rowid", "_rowid_", "oid"} - {column.lower() for column in columns}
            if not free:
                continue  # its columns took every name of its rowid
            rowid = max(free)
            low, high = stock.execute(
                f"SELECT (SELECT min({rowid}) FROM {table}), (SELECT max({rowid}) FROM {table})"
            ).fetchone()
            if low is not None:
                spans.append((table, columns[-1], rowid, low, high))
        if not spans:
            raise SystemExit(f"{path.name} has no table with a rowid and rows in it")
        reads = []
        for _ in range(POINT_READS):
            table, _, rowid, low, high = rng.choice(spans)
            sql = f"SELECT * FROM {table} WHERE {rowid} >= ? ORDER BY {rowid} LIMIT 1"
            reads.append((sql, (rng.randint(low, high),)))
        table, last, *_ = spans[0]
        last = '"' + last.replace('"', '""') + '"'
        reads.append((f"SELECT count(*), total(length({last})) FROM {table} NOT INDEXED", ()))
        return reads, checksum_of(stock.execute(*read).fetchall() for read in reads)


class WorkerFailed(Exception):
    """What a process of a cell raised: the name of its class and its text."""


def worker(pipe, *cell):
    """One process of a cell."""
    try:
        steps(pipe, *cell)
    except Exception as error:
        pipe.send(WorkerFailed(f"{type(error).__name__} {error}"))
        raise


def steps(pipe, path, arm, reads, kind):
    """Takes each step when it is told to, and says when it is done."""
    pipe.send(os.getpid())
    if kind == "memory":
        imports = memory.lifetime_peak()
    pipe.recv()
    start = time.perf_counter_ns()
    base, query = ARMS[arm](path)
    took = time.perf_counter_ns() - start
    if kind == "memory":
        peak = memory.rose(imports, memory.lifetime_peak(), NOT_ABOVE)
        pipe.send((peak, memory.allocated()))
    else:
        pipe.send(took)
    pipe.recv()
    answers = (query(sql, params) for sql, params in reads)
    if kind == "time":
        start = time.perf_counter_ns()
        answers = list(answers)
        took = time.perf_counter_ns() - start
    checksum = checksum_of(answers)
    pipe.send((took if kind == "time" else memory.allocated(), checksum))
    pipe.recv()
    del base


def run_cell(path, arm, count, kind, reads):
    """The figures of one cell, for each (step, word) one of every process, and the checksums."""
    context = multiprocessing.get_context("spawn")
    place = path.resolve().as_posix()
    processes, pipes = [], []

    def tell():
        for pipe in pipes:
            pipe.send(None)

    def answers():
        found = [receive(pipe) for pipe in pipes]
        for answer in found:
            if isinstance(answer, WorkerFailed):
                raise answer
        return found

    try:
        for _ in range(count):
            ours, theirs = context.Pipe()
            process = context.Process(target=worker, args=(theirs, place, arm, reads, kind))
            process.start()
            theirs.close()
            processes.append(process)
            pipes.append(ours)
        pids = answers()
        if kind == "time":
            tell()
            loaded = answers()
            tell()
            took, checksums = zip(*answers())
            found = {("load", "ms"): loaded, ("the reads", "ms"): took}
        else:
            found = {}

            def sweep(step):
                now = [memory.read(pid) for pid in pids]
                for word in now[0]:
                    found[step, word] = [figures[word] for figures in now]

            def count_pages(step, pages):
                if arm.startswith("forklite"):
                    found[step, "allocated"] = pages

            sweep("after the imports")
            tell()
            peaks, pages = zip(*answers())
            sweep("after the load")
            count_pages("after the load", pages)
            count_pages("added by the load", pages)
            for word in memory.read():
                before, after = found["after the imports", word], found["after the load", word]
                found["added by the load", word] = [b - a for a, b in zip(before, after)]
            for word in peaks[0]:
                found["peak of the load", word] = [peak[word] for peak in peaks]
            tell()
            pages, checksums = zip(*answers())
            sweep("after the reads")
            count_pages("after the reads", pages)
        tell()
        for process in processes:
            memory.end(process)
        return found, set(checksums)
    finally:
        for process in processes:
            process.kill()
            process.join()


def need_of(found, shared):
    """The most one process held for itself, of what the system counts against what is free.

    Pages of the file that are mapped, `shared` bytes at most, are of the cache of
    the system. What is committed has none of them. On Linux the peak has.
    """
    after = "committed" if ("after the load", "committed") in found else "private"
    peak, less = ("committed", 0) if after == "committed" else ("resident", shared)
    held = found["after the load", after] + found["after the reads", after]
    peaks = [figure - less for figure in found["peak of the load", peak] if figure != NOT_ABOVE]
    return max(held + peaks)


def busy():
    """The share of the processors in use, over a second."""
    idle, there = memory.processor_times()
    time.sleep(1)
    now_idle, now_there = memory.processor_times()
    return 1 - (now_idle - idle) / (now_there - there)


def head(args, digests):
    module = Path(sys.modules["forklite._forklite"].__file__)
    # A digest can have any number in it, so `public` is not for one.
    a_digest = re.fullmatch("[0-9a-f]{7,64}", args.commit)
    commit = args.commit if a_digest else public(args.commit)
    lines = [
        f"recorded: {datetime.datetime.now(datetime.UTC):%Y-%m-%dT%H:%M:%SZ}"
        + (", a trial: no result" if args.trial else ""),
        f"system: {system()}, {platform.machine()}, {os.cpu_count()} logical processors",
        f"memory a new process could have at the start: {memory.free() / 1024 / MIB:.0f} GiB",
        f"python: {platform.python_version()}",
        f"sqlite of python: {sqlite3.sqlite_version}",
        f"sqlite of forklite: {forklite.sqlite_version()}",
        f"wheel: forklite {importlib.metadata.version('forklite')},"
        f" built at commit {commit} (as given), sha256 of its module {digest(module)}",
        f"order: seed {args.seed}, {args.rounds} rounds",
        f"reads of each process: {POINT_READS} rows by rowid over all tables, and one table whole,"
        " on one connection that is kept",
        f"also running: {public(args.note or 'not said')}",
    ]
    lines += [
        f"base: {public(base.name)}, {base.stat().st_size / MIB:.1f} MiB, sha256 {sha256}"
        for base, sha256 in digests.items()
    ]
    return lines


def digest(path):
    with open(path, "rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()[:16]


def system():
    """The family and the version of the system, and no more of it."""
    if sys.platform == "win32":
        return f"Windows {platform.release()}"
    try:
        release = platform.freedesktop_os_release()
    except OSError:
        return "Linux"
    return f"{release['NAME']} {release.get('VERSION_ID', '')}".strip()


# What has a slash in it and is no path.
NO_PATHS = r"(?<![\w\\/.:~-])(I|read|w|n|and|24)/(O|write|o|a|or|7)(?![\w\\/-])"


@functools.cache
def processor():
    """The name of the processor of this machine, for `public` alone: it is never written."""
    try:
        if sys.platform == "win32":
            import winreg

            key = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"
            with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, key) as cpu:
                return winreg.QueryValueEx(cpu, "ProcessorNameString")[0]
        with open("/proc/cpuinfo", encoding="utf-8") as lines:
            names = [line.split(":", 1)[1] for line in lines if line.startswith("model name")]
            return names[0] if names else ""
    except OSError:
        return ""


def models(name):
    """Patterns for the parts with a digit of the name of a processor, however they are joined."""
    words = re.findall(r"\w+", name)
    for number in re.findall(r"\d{3,}", name):
        yield rf"(?<!\d){number}(?!\d)[^\W_]*"
    for before, word in zip(["", *words], words):
        if len(word) > 3 and re.search(r"\d", word) and not word.isdigit():
            yield re.escape(word)
        elif re.search(r"\d", word) and not word.isdigit():
            yield rf"(?<!\w){word}(?!\w)"
        elif word.isdigit() and before.isalpha():  # `Family 1`, `family1` and `F1`
            yield rf"(?<![^\W\d_])(?:{before}|{before[0]})[\W_]*{word}(?!\d)"


def public(text):
    """The text with no directory in it, no name of the user or of the computer,
    and neither the model of this machine's processor nor the build of its system.
    Those of another machine it does not know.

    Records are published. Of a path the name of the file is left. Where a path
    is not in quotes, what is between the first and the last separator goes too.
    """
    text = re.sub(NO_PATHS, "\\1\0\\2", text, flags=re.IGNORECASE)
    text = re.sub(r"""(['"])(?:(?!\1).)*[\\/]""", r"\1", text)
    text = re.sub(r"""[^\s'"]*[\\/](?:.*[\\/])?""", "", text)
    names = [os.environ.get(name, "") for name in ("USERNAME", "USER", "LOGNAME")]
    names += [Path.home().name, platform.node(), platform.node().split(".")[0]]
    for name in sorted(filter(None, names), key=len, reverse=True):
        text = re.sub(re.escape(name), "(name)", text, flags=re.IGNORECASE)
    if sys.platform == "win32":
        builds = [platform.version(), platform.version().split(".")[-1]]
    else:
        builds = [platform.version(), platform.release()]
    for build in filter(None, builds):
        text = re.sub(rf"(?<!\d){re.escape(build)}(?:\.\d+)*(?!\d)", "(build)", text)
    for model in models(processor()):
        text = re.sub(model, "(processor)", text, flags=re.IGNORECASE)
    return text.replace("\0", "/")


# The tables. A figure of a round is `each`, the median of its processes, and
# with it the one that says what all of them cost together.

SCALE = {"ms": 1e6}
TOGETHER = {
    "ms": ("the last", max),
    "private": ("all", sum),
    "committed": ("all", sum),
    "in proportion": ("all", sum),
    "allocated": ("all", sum),
    "resident": ("all, a shared page counted in each", sum),
}


def over_rounds(rounds, combine, scale):
    """The text for the figures of some rounds, each with one of every process.

    A process can have words in the place of a peak: they are counted beside the
    figures of the others.
    """
    words = [figure for figures in rounds for figure in figures if isinstance(figure, str)]
    numbers = [[figure for figure in figures if not isinstance(figure, str)] for figures in rounds]
    values = [combine(figures) / scale for figures in numbers if figures]
    if not values:
        return words[0]
    text = f"{statistics.median(values):.1f} [{min(values):.1f} .. {max(values):.1f}]"
    if words:
        text += f" ({len(words)} of {sum(map(len, rounds))} processes: {words[0]})"
    return text


def table(cells, count):
    """The lines of one table. `cells` has, for each arm, what each round found, or why not."""
    ran = {arm: [one for one in found if isinstance(one, dict)] for arm, found in cells.items()}
    labels = dict.fromkeys(label for found in ran.values() for one in found for label in one)
    lines = [["", *cells]]
    if not labels:
        lines.append(["", *(found[0] for found in cells.values())])
    for step, word in labels:
        together, combine = TOGETHER[word]
        kinds = [("each", statistics.median)]
        if count > 1 and step != "peak of the load":  # peaks of two moments have no sum
            kinds.append((together, combine))
        for kind, combine in kinds:
            line = [f"{step}, {word}{'' if word == 'ms' else ' MiB'}, {kind}"]
            for arm, found in ran.items():
                figures = [one[step, word] for one in found if (step, word) in one]
                text = over_rounds(figures, combine, SCALE.get(word, MIB)) if figures else "-"
                if not found:
                    text = cells[arm][0]
                elif len(found) < len(cells[arm]):
                    text += f" ({len(found)} of {len(cells[arm])} rounds)"
                line.append(text)
            lines.append(line)
    widths = [max(map(len, column)) for column in zip(*lines)]
    return ["  ".join(t.ljust(w) for t, w in zip(line, widths)).rstrip() for line in lines]


def arguments():
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("bases", nargs="+", type=Path, metavar="BASE.db")
    parser.add_argument("--commit", required=True, help="the commit the wheel was built at")
    parser.add_argument("--processes", nargs="+", type=int, help="1 4 12, and 1 4 in a trial")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--seed", type=int, default=1, help="of the order of the cells")
    parser.add_argument("--note", help="what else the machine was doing, in plain words with no /")
    parser.add_argument("--out", type=Path)
    parser.add_argument("--trial", action="store_true", help="to see that it works, on 100 MB")
    args = parser.parse_args()
    args.processes = args.processes or ([1, 4] if args.trial else [1, 4, 12])
    if not args.note and not args.trial:
        parser.error("--note: say what else the machine is doing, or that it is nothing")
    if args.rounds < 3:
        parser.error("three rounds at least")
    if len({public(base.name) for base in args.bases}) < len(args.bases):
        parser.error("two bases have one name")
    for base in args.bases:
        with open(base, "rb") as file:
            if file.read(20)[18:] != b"\x01\x01":
                parser.error(f"{base.name} is no SQLite database, or is one in WAL mode")
        if args.trial and base.stat().st_size > 100 * MIB:
            parser.error(f"{base.name} is over 100 MiB, too much for a trial")
    origin = importlib.metadata.distribution("forklite").read_text("direct_url.json") or ""
    if '"editable": true' in origin:
        parser.error("the forklite of this environment is no wheel, but a build in place")
    if args.out is None:
        now = datetime.datetime.now(datetime.UTC)
        args.out = (
            HERE.parent / "out" / "python" / f"processes_trial_{now:%Y%m%dT%H%M%S}.txt"
            if args.trial
            else HERE.parent / "results" / "python" / f"processes_{platform.system().lower()}.txt"
        )
    if args.out.exists():
        parser.error(f"{args.out.name} is there: give every run a file of its own")
    return args


def main():
    args = arguments()
    began = time.monotonic()
    failed, hung = False, set()
    digests = {base: digest(base) for base in args.bases}
    reads, needs = {base: reads_of(base) for base in args.bases}, {}
    self_test = []
    if not memory.self_test(self_test.append):
        print(*self_test, "the self-test failed: nothing was measured", sep="\n", file=sys.stderr)
        return 1
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with open(args.out, "x", encoding="utf-8", newline="\n") as out:

        def say(line):
            print(line, flush=True)
            print(line, file=out, flush=True)

        def attempt(base, arm, count, kind, round, need):
            """Runs a cell and writes its rows. Returns what it found, or in a word why nothing."""
            nonlocal failed
            row = (
                f"ROW\texp=processes\tkind={kind}\tbase={public(base.name)}\tround={round}"
                f"\tprocesses={count}\tarm={arm}\t"
            )
            if arm in hung:
                say(f"{row}not run: a process of this arm hung before in this run")
                return "not run: hung before"
            free = memory.free()
            if count * need > free - RESERVE:
                left = f"{free / MIB / 1024:.0f} GiB free, {RESERVE // MIB // 1024} of them kept"
                say(f"{row}not run: {count} x {need / MIB:.0f} MiB do not fit in {left}")
                return "not run: does not fit"
            print(f"running {kind}, {base.name}, {count} x {arm}", file=sys.stderr, flush=True)
            try:
                found, checksums = run_cell(base, arm, count, kind, reads[base][0])
            except (EOFError, OSError, WorkerFailed) as error:
                failed = True
                if isinstance(error, TimeoutError):
                    hung.add(arm)
                why = f"{type(error).__name__} {public(' '.join(str(error).split()))}".strip()
                say(f"{row}failed: a process died or did not answer ({why})")
                return "failed"
            if checksums != {reads[base][1]}:
                failed = True
                say(f"{row}failed: the rows it read are not those of the file")
                return "failed"
            for step in dict.fromkeys(step for step, _ in found):
                texts = [
                    f"{'ns' if word == 'ms' else word.replace(' ', '_') + '_bytes'}"
                    f"={','.join(map(str, figures))}"
                    for (of, word), figures in found.items()
                    if of == step
                ]
                say("\t".join([f"{row}step={step}", *texts]))
            return found

        for line in head(args, digests):
            say(f"# {line}")
        say("# the self-test of memory.py")
        for line in self_test:
            say(f"#   {public(line)}")

        say("# round 0: one process of each arm, for what one takes. It is in no table")
        for base in args.bases:
            for arm in ARMS:
                guess = 2 * base.stat().st_size + 100 * MIB
                found = attempt(base, arm, 1, "memory", 0, guess)
                shared = base.stat().st_size if arm in MAP_THE_FILE else 0
                needs[base, arm] = need_of(found, shared) if isinstance(found, dict) else guess

        cells = [
            (kind, base, count, arm)
            for kind in ("time", "memory")
            for base in args.bases
            for count in args.processes
            for arm in ARMS
        ]
        found = {cell: [] for cell in cells}
        order = random.Random(args.seed)
        for round in range(1, args.rounds + 1):
            say(f"# round {round}, processors in use before it: {busy():.0%}")
            order.shuffle(cells)
            for cell in cells:
                kind, base, count, arm = cell
                found[cell].append(attempt(base, arm, count, kind, round, needs[base, arm]))
            say(f"# round {round} ended, processors in use after it: {busy():.0%}")

        say("# median [min .. max] of the rounds; `each` is the median of the processes of a round")
        for base in args.bases:
            for count in args.processes:
                for kind in ("time", "memory"):
                    say(f"# {kind}, {public(base.name)}, processes: {count}")
                    rows = {arm: found[kind, base, count, arm] for arm in ARMS}
                    for line in table(rows, count):
                        say(line)
        for base in args.bases:
            now = digest(base)
            failed = failed or now != digests[base]
            changed = "" if now == digests[base] else ": it changed, and no figure holds"
            say(f"# base at the end: {public(base.name)}, sha256 {now}{changed}")
        ended = "failed: see above" if failed else "complete"
        say(f"# {ended}, {time.monotonic() - began:.0f} s")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
