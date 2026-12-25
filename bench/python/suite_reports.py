"""What pytest's own reports say of a run, written down for suites.py, and a last
look at what the fixtures give when the tests are done.

It is loaded with `-p suite_reports`, in every suite alike.
"""

import json
import os
from time import perf_counter_ns as now

import pytest
from _pytest.runner import runtestprotocol

FILE = "BENCH_REPORTS"  # the variable that names the file to write
FEW = "BENCH_FEW"  # and the one with how many tests to run, if not all


def pytest_configure(config):
    reports = Reports(os.environ[FILE])
    config.pluginmanager.register(reports)
    config.pluginmanager.register(Look(reports.looks.append))


class Look:
    """Runs `test_look`, where the suite has one, after the last test and with the
    fixtures of the session still there. pytest reports nothing of it: it is told
    apart, with the nanoseconds it took, which are none of the suite's."""

    def __init__(self, tell):
        self.tell, self.item = tell, None

    def pytest_collection_modifyitems(self, items):
        [self.item] = [item for item in items if item.name == "test_look"] or [None]
        tests = [item for item in items if item is not self.item]
        items[:] = tests[: int(os.environ.get(FEW, len(tests)))]

    @pytest.hookimpl(tryfirst=True)
    def pytest_runtest_protocol(self, item, nextitem):
        if nextitem is not None or self.item is None:
            return None
        # The last test. What it shares with the look is not torn down after it.
        item.config.hook.pytest_runtest_protocol(item=item, nextitem=self.item)
        start = now()
        # Nor what the suite shares after the look: that is left to the session's end.
        reports = runtestprotocol(self.item, log=False, nextitem=item)
        self.tell({"passed": all(r.passed for r in reports), "ns": now() - start})
        return True


class Reports:
    def __init__(self, file):
        self.file = file
        self.took = {"setup": [], "call": [], "teardown": []}  # seconds, one of each test
        self.not_passed = []
        self.looks = []

    def pytest_runtest_logreport(self, report):
        self.took[report.when].append(report.duration)
        if not report.passed:
            self.not_passed.append(f"{report.nodeid}, {report.when}")

    def pytest_unconfigure(self):
        said = dict(took=self.took, not_passed=self.not_passed, looks=self.looks)
        with open(self.file, "w", encoding="utf-8") as file:
            json.dump(said, file)
