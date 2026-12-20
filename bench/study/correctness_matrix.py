#!/usr/bin/env python3
"""Turns bench/results/correctness/variant_matrix.txt into a pass/fail table.

    python bench/study/correctness_matrix.py
"""
import collections
import os

HERE = os.path.dirname(os.path.abspath(__file__))
cells = collections.OrderedDict()
scenarios = []
with open(os.path.join(HERE, "..", "results", "correctness", "variant_matrix.txt"), encoding="utf-8") as handle:
    for line in handle:
        if not line.startswith("MATRIX\t"):
            continue
        _, variant, scenario, outcome, why = (line.rstrip("\n").split("\t") + [""])[:5]
        cells.setdefault(variant, {})[scenario] = (outcome, why)
        if scenario not in scenarios:
            scenarios.append(scenario)

lines = ["# Correctness matrix", "",
         "`.` = every statement result, error, schema row, table content and integrity check equal to the",
         "independent copy; `F` = at least one difference. Columns are the scenario numbers; X17 to X19 are",
         "probes of the contract's edges and are not counted in the last column.", ""]
short = [s.split(" ")[0] for s in scenarios]
lines.append("| variant | " + " | ".join(short) + " | scenarios failed |")
lines.append("|---|" + "|".join("---" for _ in short) + "|---|")
for variant, row in cells.items():
    failed = sum(1 for s in scenarios if not s.startswith("X") and row[s][0] != "pass")
    lines.append(f"| {variant} | " + " | ".join("." if row[s][0] == "pass" else "F" for s in scenarios) + f" | {failed} of {sum(1 for s in scenarios if not s.startswith('X'))} |")
lines += ["", "Scenarios:", ""] + [f"- {s}" for s in scenarios]
lines += ["", "## First difference in each failing cell", ""]
for variant, row in cells.items():
    for scenario in scenarios:
        outcome, why = row[scenario]
        if outcome != "pass":
            lines.append(f"- **{variant.strip()}**, {scenario}: `{why[:230]}`")
os.makedirs(os.path.join(HERE, "..", "results", "tables"), exist_ok=True)
with open(os.path.join(HERE, "..", "results", "tables", "correctness_matrix.md"), "w", encoding="utf-8", newline="\n") as handle:
    handle.write("\n".join(lines) + "\n")
print("\n".join(lines[6:28]))
