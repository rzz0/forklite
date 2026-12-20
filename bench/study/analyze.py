#!/usr/bin/env python3
"""Turns the raw rows of the cost study into tables and figures.

    python bench/study/analyze.py [step ...]

Works on one results directory: bench/out by default, the place where the
run scripts put a new run, or the one named by STUDY_OUT.

Reads   <results>/study/*.txt
Writes  <results>/tables/*.md    (tables)
        <results>/figures/*.svg  (figures)

The recorded runs are in bench/results (Windows) and bench/results/linux:

    STUDY_OUT=bench/results python bench/study/analyze.py
    STUDY_OUT=bench/results/linux python bench/study/analyze.py

For bench/results the figures go to docs/figures, where the documentation
uses them.

Standard library only. A cell's value is the median over rounds of the
per-round value; the interval is a 95% bootstrap interval of that median
(2,000 resamples of the rounds, fixed seed). With few rounds the interval
is wide and says so; it is not a substitute for more rounds.
"""

import collections
import glob
import math
import os
import random
import statistics

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
RECORDED = os.path.join(ROOT, "bench", "results")
# A relative STUDY_OUT is relative to the repository root, as in the run scripts.
RESULTS = os.path.normpath(os.path.join(ROOT, os.environ.get("STUDY_OUT") or os.path.join("bench", "out")))
RAW = os.path.join(RESULTS, "study")
OUT = os.path.join(RESULTS, "tables")
if os.path.normcase(RESULTS) == os.path.normcase(RECORDED):
    FIGURES = os.path.join(ROOT, "docs", "figures")
else:
    FIGURES = os.path.join(RESULTS, "figures")


# --------------------------------------------------------------------------
# Reading and statistics
# --------------------------------------------------------------------------

def rows(experiment):
    found = []
    for path in sorted(glob.glob(os.path.join(RAW, "*.txt"))):
        with open(path, encoding="utf-8") as handle:
            for line in handle:
                if not line.startswith("ROW\t"):
                    continue
                row = dict(field.split("=", 1) for field in line.rstrip("\n").split("\t")[1:])
                if row.get("exp") == experiment:
                    row["_file"] = os.path.basename(path)
                    found.append(row)
    return found


def interval(values, seed=1):
    """Median and 95% bootstrap interval of the median."""
    values = list(values)
    middle = statistics.median(values)
    if len(values) < 3:
        return middle, min(values), max(values)
    rng = random.Random(seed)
    medians = sorted(
        statistics.median(rng.choices(values, k=len(values))) for _ in range(2000)
    )
    return middle, medians[int(0.025 * 2000)], medians[int(0.975 * 2000) - 1]


def group(found, keys, value):
    cells = collections.defaultdict(list)
    for row in found:
        cells[tuple(row[k] for k in keys)].append(float(row[value]))
    return cells


def least_squares(features, target):
    """Ordinary least squares by the normal equations. Returns the
    coefficients and R squared."""
    n, k = len(features), len(features[0])
    xtx = [[sum(features[r][i] * features[r][j] for r in range(n)) for j in range(k)] for i in range(k)]
    xty = [sum(features[r][i] * target[r] for r in range(n)) for i in range(k)]
    for col in range(k):
        pivot = max(range(col, k), key=lambda r: abs(xtx[r][col]))
        xtx[col], xtx[pivot] = xtx[pivot], xtx[col]
        xty[col], xty[pivot] = xty[pivot], xty[col]
        for r in range(k):
            if r != col and xtx[col][col] != 0:
                factor = xtx[r][col] / xtx[col][col]
                xtx[r] = [a - factor * b for a, b in zip(xtx[r], xtx[col])]
                xty[r] -= factor * xty[col]
    beta = [xty[i] / xtx[i][i] if xtx[i][i] else 0.0 for i in range(k)]
    predicted = [sum(b * x for b, x in zip(beta, row)) for row in features]
    mean = sum(target) / n
    total = sum((y - mean) ** 2 for y in target)
    residual = sum((y - p) ** 2 for y, p in zip(target, predicted))
    return beta, (1 - residual / total if total else 1.0), predicted


def us(nanoseconds):
    value = nanoseconds / 1000
    if value >= 100:
        return f"{value:,.0f}"
    if value >= 10:
        return f"{value:.1f}"
    return f"{value:.2f}"


def cell(values, scale=us):
    middle, low, high = interval(values)
    return f"{scale(middle)} [{scale(low)}, {scale(high)}]"


def write(name, lines):
    os.makedirs(OUT, exist_ok=True)
    with open(os.path.join(OUT, name), "w", encoding="utf-8", newline="\n") as handle:
        handle.write("\n".join(lines) + "\n")
    print("wrote", name)


def table(header, body):
    lines = ["| " + " | ".join(header) + " |", "|" + "|".join("---" for _ in header) + "|"]
    lines += ["| " + " | ".join(str(c) for c in row) + " |" for row in body]
    return lines


# --------------------------------------------------------------------------
# Figures: static SVG, light surface. Colours are the first slots of the
# validated categorical palette of the dataviz reference, in fixed order.
# --------------------------------------------------------------------------

SERIES = ["#257de0", "#f47230", "#00b894", "#f2a600", "#ee7fac", "#008a17", "#6a4ce2", "#ec4647"]
INK, MUTED, GRID = "#191919", "#666666", "#e6e6e6"
FONT = 'font-family="Inter, Segoe UI, Helvetica, Arial, sans-serif"'


def esc(text):
    return str(text).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def nice(value):
    if value >= 1e6:
        return f"{value / 1e6:g}M"
    if value >= 1e3:
        return f"{value / 1e3:g}k"
    return f"{value:g}"


def log_ticks(low, high):
    ticks = []
    exponent = math.floor(math.log10(low))
    while 10 ** exponent <= high * 1.0001:
        if 10 ** exponent >= low * 0.9999:
            ticks.append(10 ** exponent)
        exponent += 1
    return ticks


def line_chart(name, title, x_title, y_title, series, x_log=True, y_log=True, x_labels=None,
               y_format=nice, x_format=nice, width=760, height=440, note=None):
    """series: list of (label, [(x, y)...], dashed). With x_labels the x
    values are positions 0..n-1 and x_labels their tick text."""
    left, right, top, bottom = 70, 215, 56, 58
    plot_w, plot_h = width - left - right, height - top - bottom
    xs = [x for _, points, _ in series for x, _ in points]
    ys = [y for _, points, _ in series for _, y in points]
    x_low, x_high = min(xs), max(xs)
    y_low, y_high = min(ys), max(ys)
    if y_log:
        y_low, y_high = 10 ** math.floor(math.log10(y_low)), 10 ** math.ceil(math.log10(y_high))
    else:
        y_low, y_high = 0, y_high * 1.08

    def sx(x):
        if x_labels is not None:
            return left + plot_w * (x + 0.5) / len(x_labels)
        if x_log:
            return left + plot_w * (math.log10(x) - math.log10(x_low)) / (math.log10(x_high) - math.log10(x_low))
        return left + plot_w * (x - x_low) / (x_high - x_low)

    def sy(y):
        if y_log:
            return top + plot_h * (1 - (math.log10(y) - math.log10(y_low)) / (math.log10(y_high) - math.log10(y_low)))
        return top + plot_h * (1 - (y - y_low) / (y_high - y_low))

    out = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" width="{width}" height="{height}" role="img" aria-label="{esc(title)}">',
           f'<rect width="{width}" height="{height}" fill="#ffffff"/>',
           f'<text x="{left}" y="26" {FONT} font-size="15" font-weight="600" fill="{INK}">{esc(title)}</text>']
    if note:
        out.append(f'<text x="{left}" y="43" {FONT} font-size="11" fill="{MUTED}">{esc(note)}</text>')
    y_ticks = log_ticks(y_low, y_high) if y_log else [y_low + (y_high - y_low) * i / 5 for i in range(6)]
    for tick in y_ticks:
        y = sy(tick)
        out.append(f'<line x1="{left}" x2="{left + plot_w}" y1="{y:.1f}" y2="{y:.1f}" stroke="{GRID}" stroke-width="1"/>')
        out.append(f'<text x="{left - 8}" y="{y + 4:.1f}" {FONT} font-size="11" fill="{MUTED}" text-anchor="end">{esc(y_format(tick))}</text>')
    if x_labels is not None:
        x_ticks = [(i, label) for i, label in enumerate(x_labels)]
    elif x_log:
        x_ticks = [(t, x_format(t)) for t in log_ticks(x_low, x_high)]
    else:
        x_ticks = [(x_low + (x_high - x_low) * i / 5, x_format(x_low + (x_high - x_low) * i / 5)) for i in range(6)]
    for tick, label in x_ticks:
        out.append(f'<text x="{sx(tick):.1f}" y="{top + plot_h + 18}" {FONT} font-size="11" fill="{MUTED}" text-anchor="middle">{esc(label)}</text>')
    out.append(f'<line x1="{left}" x2="{left + plot_w}" y1="{top + plot_h}" y2="{top + plot_h}" stroke="{MUTED}" stroke-width="1"/>')
    out.append(f'<text x="{left + plot_w / 2}" y="{height - 14}" {FONT} font-size="12" fill="{MUTED}" text-anchor="middle">{esc(x_title)}</text>')
    out.append(f'<text transform="translate(16 {top + plot_h / 2}) rotate(-90)" {FONT} font-size="12" fill="{MUTED}" text-anchor="middle">{esc(y_title)}</text>')

    ends = []
    for index, (label, points, dashed) in enumerate(series):
        colour = SERIES[index % len(SERIES)]
        path = " ".join(f"{'M' if i == 0 else 'L'}{sx(x):.1f},{sy(y):.1f}" for i, (x, y) in enumerate(points))
        dash = ' stroke-dasharray="6 4"' if dashed else ""
        out.append(f'<path d="{path}" fill="none" stroke="{colour}" stroke-width="2" stroke-linejoin="round"{dash}/>')
        for x, y in points:
            out.append(f'<circle cx="{sx(x):.1f}" cy="{sy(y):.1f}" r="4" fill="{colour}" stroke="#ffffff" stroke-width="2"/>')
        ends.append([sy(points[-1][1]), label, colour])
    # Direct labels at the line ends, pushed apart so that they never overlap.
    ends.sort()
    for i in range(1, len(ends)):
        ends[i][0] = max(ends[i][0], ends[i - 1][0] + 15)
    overflow = ends[-1][0] - (top + plot_h)
    if overflow > 0:
        for end in ends:
            end[0] -= overflow
    for y, label, colour in ends:
        out.append(f'<rect x="{left + plot_w + 10}" y="{y - 5:.1f}" width="10" height="10" rx="2" fill="{colour}"/>')
        out.append(f'<text x="{left + plot_w + 25}" y="{y + 4:.1f}" {FONT} font-size="11" fill="{INK}">{esc(label)}</text>')
    out.append("</svg>")
    os.makedirs(FIGURES, exist_ok=True)
    with open(os.path.join(FIGURES, name), "w", encoding="utf-8", newline="\n") as handle:
        handle.write("\n".join(out) + "\n")
    print("wrote", name)


def share_bars(name, title, note, bars, parts, width=760):
    """Horizontal bars of shares that sum to 100%. bars: list of
    (label, total_text, [share...]); parts: segment names."""
    left, right, top, row = 200, 110, 96, 34
    plot_w = width - left - right
    height = top + row * len(bars) + 24
    out = [f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" width="{width}" height="{height}" role="img" aria-label="{esc(title)}">',
           f'<rect width="{width}" height="{height}" fill="#ffffff"/>',
           f'<text x="16" y="26" {FONT} font-size="15" font-weight="600" fill="{INK}">{esc(title)}</text>',
           f'<text x="16" y="43" {FONT} font-size="11" fill="{MUTED}">{esc(note)}</text>']
    x = 16
    for index, part in enumerate(parts):
        out.append(f'<rect x="{x}" y="58" width="10" height="10" rx="2" fill="{SERIES[index]}"/>')
        out.append(f'<text x="{x + 14}" y="67" {FONT} font-size="11" fill="{INK}">{esc(part)}</text>')
        x += 22 + 6.1 * len(part)
    out.append(f'<text x="{left + plot_w + 8}" y="{top - 8}" {FONT} font-size="11" fill="{MUTED}">per expansion</text>')
    for r, (label, total, shares) in enumerate(bars):
        y = top + r * row
        out.append(f'<text x="{left - 8}" y="{y + 15}" {FONT} font-size="11" fill="{INK}" text-anchor="end">{esc(label)}</text>')
        cursor = left
        for index, share in enumerate(shares):
            w = plot_w * share
            if w > 2.5:
                out.append(f'<rect x="{cursor + 1:.1f}" y="{y}" width="{w - 2:.1f}" height="20" rx="2" fill="{SERIES[index]}"/>')
                if w > 34:
                    out.append(f'<text x="{cursor + w / 2:.1f}" y="{y + 14}" {FONT} font-size="10" fill="#ffffff" text-anchor="middle" font-weight="600">{share * 100:.0f}%</text>')
            cursor += w
        out.append(f'<text x="{left + plot_w + 8}" y="{y + 15}" {FONT} font-size="11" fill="{INK}">{esc(total)}</text>')
    out.append("</svg>")
    os.makedirs(FIGURES, exist_ok=True)
    with open(os.path.join(FIGURES, name), "w", encoding="utf-8", newline="\n") as handle:
        handle.write("\n".join(out) + "\n")
    print("wrote", name)


# --------------------------------------------------------------------------
# Experiments
# --------------------------------------------------------------------------

SCHEMA_KEYS = ["factor", "tables", "columns", "indexes", "views", "triggers", "fks", "rows", "analyze", "objects", "schema_bytes", "db_bytes"]
SCHEMA_METRICS = ["bare_open", "open_first", "expand_new", "expand_reload", "expand_reuse", "parse_warm", "prepare2", "sql_only"]


def schema():
    found = rows("schema")
    if not found:
        return
    cells = group(found, SCHEMA_KEYS + ["metric"], "p50")
    configs = sorted({key[:-1] for key in cells}, key=lambda k: (k[0], int(k[1]), int(k[2]), int(k[3]), int(k[7]), k[8]))
    rounds = len({row["round"] for row in found})
    lines = [f"# Cost against schema complexity ({rounds} rounds, microseconds, median [95% interval])", "",
             "`bare open` opens and closes a stock in-memory connection with no schema. `new, first query` opens a",
             "connection on a snapshot and reads one row. `expand` is one fork plus a 7-statement transaction:",
             "`new` on a new connection, `reload` on a reused connection whose schema is discarded first, `reuse`",
             "on a reused connection that keeps its schema. `parse` is the schema load alone on an open connection",
             "with a warm page cache. `prepare x2` compiles the two workload statements. `SQL only` is the same",
             "transaction on one dedicated connection with no fork at all.", ""]
    header = ["factor", "tables", "cols", "idx", "view", "trig", "fk", "rows", "analyze", "schema bytes", "db MiB",
              "bare open", "new, first query", "expand new", "expand reload", "expand reuse", "parse", "prepare x2", "SQL only"]
    body = []
    for config in configs:
        body.append(list(config[:10]) + [f"{int(config[10]):,}", f"{int(config[11]) / 2**20:.1f}"]
                    + [cell(cells[config + (m,)]) for m in SCHEMA_METRICS])
        body[-1].pop(9)  # objects is in the regression table, not here
    header_no_objects = header
    lines += table(header_no_objects, body)

    med = {key: statistics.median(values) for key, values in cells.items()}

    # Regression of the schema load on what the schema contains.
    def features(config):
        tables, columns, indexes = int(config[1]), int(config[2]), int(config[3])
        analyzed = int(config[8])
        return [1.0, tables, tables * columns, tables * indexes, tables * int(config[4]),
                tables * int(config[5]), tables * int(config[6]), analyzed * tables * indexes]

    names = ["intercept", "per table", "per column", "per index", "per view", "per trigger",
             "per foreign key (with its column)", "per analysed index (statistics)"]
    lines += ["", "## What the schema load is made of", "",
              "Least squares on relative error (each configuration weighted by the inverse of its measured value,",
              "so that the 1,000-table point does not decide the fit) over the one-factor configurations above. The",
              "`combined` configuration is held out and predicted, as a check that the terms add up. The per-column",
              "term counts every column of every table, so `per table` is the cost of a table beyond its columns.",
              "The view, trigger and foreign-key terms each rest on a single configuration: they are point",
              "estimates. `fit error` is the median and the largest absolute relative error over the fitted",
              "configurations.", ""]
    body = []
    fitted = [c for c in configs if c[0] != "combined"]
    held_out = [c for c in configs if c[0] == "combined"]
    checks = []
    for metric in ["parse_warm", "open_first", "expand_reload"]:
        y = [med[c + (metric,)] for c in fitted]
        x = [[v / target for v in features(c)] for c, target in zip(fitted, y)]
        beta, _, _ = least_squares(x, [1.0] * len(y))
        errors = sorted(abs(sum(b * v for b, v in zip(beta, features(c))) / target - 1) for c, target in zip(fitted, y))
        body.append([metric] + [f"{b / 1000:.2f}" for b in beta]
                    + [f"{statistics.median(errors) * 100:.1f}% / {errors[-1] * 100:.1f}%"])
        for c in held_out:
            predicted = sum(b * v for b, v in zip(beta, features(c)))
            measured = med[c + (metric,)]
            checks.append([metric, us(predicted), us(measured), f"{(predicted / measured - 1) * 100:+.0f}%"])
    lines += table(["target (us)"] + names + ["fit error, median / max"], body)
    if checks:
        lines += ["", "Held-out `combined` configuration (100 tables, 16 columns, 4 indexes, a view, a trigger and a",
                  "foreign key per table, statistics):", ""]
        lines += table(["target", "predicted (us)", "measured (us)", "error"], checks)
    # How much of the fit is real: leave-one-out, and a rival with fewer terms.
    def relative_fit(feature, train, metric):
        y = [med[c + (metric,)] for c in train]
        beta, _, _ = least_squares([[v / target for v in feature(c)] for c, target in zip(train, y)], [1.0] * len(y))
        return lambda c: sum(b * v for b, v in zip(beta, feature(c)))

    def bytes_features(config):
        return [1.0, float(config[10]), int(config[8]) * int(config[1]) * int(config[3])]

    lines += ["", "## How much the fit can be trusted", "",
              "Leave-one-out: each fitted configuration is predicted by a model fitted without it. A configuration",
              "that is the only one in which a feature is non-zero cannot be left out (its coefficient would be",
              "undetermined), so it is skipped and counted. `counts` is the eight-term model above; `bytes` is a",
              "three-term rival: intercept, bytes of schema text, analysed indexes.", ""]
    body = []
    for metric in ["parse_warm", "open_first"]:
        for label, feature in [("counts (8 terms)", features), ("bytes (3 terms)", bytes_features)]:
            errors, skipped = [], 0
            for left in fitted:
                train = [c for c in fitted if c != left]
                width = len(feature(left))
                if any(feature(left)[i] != 0 and all(feature(c)[i] == 0 for c in train) for i in range(width)):
                    skipped += 1
                    continue
                errors.append(abs(relative_fit(feature, train, metric)(left) / med[left + (metric,)] - 1))
            errors.sort()
            model = relative_fit(feature, fitted, metric)
            inside = sorted(abs(model(c) / med[c + (metric,)] - 1) for c in fitted)
            held = "; ".join(f"{(model(c) / med[c + (metric,)] - 1) * 100:+.0f}%" for c in held_out)
            body.append([metric, label, f"{statistics.median(inside) * 100:.1f}% / {inside[-1] * 100:.1f}%",
                         f"{statistics.median(errors) * 100:.1f}% / {errors[-1] * 100:.1f}%", f"{len(errors)} of {len(fitted)}",
                         skipped, held])
    lines += table(["target", "model", "fit error, median / max", "leave-one-out error, median / max",
                    "configurations left out in turn", "skipped", "held-out `combined`"], body)
    reuse = [med[c + ("expand_reuse",)] for c in configs]
    lines += ["", f"`expand reuse` over all {len(configs)} configurations: {us(min(reuse))} to {us(max(reuse))} µs."]

    lines += ["", "## One predictor at a time", ""]
    body = []
    for metric in ["parse_warm", "open_first"]:
        for label, pick, subset in [
            ("schema bytes, configurations without statistics", lambda c: float(c[10]), [c for c in configs if c[8] == "0"]),
            ("schema bytes, all configurations", lambda c: float(c[10]), configs),
            ("number of tables, `tables` factor only", lambda c: float(c[1]), [c for c in configs if c[0] == "tables"]),
            ("database bytes, all configurations", lambda c: float(c[11]), configs),
        ]:
            beta, r2, _ = least_squares([[1.0, pick(c)] for c in subset], [med[c + (metric,)] for c in subset])
            body.append([metric, label, len(subset), f"{beta[0] / 1000:.1f}", f"{beta[1]:.2f}", f"{r2:.4f}"])
    lines += table(["target", "predictor", "configurations", "intercept (us)", "slope (ns per unit)", "R2"], body)

    lines += ["", "## Share of a new connection's first query that is schema load", ""]
    body = []
    for config in configs:
        if config[0] in ("tables", "analyze", "combined"):
            share = med[config + ("parse_warm",)] / med[config + ("open_first",)]
            saved = med[config + ("expand_new",)] / med[config + ("expand_reuse",)]
            reload_gain = med[config + ("expand_new",)] / med[config + ("expand_reload",)]
            body.append([config[0], config[1], config[3], config[8], f"{share * 100:.0f}%", f"{saved:.1f}x", f"{reload_gain:.2f}x"])
    lines += table(["factor", "tables", "idx", "analyze", "parse / new first query", "expand new / expand reuse",
                    "expand new / expand reload"], body)
    write("schema.md", lines)

    by_tables = sorted((c for c in configs if c[0] == "tables"), key=lambda c: int(c[1]))
    series = [(label, [(int(c[1]), med[c + (metric,)] / 1000) for c in by_tables], False) for label, metric in [
        ("new connection per expansion", "expand_new"),
        ("reused, schema reloaded", "expand_reload"),
        ("schema load alone", "parse_warm"),
        ("reused, schema kept", "expand_reuse"),
        ("same SQL, no fork", "sql_only"),
    ]]
    line_chart("fig1_schema_tables.svg", "One expansion against schema size",
               "tables in the schema (4 columns each, 200 rows each)", "microseconds per expansion (median)", series,
               note="Fork plus a 7-statement transaction. Windows 11, Ryzen 5 5600X, SQLite 3.55.0.")
    by_rows = sorted((c for c in configs if c[0] == "rows" or c == CENTER_KEY(configs)), key=lambda c: int(c[11]))
    if len(by_rows) >= 2:
        series = [(label, [(int(c[11]) / 2**20, med[c + (metric,)] / 1000) for c in by_rows], False) for label, metric in [
            ("new connection per expansion", "expand_new"),
            ("schema load alone", "parse_warm"),
            ("reused, schema kept", "expand_reuse"),
            ("same SQL, no fork", "sql_only"),
        ]]
        line_chart("fig2_database_size.svg", "One expansion against database size, same schema",
                   "database size, MiB (30 tables)", "microseconds per expansion (median)", series,
                   x_format=lambda v: f"{v:g}")


def schema_stat():
    found = rows("schema_stat")
    if not found:
        return
    cells = group(found, ["tables", "indexes", "analyze", "metric"], "p50")
    rounds = len({row["round"] for row in found})
    names = {"0": "none", "2": "sqlite_stat1 only", "1": "sqlite_stat1 and sqlite_stat4"}
    lines = [f"# Planner statistics and the schema load ({rounds} rounds, microseconds, median [95% interval])", "",
             "Same schemas with no statistics, with `ANALYZE` followed by `DELETE FROM sqlite_stat4` (what a build",
             "without `SQLITE_ENABLE_STAT4` loads), and with `ANALYZE` as this build leaves it. Four columns and 200",
             "rows per table. `per index` is the added schema-load time divided by the number of analysed indexes",
             "(explicit indexes plus one primary key per table is not counted: the tables are rowid tables).", ""]
    body = []
    for tables, indexes in sorted({(k[0], k[1]) for k in cells}, key=lambda k: (int(k[0]), int(k[1]))):
        base = statistics.median(cells[(tables, indexes, "0", "parse_warm")])
        for analyze in ["0", "2", "1"]:
            key = (tables, indexes, analyze)
            if key + ("parse_warm",) not in cells:
                continue
            parse = statistics.median(cells[key + ("parse_warm",)])
            new = statistics.median(cells[key + ("expand_new",)])
            reuse = statistics.median(cells[key + ("expand_reuse",)])
            extra = (parse - base) / (int(tables) * int(indexes)) / 1000
            body.append([tables, indexes, names[analyze], cell(cells[key + ("parse_warm",)]), cell(cells[key + ("open_first",)]),
                         cell(cells[key + ("expand_new",)]), cell(cells[key + ("expand_reuse",)]),
                         f"{extra:.2f}" if analyze != "0" else "", f"{new / reuse:,.0f}x"])
    lines += table(["tables", "indexes per table", "statistics", "schema load", "new connection, first query", "expand new",
                    "expand reuse", "added per index (us)", "new / reuse"], body)
    write("schema_stat.md", lines)


def schema_rows():
    found = rows("schema_rows")
    if not found:
        return
    cells = group(found, ["rows", "analyze", "metric"], "p50")
    rounds = len({row["round"] for row in found})
    samples = {}
    # Only this experiment's own file: schema_stat.txt records sample counts for other schemas.
    for path in [os.path.join(RAW, "schema_rows.txt")]:
        with open(path, encoding="utf-8") as handle:
            for line in handle:
                if line.startswith("INFO\tstatistics\t"):
                    fields = dict(part.split("=", 1) for part in line.rstrip("\n").split("\t")[2:])
                    samples[(fields["rows"], fields["analyze"])] = (int(fields["stat1_rows"]), int(fields["stat4_rows"]))
    lines = [f"# Statistics against rows per table ({rounds} rounds, microseconds, median [95% interval])", "",
             "30 tables, 4 columns and 4 indexes per table (120 indexes). `ANALYZE` stores up to 24 samples per",
             "index in `sqlite_stat4`; the question is whether the cost per analysed index measured at 200 rows",
             "per table holds for larger tables.", ""]
    body = []
    for count in sorted({k[0] for k in cells}, key=int):
        base = statistics.median(cells[(count, "0", "parse_warm")])
        with_stats = statistics.median(cells[(count, "1", "parse_warm")])
        stat1, stat4 = samples.get((count, "1"), (0, 0))
        body.append([f"{int(count):,}", cell(cells[(count, "0", "parse_warm")]), cell(cells[(count, "1", "parse_warm")]),
                     f"{stat4 / 120:.0f}" if stat4 else "", f"{(with_stats - base) / 120 / 1000:.2f}",
                     f"{(with_stats - base) / stat4:.0f}" if stat4 else ""])
    lines += table(["rows per table", "schema load, no statistics", "schema load, with statistics", "samples per index",
                    "added per analysed index (us)", "added per sample (ns)"], body)
    write("schema_rows.md", lines)


def CENTER_KEY(configs):
    for config in configs:
        if config[0] == "tables" and config[1] == "30":
            return config
    return None


PARTS = [
    ("open connection (schema load included)", ["ns_Open"]),
    ("schema reload", ["ns_SchemaReload"]),
    ("statement lookup or compile", ["stmt_lookup"]),
    ("reads", ["reads"]),
    ("writes", ["writes"]),
    ("begin and commit", ["ns_Begin", "ns_Commit"]),
    ("fork, snapshot, pool, release", ["ns_PoolTake", "ns_Rebind", "ns_CacheReset", "ns_Freeze", "ns_Checkin", "select", "discard"]),
    ("not attributed", []),
]


def decompose():
    found = rows("decompose")
    if not found:
        return
    probed = [r for r in found if r["probe"] == "1"]
    plain = [r for r in found if r["probe"] == "0"]
    fields = [k for k in probed[0] if k.startswith("ns_") or k.startswith("calls_")] + ["wall", "select", "discard", "stmt_lookup", "reads", "writes"]
    lines = ["# Where one expansion's time goes", "",
             "Mean nanoseconds per expansion inside each phase; the cell is the median over rounds. The workload is",
             "the search workload of docs/benchmarks.md: pick a random live node of up to 1,000, fork it, 5 point reads and",
             "2 single-row updates in one transaction, keep the child, evict a random node. `VfsRead` and",
             "`VfsWrite` are nested inside the other phases. `Checkin` includes `Reusable` and, for `new`, closing",
             "the connection.", ""]
    med = {}
    for db in sorted({r["db"] for r in probed}):
        for variant in ["new", "reload", "fcntl", "reuse"]:
            subset = [r for r in probed if r["db"] == db and r["variant"] == variant]
            if not subset:
                continue
            for field in fields:
                med[(db, variant, field)] = statistics.median(float(r[field]) for r in subset)
            base = [float(r["wall"]) for r in plain if r["db"] == db and r["variant"] == variant]
            med[(db, variant, "plain")] = statistics.median(base) if base else float("nan")
            med[(db, variant, "walls")] = [float(r["wall"]) for r in subset]
            med[(db, variant, "plains")] = base
    dbs = sorted({key[0] for key in med}, key=lambda d: (int(d.split("mb")[0]), d))
    for db in dbs:
        lines += ["", f"## {db}", ""]
        header = ["phase"] + [f"{v} (ns)" for v in ["new", "reload", "fcntl", "reuse"] if (db, v, "wall") in med]
        variants = [v for v in ["new", "reload", "fcntl", "reuse"] if (db, v, "wall") in med]
        body = []
        for label, keys in [
            ("pick the parent", ["select"]), ("take a pooled connection", ["ns_PoolTake"]),
            ("open a connection, schema load included", ["ns_Open"]), ("point the connection at the snapshot", ["ns_Rebind"]),
            ("purge the page cache (file control)", ["ns_CacheReset"]), ("discard the schema", ["ns_SchemaReload"]),
            ("BEGIN", ["ns_Begin"]), ("statement lookup or compile", ["stmt_lookup"]), ("5 reads", ["reads"]),
            ("2 writes", ["writes"]), ("COMMIT", ["ns_Commit"]), ("freeze into a snapshot", ["ns_Freeze"]),
            ("return the connection (close it, for new)", ["ns_Checkin"]), ("keep the child, release the evicted node", ["discard"]),
        ]:
            body.append([label] + [f"{sum(med[(db, v, k)] for k in keys):,.0f}" for v in variants])
        accounted = {v: sum(med[(db, v, k)] for k in ["select", "ns_PoolTake", "ns_Open", "ns_Rebind", "ns_CacheReset",
                                                       "ns_SchemaReload", "ns_Begin", "stmt_lookup", "reads", "writes",
                                                       "ns_Commit", "ns_Freeze", "ns_Checkin", "discard"]) for v in variants}
        body.append(["**sum of the phases**"] + [f"**{accounted[v]:,.0f}**" for v in variants])
        body.append(["wall time per expansion, timers on"] + [f"{med[(db, v, 'wall')]:,.0f}" for v in variants])
        body.append(["not attributed"] + [f"{med[(db, v, 'wall')] - accounted[v]:,.0f} ({(med[(db, v, 'wall')] - accounted[v]) / med[(db, v, 'wall')] * 100:.1f}%)" for v in variants])
        body.append(["wall time per expansion, timers off"] + [f"{med[(db, v, 'plain')]:,.0f}" for v in variants])
        body.append(["cost of the timers"] + [f"{(med[(db, v, 'wall')] / med[(db, v, 'plain')] - 1) * 100:+.1f}%" for v in variants])
        body.append(["of which inside the VFS: reads"] + [f"{med[(db, v, 'ns_VfsRead')]:,.0f} ({med[(db, v, 'calls_VfsRead')]:.1f} calls)" for v in variants])
        body.append(["of which inside the VFS: writes"] + [f"{med[(db, v, 'ns_VfsWrite')]:,.0f} ({med[(db, v, 'calls_VfsWrite')]:.1f} calls)" for v in variants])
        lines += table(header, body)
    write("decompose.md", lines)

    bars = []
    for db in dbs:
        for variant, label in [("new", "new connection"), ("reload", "reused, schema reloaded"), ("reuse", "reused, schema kept")]:
            if (db, variant, "wall") not in med:
                continue
            wall = med[(db, variant, "wall")]
            shares = [sum(med[(db, variant, k)] for k in keys) / wall for _, keys in PARTS[:-1]]
            shares.append(max(0.0, 1 - sum(shares)))
            total = sum(shares)
            bars.append((f"{db.replace('.db', '')}  {label}", f"{us(med[(db, variant, 'plain')])} µs", [s / total for s in shares]))
    share_bars("fig3_decomposition.svg", "Where one expansion's time goes",
               "Share of the time per expansion, phase timers on; the figure at the right is the time with timers off.",
               bars, [p for p, _ in PARTS])

    found = rows("latency")
    if found:
        lines = ["# Latency of one expansion (microseconds, all rounds pooled, timers off)", ""]
        body = []
        for row in sorted(found, key=lambda r: (int(r["db"].split("mb")[0]), r["db"], r["variant"])):
            if row["probe"] != "0":
                continue
            body.append([row["db"], row["variant"], f"{int(row['n']):,}"] + [us(float(row[k])) for k in ["p50", "mean", "p95", "p99", "p999", "max"]])
        lines += table(["database", "variant", "n", "p50", "mean", "p95", "p99", "p99.9", "max"], body)
        write("latency.md", lines)


DDL_VARIANTS = [("new", "new connection per expansion"), ("reuse", "schema id (library default)"),
                ("reload", "always reload the schema"), ("lineage-reload", "schema id, reload on mismatch"),
                ("hash", "schema content hash"), ("unique-checked", "unique cookie, reload on mismatch")]


def ddl():
    found = rows("ddl")
    if not found:
        return
    lines = ["# Schema-changing expansions against connection reuse", "",
             "Search workload with a frontier of 1,000 nodes; the given share of expansions also creates or drops",
             "one of four small side tables. Thousand nodes per second, median [95% interval] over rounds, timers",
             "off. The second table is from the runs with timers on: connections opened and schema reloads per",
             "expansion.", ""]
    for db in sorted({r["db"] for r in found}):
        plain = [r for r in found if r["db"] == db and r["probe"] == "0"]
        cells = group(plain, ["variant", "rate"], "nodes_per_s")
        rates = sorted({int(r["rate"]) for r in plain})
        rounds = len({r["round"] for r in plain})
        lines += ["", f"## {db} ({rounds} rounds)", ""]
        body = []
        for variant, label in DDL_VARIANTS:
            body.append([label] + [cell(cells[(variant, str(rate))], lambda v: f"{v / 1000:.1f}") for rate in rates])
        lines += table(["variant"] + [f"{rate / 10:g}%" for rate in rates], body)
        probed = [r for r in found if r["db"] == db and r["probe"] == "1"]
        if probed:
            opens = group(probed, ["variant", "rate"], "calls_Open")
            reloads = group(probed, ["variant", "rate"], "calls_SchemaReload")
            lines += ["", "Connections opened / schema reloads, per expansion:", ""]
            body = []
            for variant, label in DDL_VARIANTS:
                body.append([label] + [f"{statistics.median(opens[(variant, str(rate))]):.3f} / {statistics.median(reloads[(variant, str(rate))]):.3f}" for rate in rates])
            lines += table(["variant"] + [f"{rate / 10:g}%" for rate in rates], body)
        series = [(label, [(i, statistics.median(cells[(variant, str(rate))]) / 1000) for i, rate in enumerate(rates)], False)
                  for variant, label in DDL_VARIANTS]
        line_chart(f"fig4_ddl_{db.replace('.db', '')}.svg", f"Throughput against schema-changing expansions ({db.replace('.db', '')})",
                   "share of expansions that change the schema", "thousand nodes per second (median)", series,
                   x_labels=[f"{rate / 10:g}%" for rate in rates], y_format=lambda v: f"{v:g}")
    write("ddl.md", lines)


def pool():
    found = rows("pool")
    if not found:
        return
    lines = ["# Pool size against threads", "",
             "Each thread runs its own search (frontier 200) on the shared database and pool. Thousand nodes per",
             "second in total, median [min, max] over rounds.", ""]
    for rate, variant, label in [("0", "reuse", "no schema changes, library default"),
                                 ("50", "reuse", "5% of expansions change the schema, library default"),
                                 ("50", "lineage-reload", "5% of expansions change the schema, reload on mismatch")]:
        subset = [r for r in found if r["rate"] == rate and r["variant"] == variant]
        cells = group(subset, ["pool", "threads"], "nodes_per_s")
        pools = sorted({int(r["pool"]) for r in subset})
        threads = sorted({int(r["threads"]) for r in subset})
        lines += ["", f"## {label}", ""]
        body = [[f"pool {p}"] + [cell(cells[(str(p), str(t))], lambda v: f"{v / 1000:.1f}") for t in threads] for p in pools]
        lines += table(["threads"] + [str(t) for t in threads], body)
        if rate == "0":
            series = [(f"pool of {p}", [(i, statistics.median(cells[(str(p), str(t))]) / 1000) for i, t in enumerate(threads)], False) for p in pools]
            line_chart("fig6_pool_threads.svg", "Throughput against threads, by pool size",
                       "threads (6 cores, 12 hardware threads)", "thousand nodes per second (median)", series,
                       x_labels=[str(t) for t in threads], y_format=lambda v: f"{v:g}")
    write("pool.md", lines)


def breakeven():
    found = rows("breakeven")
    if not found:
        return
    lines = ["# State management against work done outside the database", "",
             "One node costs its database work plus `external` microseconds of other work (a busy wait, or a loop",
             "over a 16 MiB buffer in the `cache-hostile` rows). `reuse` and `new` are this library with and without",
             "connection reuse; `copy` deserializes a full copy of the parent and serializes the child.", ""]
    for db in sorted({r["db"] for r in found}, key=lambda d: int(d.split("mb")[0])):
        subset = [r for r in found if r["db"] == db]
        cells = group(subset, ["engine", "external_us", "pollute"], "p50")
        med = {key: statistics.median(values) for key, values in cells.items()}
        externals = sorted({int(r["external_us"]) for r in subset})
        lines += ["", f"## {db}: microseconds per node, median [95% interval]", ""]
        body = []
        for engine in ["reuse", "new", "copy"]:
            body.append([engine, "busy wait"] + [cell(cells[(engine, str(x), "0")]) for x in externals])
            body.append([engine, "cache-hostile"] + [cell(cells[(engine, str(x), "1")]) if (engine, str(x), "1") in cells else "" for x in externals])
        lines += table(["engine", "external work"] + [f"{x:,} µs" for x in externals], body)

        lines += ["", "Throughput ratio against `reuse`: measured, and predicted by adding the external time to the",
                  "cost measured with no external work.", ""]
        body = []
        for other in ["new", "copy"]:
            for pollute, label in [("0", "busy wait"), ("1", "cache-hostile")]:
                row = [f"{other} / reuse", label]
                for x in externals:
                    if (other, str(x), pollute) not in med:
                        row.append("")
                        continue
                    measured = med[(other, str(x), pollute)] / med[("reuse", str(x), pollute)]
                    predicted = (med[(other, "0", "0")] + x * 1000) / (med[("reuse", "0", "0")] + x * 1000)
                    row.append(f"{measured:.2f} ({predicted:.2f})")
                body.append(row)
        lines += table(["pair", "external work"] + [f"{x:,} µs" for x in externals], body)

        lines += ["", "Largest external time per node at which replacing the slower engine still raises throughput by",
                  "the given amount (from the costs with no external work):", ""]
        gains = [0.01, 0.05, 0.10, 0.25, 0.50, 1.00]
        body = []
        for other in ["new", "copy"]:
            slow, fast = med[(other, "0", "0")], med[("reuse", "0", "0")]
            row = [f"{other} -> reuse", f"{us(slow)} -> {us(fast)}"]
            for gain in gains:
                limit = (slow - (1 + gain) * fast) / gain
                row.append(f"{limit / 1000:,.0f} µs" if limit > 0 else "never")
            body.append(row)
        lines += table(["replacement", "cost per node (us)"] + [f">{g * 100:.0f}%" for g in gains], body)

        if db.startswith("100mb"):
            xs = [1, 10, 100, 1_000, 10_000, 100_000, 1_000_000, 10_000_000]
            series = []
            for other, label in [("copy", "full copy, replaced by fork and reuse"), ("new", "new connection, replaced by reuse")]:
                slow, fast = med[(other, "0", "0")], med[("reuse", "0", "0")]
                series.append((label, [(x, (slow + x * 1000) / (fast + x * 1000)) for x in xs], False))
            line_chart("fig5_breakeven.svg", "Throughput gained against work done outside the database (100 MB)",
                       "external work per node, microseconds", "throughput ratio (model from measured costs)", series,
                       y_format=lambda v: f"{v:g}x", note="1 = no gain. An LLM call per node sits at the right edge and beyond.")
    write("breakeven.md", lines)


def work():
    found = rows("work")
    if not found:
        return
    plain = [r for r in found if r["probe"] == "0"]
    probed = [r for r in found if r["probe"] == "1"]
    cells = group(plain, ["system", "reads", "writes", "scan"], "p50")
    vfs = {}
    for name in ["ns_VfsRead", "ns_VfsWrite", "calls_VfsRead", "calls_VfsWrite", "mean"]:
        for key, values in group(probed, ["system", "reads", "writes", "scan"], name).items():
            vfs[key + (name,)] = statistics.median(values)
    order = []
    for row in plain:
        key = (row["reads"], row["writes"], row["scan"])
        if key not in order:
            order.append(key)
    order.sort(key=lambda k: (int(k[2]) > 0, int(k[0]) > 0 and int(k[1]) == 0, int(k[1]), int(k[0]), int(k[2])))
    passes = max(len(v) for v in cells.values())
    lines = ["# Transaction size against the storage layer", "",
             f"One transaction on a reused connection, 100 MB database with 20 tables, {passes} passes with the two",
             "programs run alternately. Microseconds per transaction, median [95% interval] over passes.", "",
             "- `A` is this library: a radix tree of 4 KiB pages under SQLite compiled from C.",
             "- `B` is the Go peer with the reuse patch: a weight-balanced tree of byte extents under the same",
             "  SQLite version translated to Go.",
             "- `fork` forks a random node of a frontier of 100, runs the transaction and keeps the child.",
             "- `no fork` runs the same transactions one after another on one connection and one database, with",
             "  no snapshot taken: what the two builds cost with the fork machinery out of the picture.", "",
             "A and B differ in runtime as well as in structure, so `B / A` alone says nothing about the data",
             "structures. The last column is the part of the gap the fork path adds: the difference between",
             "`fork` and `no fork` in B, divided by the same difference in A.", ""]
    body = []
    for reads, writes, scan in order:
        key = (reads, writes, scan)
        get = lambda system: cells.get((system,) + key)
        a_fork, b_fork, a_plain, b_plain = get("forklite-reuse"), get("ncruces-reuse"), get("forklite-nofork"), get("ncruces-nofork")
        m = lambda v: statistics.median(v)
        row = [reads, writes, scan, cell(a_fork) if a_fork else "", cell(b_fork) if b_fork else "",
               f"{m(b_fork) / m(a_fork):.2f}" if a_fork and b_fork else "",
               cell(a_plain) if a_plain else "", cell(b_plain) if b_plain else "",
               f"{m(b_plain) / m(a_plain):.2f}" if a_plain and b_plain else ""]
        if a_fork and b_fork and a_plain and b_plain:
            extra_a, extra_b = m(a_fork) - m(a_plain), m(b_fork) - m(b_plain)
            row += [us(extra_a), us(extra_b), f"{extra_b / extra_a:.2f}" if extra_a > 0 and extra_b > 0 else "n/a"]
        else:
            row += ["", "", ""]
        body.append(row)
    lines += table(["reads", "writes", "rows scanned", "A fork", "B fork", "B / A", "A no fork", "B no fork", "B / A, no fork",
                    "A: fork minus no fork", "B: fork minus no fork", "ratio of those"], body)

    if any(key[0] == "forklite-stock" for key in cells) and any(key[0] == "ncruces-stock" for key in cells):
        lines += ["", "## The two builds with neither storage layer", "",
                  "`stock` runs the same transactions on SQLite's own in-memory database (a copy of the dataset",
                  "loaded with `sqlite3_deserialize`), same pragmas, statements kept prepared: no fork, no snapshot,",
                  "none of either project's storage code. `B / A, stock` is what the two builds of SQLite and their",
                  "bindings cost against each other. `layer` is what each project's storage layer adds to its own",
                  "stock time with no fork (`no fork` divided by `stock`), and `fork` what the whole fork path adds",
                  "(`fork` divided by `stock`).", ""]
        body = []
        for reads, writes, scan in order:
            key = (reads, writes, scan)
            get = lambda system: cells.get((system,) + key)
            a, b = get("forklite-stock"), get("ncruces-stock")
            if not a or not b:
                continue
            m = lambda v: statistics.median(v)
            a_plain, b_plain, a_fork, b_fork = (m(get(x)) for x in ["forklite-nofork", "ncruces-nofork", "forklite-reuse", "ncruces-reuse"])
            body.append([reads, writes, scan, cell(a), cell(b), f"{m(b) / m(a):.2f}",
                         f"{a_plain / m(a):.2f}", f"{b_plain / m(b):.2f}", f"{a_fork / m(a):.2f}", f"{b_fork / m(b):.2f}",
                         us(a_fork - m(a)), us(b_fork - m(b))])
        lines += table(["reads", "writes", "rows scanned", "A stock", "B stock", "B / A, stock", "A layer", "B layer",
                        "A fork", "B fork", "A: fork minus stock (us)", "B: fork minus stock (us)"], body)

    lines += ["", "## Inside A: storage callbacks and a new connection", "",
              "`new connection` is A with a pool of zero. The callback columns are from the build with phase",
              "timers: calls per transaction and their share of the transaction's time.", ""]
    body = []
    for reads, writes, scan in order:
        key = (reads, writes, scan)
        fresh = cells.get(("forklite-new",) + key)
        row = [reads, writes, scan, cell(fresh) if fresh else ""]
        for system in ["forklite-reuse", "forklite-nofork"]:
            probe_key = (system,) + key
            if probe_key + ("mean",) in vfs:
                total = vfs[probe_key + ("mean",)]
                row += [f"{vfs[probe_key + ('calls_VfsRead',)]:.0f} / {vfs[probe_key + ('calls_VfsWrite',)]:.0f}",
                        f"{vfs[probe_key + ('ns_VfsRead',)] / total * 100:.0f}% / {vfs[probe_key + ('ns_VfsWrite',)] / total * 100:.0f}%"]
            else:
                row += ["", ""]
        body.append(row)
    lines += table(["reads", "writes", "rows scanned", "A fork, new connection (us)", "fork: read / write calls",
                    "fork: read / write share", "no fork: read / write calls", "no fork: read / write share"], body)
    write("work.md", lines)
    writes_only = [k for k in order if int(k[1]) > 0 and int(k[0]) == 0]
    if writes_only and ("ncruces-reuse",) + writes_only[0] in cells:
        wanted = [("ncruces-reuse", "B, fork"), ("forklite-reuse", "A, fork"),
                  ("ncruces-nofork", "B, no fork"), ("forklite-nofork", "A, no fork")]
        series = [(label, [(int(k[1]), statistics.median(cells[(system,) + k]) / 1000) for k in writes_only], False)
                  for system, label in wanted if (system,) + writes_only[0] in cells]
        line_chart("fig7_write_size.svg", "One transaction against rows updated (100 MB, 20 tables)",
                   "single-row updates in the transaction", "microseconds per transaction (median)", series,
                   note="A: 4 KiB page tree, SQLite from C. B: byte-extent tree, SQLite translated to Go.")


def reset():
    found = rows("reset")
    if not found:
        return
    cells = group(found, ["db", "arm", "kind"], "p50")
    names = [("fork-reuse", "fork per test, pooled connection (this library, default)"),
             ("fork-discard", "fork per test, pooled connection, rolled back instead of committed"),
             ("fork-new", "fork per test, new connection"),
             ("rollback", "`BEGIN ... ROLLBACK` on one stock in-memory connection"),
             ("rollback-vfs", "`BEGIN ... ROLLBACK` on one connection of this library"),
             ("commit", "`BEGIN ... COMMIT` on one stock in-memory connection (no reset: the cost of a commit alone)"),
             ("copy", "full copy of the database per test (`sqlite3_deserialize`)")]
    lines = ["# State reset between tests on a preloaded database", "",
             "Every test starts from the same preloaded state. Three kinds of test, after the published workload",
             "this experiment imitates: a filtered read of 100 rows, a conditional delete over 20 rows, a",
             "conditional update over 20 rows. Microseconds per test including the reset, median [95% interval]",
             "over rounds.", ""]
    for db in sorted({k[0] for k in cells}):
        lines += ["", f"## {db}", ""]
        body = []
        for arm, label in names:
            row = [label]
            for kind in ["select", "delete", "update"]:
                values = cells.get((db, arm, kind))
                row.append(cell(values) if values else "")
            body.append(row)
        lines += table(["arm", "filtered read", "conditional delete", "conditional update"], body)
    write("reset.md", lines)


def stmtcache():
    found = rows("stmtcache")
    if not found:
        return
    lines = ["# Statement cache of a reused connection", "",
             "Search workload; each expansion picks one table at random and uses two statements on it, so a",
             "database with more tables than the cache holds compiles statements again and again. Thousand nodes",
             "per second, median [95% interval].", ""]
    body = []
    cells = group(found, ["db", "tables", "variant", "capacity"], "nodes_per_s")
    for key in sorted(cells, key=lambda k: (k[0], k[2], int(k[3]))):
        body.append([key[0], key[1], key[2], key[3], cell(cells[key], lambda v: f"{v / 1000:.1f}")])
    lines += table(["database", "tables", "variant", "statement cache", "thousand nodes/s"], body)
    write("stmtcache.md", lines)


if __name__ == "__main__":
    import sys

    if not glob.glob(os.path.join(RAW, "*.txt")):
        sys.exit(f"no raw rows in {RAW}; run bench/study/run_study.sh first, or set STUDY_OUT")
    # With arguments, only the named steps run. A step with no rows is skipped.
    for step in (schema, schema_stat, schema_rows, decompose, ddl, pool, breakeven, work, reset, stmtcache):
        if not sys.argv[1:] or step.__name__ in sys.argv[1:]:
            step()
