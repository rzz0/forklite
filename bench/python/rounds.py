"""Runs cells in rounds, in an order a seed shuffles, and writes them down.

A cell opens something once and then takes samples of it. A sample is a
tuple, one number for each of the cell's figures: nanoseconds, times a second
or bytes. A word stands in the place of a number there is not. Each cell is
first tried a few times. From that come the count of its samples, the same in
every round, and the estimate of the run; a cell that would take too long is
listed as not run, with what one sample took. Nothing is removed from what was
measured.
"""

import gc
import math
import random
import statistics
import time
from contextlib import contextmanager, suppress
from dataclasses import dataclass, field
from typing import Callable

import machine
from processes import public

TRIED = 3  # samples in the try of a cell, after one that is not counted
# Of each call of `run`, the bytes that the copies of its ways write to the disk, in
# the tries and in all the rounds.
COPIES = []


@dataclass
class Cell:
    group: str
    name: str
    # Makes what is measured. Returns `sample(i)`, and `end()`, which checks
    # what has to hold after the last sample and lets go of everything.
    open: Callable = None
    # (count, seconds): the first count whose samples fit in the seconds.
    counts: tuple = ((1000, 10), (100, 10), (10, 30))
    figures: tuple = ("",)
    # "ns", or "/s" or "MiB", which take one sample a round. A cell whose sample is
    # a process has a tuple, with "time", "/s" or "MiB" for each figure.
    unit: str | tuple = "ns"
    not_run: str = ""
    # Where a whole sample is too much for a try: tries less, and returns the
    # seconds a sample will take. The cell then has one sample a round.
    guess: Callable = None
    # The bytes of the copies of a file that opening the cell and taking so many samples
    # write to the disk. Of a guess it is asked with none.
    copies: Callable = lambda samples: 0
    count: int = 0
    cost: float = 0.0  # seconds of one round, as far as the tries tell
    rounds: list = field(default_factory=list)


def time_of(ns):
    for unit, size in [("ns", 1), ("us", 1e3), ("ms", 1e6)]:
        if ns < 1000 * size:
            break
    else:
        unit, size = "s", 1e9
    return f"{ns / size:.0f} {unit}" if unit == "ns" else f"{ns / size:.4g} {unit}"


def unit_of(cell, figure):
    return cell.unit if isinstance(cell.unit, str) else cell.unit[figure]


def in_words(unit, value):
    if isinstance(value, str):
        return value
    if unit in ("ns", "time"):
        return time_of(value)
    return f"{value:.0f} /s" if unit == "/s" else f"{value / 2**20:.1f} MiB"


def percentile(ordered, of):
    """The smallest sample that at least `of` in a hundred do not exceed."""
    return ordered[math.ceil(of * len(ordered) / 100) - 1]


def told(samples, unit):
    """The numbers of one round. With under a hundred samples no
    percentile above the median is given."""
    if unit != "ns":
        [one] = samples
        return {"": one}
    ordered = sorted(samples)
    numbers = {"p50": percentile(ordered, 50)}
    if len(ordered) >= 100:
        numbers |= {"p95": percentile(ordered, 95), "p99": percentile(ordered, 99)}
    return numbers | {"max": ordered[-1], "mean": statistics.fmean(ordered)}


def over_rounds(unit, values):
    """The median of the rounds, the least and the most."""
    numbers = [value for value in values if not isinstance(value, str)]
    if not numbers:
        return values[0]
    of = statistics.median(numbers), min(numbers), max(numbers)
    middle, least, most = (in_words(unit, value) for value in of)
    left = f" in {len(numbers)} of {len(values)} rounds" if len(numbers) < len(values) else ""
    return f"{middle} [{least} .. {most}]{left}"


@contextmanager
def opened(cell):
    """The `sample` of a cell, and its `end` after. Where a sample fails, that
    is what is told, and not what its end then finds."""
    sample, end = cell.open()
    try:
        yield sample
    except BaseException:
        with suppress(Exception, SystemExit):
            end()
        raise
    end()


def take(cell, count):
    """Opens the cell and takes `count` samples. Python's collector of cycles
    is off meanwhile, as it is in `timeit`."""
    with opened(cell) as sample:
        gc.collect()
        gc.disable()
        try:
            return [sample(i) for i in range(count)]
        finally:
            gc.enable()


class DoesNotFit(Exception):
    """Raised by a cell that cannot be run now; its text says why."""


def in_a_try(cell):
    """How many samples a try takes."""
    if cell.guess:
        return 0
    return TRIED + 1 if cell.unit == "ns" else 1


def try_out(cell):
    if cell.guess:
        cell.count, cell.cost = 1, cell.guess()
        return
    began = time.perf_counter()
    took = []
    with opened(cell) as sample:
        for i in range(in_a_try(cell)):
            before = time.perf_counter()
            sample(i)
            took.append(time.perf_counter() - before)
    one = statistics.median(took[1:] or took)
    around = max(time.perf_counter() - began - sum(took), 0)
    for count, seconds in cell.counts:
        if one * count <= seconds:
            cell.count, cell.cost = count, around + one * count
            return
    count, seconds = cell.counts[-1]
    cell.not_run = (
        f"not run: one took {time_of(one * 1e9)} when tried, and {count} would take "
        f"{one * count:.0f} s of each round, over the {seconds} s allowed"
    )


def run(cells, rounds, seed, wait, say, estimate_only=False):
    """Tries the cells, runs them in `rounds` rounds and says it all, a line
    at a time, to `say`. An estimate returns the minutes of the rounds."""
    width = max(len(cell.name) for cell in cells)

    def line(cell, tail):
        return f"  {cell.name:<{width}}  {tail}"

    def saying_why(cell, act, *given):
        """A cell that fails ends the run, and the record says which and why."""
        try:
            return act(*given)
        except DoesNotFit:
            raise
        except BaseException as error:
            why = public((str(error).strip().splitlines() or [""])[-1])
            say(f"# FAILED: {cell.group}: {cell.name}: {type(error).__name__} {why}")
            raise

    say("# each cell tried a few times, which gives the counts and nothing else")
    tries = 0
    for cell in cells:
        if not cell.not_run:
            tries += cell.copies(in_a_try(cell))
            try:
                saying_why(cell, try_out, cell)
            except DoesNotFit as why:
                cell.not_run = f"not run: {why}"
        what = cell.not_run or f"n={cell.count}, {cell.cost:.1f} s a round"
        say(line(cell, f"{what}  ({cell.group})"))
    ready = [cell for cell in cells if not cell.not_run]
    minutes = rounds * sum(cell.cost for cell in ready) / 60
    say(f"# estimate: {minutes:.1f} minutes for {rounds} rounds of {len(ready)} cells")
    copies = rounds * sum(cell.copies(cell.count) for cell in ready)
    COPIES.append(tries + copies)
    say(
        f"# the copies of a file write about {copies / 1e9:.1f} GB to the disk in the "
        f"rounds, and {tries / 1e9:.1f} in the tries"
    )
    if estimate_only:
        return minutes

    for number in range(1, rounds + 1):
        say(f"# round {number}, processors in use before it: {machine.in_use(wait)}")
        others, began = machine.Others(), time.perf_counter()
        random.Random(f"{seed} {number}").shuffle(ready)
        for cell in ready:
            try:
                samples = saying_why(cell, take, cell, cell.count)
            except DoesNotFit as why:
                say(line(cell, f"not run in this round: {why}  ({cell.group})"))
                continue
            cell.rounds.append(
                [told(of, unit_of(cell, at)) for at, of in enumerate(zip(*samples))]
            )
            for at, (figure, numbers) in enumerate(zip(cell.figures, cell.rounds[-1])):
                unit = unit_of(cell, at)
                tail = "  ".join(f"{k} {in_words(unit, v)}".strip() for k, v in numbers.items())
                name = f"{figure}: {tail}" if figure else tail
                say(line(cell, f"{name}  (n={cell.count})  ({cell.group})"))
        took = time.perf_counter() - began
        # A cell that is a process of its own is another one to this.
        apart = cells[0].unit == "MiB" or isinstance(cells[0].unit, tuple)
        who = "other processes, the measured among them," if apart else "other processes"
        say(f"# round {number} took {took:.0f} s; used by {who} in it: {others.share()}")

    say(f"# summary: the median of {rounds} rounds [the least .. the most]")
    for group in dict.fromkeys(cell.group for cell in cells):
        say(f"## {group}")
        for cell in cells:
            if cell.group != group:
                continue
            if not cell.rounds:
                say(line(cell, cell.not_run or "not run: it did not fit in any round"))
                continue
            ran = f"n={cell.count}"
            if len(cell.rounds) < rounds:
                ran += f", in {len(cell.rounds)} of the rounds"
            for at, figure in enumerate(cell.figures):
                tail = []
                unit = unit_of(cell, at)
                for key in cell.rounds[0][at]:
                    tail.append(f"{key} {over_rounds(unit, [r[at][key] for r in cell.rounds])}")
                tail[0] = tail[0].strip()
                if figure:
                    tail[0] = f"{figure}: {tail[0]}"
                say(line(cell, "  ".join(tail) + f"  ({ran})"))
