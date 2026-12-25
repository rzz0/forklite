"""What pytest's own reports say of a run, written down for suites.py, and a last
look at what the fixtures give when the tests are done.

It is loaded with `-p suite_reports`, in every suite alike. The reports of a worker
of pytest-xdist go to the process that started it, and so does what its look found.
"""

import json
import os
from time import perf_counter_ns as now

import pytest
from _pytest.runner import runtestprotocol

FILE = "BENCH_REPORTS"  # the variable that names the file to write
LOOK = "bench_look"  # in what a worker hands over as it ends
FEW = "BENCH_FEW"  # and the one with how many tests to run, if not all


def pytest_configure(config):
    if hasattr(config, "workerinput"):
        look = Look(lambda found: config.workeroutput.update({LOOK: found}))
    else:
        reports = Reports(os.environ[FILE])
        config.pluginmanager.register(reports)
        look = Look(reports.looks.append)
    config.pluginmanager.register(look)


class Look:
    """Runs `test_look`, where the suite has one, after the last test of each process and with the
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
        self.first = {}  # of each worker, the setup of its first test
        self.not_passed = []
        self.looks = []
        self.lost = []  # the workers that did not end as they should
        self.began = 0
        # Nanoseconds from before the first worker is started to the last that was
        # ready, and to the last that knew its tests.
        self.workers = {"ready": 0, "collected": 0}

    def pytest_runtest_logreport(self, report):
        self.took[report.when].append(report.duration)
        if report.when == "setup":
            self.first.setdefault(getattr(report, "worker_id", ""), report.duration)
        if not report.passed:
            self.not_passed.append(f"{report.nodeid}, {report.when}")

    @pytest.hookimpl(optionalhook=True)
    def pytest_xdist_setupnodes(self):
        self.began = now()

    @pytest.hookimpl(optionalhook=True)
    def pytest_testnodeready(self):
        self.workers["ready"] = now() - self.began

    @pytest.hookimpl(optionalhook=True)
    def pytest_xdist_node_collection_finished(self):
        self.workers["collected"] = now() - self.began

    @pytest.hookimpl(optionalhook=True)
    def pytest_testnodedown(self, node, error):
        # xdist starts another in the place of one that died, and pytest ends with 0.
        if error:
            self.lost.append(node.gateway.id)
        elif LOOK in node.workeroutput:
            self.looks.append(node.workeroutput[LOOK])

    def pytest_unconfigure(self):
        names = ["took", "first", "not_passed", "looks", "lost", "workers"]
        said = {name: getattr(self, name) for name in names}
        with open(self.file, "w", encoding="utf-8") as file:
            json.dump(said, file)
