"""Merge several runs of run_matrix.sh into one report.

    python bench/summarize.py bench/results/run1.txt bench/results/run2.txt ...

The runs must have the same lines in the same order. Every number that
differs between runs is replaced by `median [min .. max]`.
"""

import re
import sys

NUMBER = re.compile(
    r"(?<![\w.=/])(\d+(?:\.\d+)?)(?: (ns|us|ms|s|B|KiB|MiB|GiB)\b)?(?![\w.])"
)
SCALE = {
    None: 1.0,
    "ns": 1.0,
    "us": 1e3,
    "ms": 1e6,
    "s": 1e9,
    "B": 1.0,
    "KiB": 1024.0,
    "MiB": 1024.0**2,
    "GiB": 1024.0**3,
}


def tokens(line):
    """(start, end, text, value in base units) for every number in the line."""
    return [
        (m.start(), m.end(), m.group(0), float(m.group(1)) * SCALE[m.group(2)])
        for m in NUMBER.finditer(line)
    ]


def skeleton(line):
    return re.sub(r"\s+", " ", NUMBER.sub("#", line)).strip()


def merge(lines):
    parts = [tokens(line) for line in lines]
    if len({len(p) for p in parts}) != 1 or len({skeleton(l) for l in lines}) != 1:
        raise SystemExit("runs disagree on the shape of a line:\n  " + "\n  ".join(lines))
    out, last = [], 0
    first = lines[0]
    for position, (start, end, text, _) in enumerate(parts[0]):
        out.append(first[last:start])
        seen = sorted((p[position][3], p[position][2]) for p in parts)
        if seen[0][0] == seen[-1][0]:
            out.append(text)
        else:
            median = seen[len(seen) // 2][1]
            out.append(f"{median} [{seen[0][1]} .. {seen[-1][1]}]")
        last = end
    out.append(first[last:])
    return "".join(out)


def main(paths):
    runs = [open(path, encoding="utf-8").read().splitlines() for path in paths]
    if len({len(run) for run in runs}) != 1:
        raise SystemExit("runs have different numbers of lines")
    print(f"# median [min .. max] over {len(runs)} runs")
    for lines in zip(*runs):
        print(merge(list(lines)))


if __name__ == "__main__":
    main(sys.argv[1:])
