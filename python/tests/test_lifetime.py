"""Dropping everything must free everything, and threads must not corrupt.

The tests read counters that belong to the whole process, or measure what
other threads do meanwhile, so each runs in a process of its own.
"""

import subprocess
import sys
import textwrap


def in_a_new_process(body):
    done = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(body)],
        capture_output=True,
        text=True,
        timeout=300,
    )
    assert done.returncode == 0, done.stdout + done.stderr
    return done.stdout


def test_collecting_every_object_frees_every_page_and_node():
    out = in_a_new_process(
        """
        import gc
        import forklite

        def counters():
            gc.collect()
            stats = forklite.Database(pool_size=0).stats()
            return stats["live_pages"], stats["live_nodes"], stats["live_forks"]

        # The database that reports the counters holds one node of its own.
        empty = counters()
        assert empty == (0, 1, 0), empty

        db = forklite.Database()
        with db.head.begin() as tx:
            tx.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER, pad TEXT)")
            rows = [(n, n, "z" * 250) for n in range(5000)]
            tx.executemany("INSERT INTO t VALUES (?, ?, ?)", rows)
        base = tx.snapshot
        db.promote(base)
        del tx, rows
        loaded = db.stats()["live_pages"]
        assert loaded > 300, loaded

        # A tree of snapshots, open transactions, forks left mid-transaction.
        frontier = []
        for n in range(20):
            child = base.execute("UPDATE t SET v = v + 1 WHERE id = ?", (n,))
            frontier += [
                child.execute("UPDATE t SET v = v + 1 WHERE id = ?", (1000 + m,)) for m in range(5)
            ]
            frontier.append(child)
        assert db.stats()["live_pages"] < loaded + 120 * 8
        pending = [base.begin() for _ in range(10)]
        for tx in pending:
            tx.execute("UPDATE t SET pad = pad || 'more'")
        forks = [base.fork() for _ in range(10)]
        for fork in forks:
            fork.executescript("BEGIN; UPDATE t SET pad = pad || 'more';")
        assert db.stats()["live_forks"] == 10
        held = db.stats()["live_pages"]
        assert held > loaded, (held, loaded)

        # Images, and other databases made from them.
        copies = [forklite.loads(base.to_bytes()) for _ in range(3)]
        assert db.stats()["live_pages"] >= held + 3 * loaded

        # A cycle through a transaction, which only the collector can free.
        loop = base.begin()
        loop.execute("DELETE FROM t")
        holder = {"tx": loop}
        holder["self"] = holder
        del loop, holder, tx, fork, child

        del frontier, pending, forks, copies
        gc.collect()
        stats = db.stats()
        assert stats["live_pages"] == loaded, (stats, loaded)
        assert stats["live_forks"] == 0

        del db, base, stats
        assert counters() == empty, counters()
        print("freed")
        """
    )
    assert out.strip() == "freed"


def test_threads_share_snapshots_without_corrupting_them():
    out = in_a_new_process(
        """
        import gc
        import random
        import threading
        from concurrent.futures import ThreadPoolExecutor

        import forklite

        ROWS = 2000
        db = forklite.Database(pool_size=8)
        with db.head.begin() as tx:
            tx.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER)")
            tx.executemany("INSERT INTO t VALUES (?, ?)", [(n, 1) for n in range(ROWS)])
        # A node is a snapshot with what it must contain.
        nodes = [(tx.snapshot, ROWS, ROWS)]
        del tx
        guard = threading.Lock()

        def verify(node, full=False):
            snapshot, total, rows = node
            found = snapshot.query("SELECT sum(v), count(*) FROM t")
            assert found == [(total, rows)], "a snapshot changed"
            if full:
                # The policy keeps the check from a pooled call.
                with snapshot.fork() as fork:
                    assert fork.query("PRAGMA integrity_check") == [("ok",)]

        def expand(parent, rng):
            snapshot, total, rows = parent
            delta, row = rng.randrange(1, 100), rng.randrange(ROWS)
            form = rng.randrange(4)
            if form == 0:
                child = snapshot.execute("UPDATE t SET v = v + ? WHERE id = ?", (delta, row))
                return child, total + delta, rows
            if form == 1:
                with snapshot.begin() as tx:
                    tx.execute("INSERT INTO t(v) VALUES (?)", (delta,))
                    tx.execute("UPDATE t SET v = v + 1 WHERE id = ?", (row,))
                return tx.snapshot, total + delta + 1, rows + 1
            if form == 2:
                with snapshot.fork() as fork:
                    fork.execute("UPDATE t SET v = v + ? WHERE id = ?", (delta, row))
                    return fork.snapshot(), total + delta, rows
            tx = snapshot.begin()
            tx.execute("DELETE FROM t")
            tx.rollback()
            return parent

        def worker(seed):
            rng = random.Random(seed)
            for step in range(400):
                with guard:
                    parent = nodes[rng.randrange(len(nodes))]
                verify(parent)
                child = expand(parent, rng)
                verify(child, full=step % 50 == 0)
                verify(parent)
                with guard:
                    nodes.append(child)
                    if len(nodes) > 64:
                        nodes.pop(1 + rng.randrange(len(nodes) - 1))

        with ThreadPoolExecutor(max_workers=8) as pool:
            for result in pool.map(worker, range(8)):
                pass

        for node in nodes:
            verify(node, full=True)
        stats = db.stats()
        assert stats["pool_reused"] > 10 * stats["pool_opened"], stats
        assert stats["pooled_connections"] <= 8

        del nodes, node, db, stats
        gc.collect()
        left = forklite.Database(pool_size=0).stats()
        # The database that reports the counters holds one node of its own.
        assert (left["live_pages"], left["live_nodes"], left["live_forks"]) == (0, 1, 0), left
        print("ok")
        """
    )
    assert out.strip() == "ok"


def test_one_transaction_used_from_many_threads_stays_consistent():
    # A connection has no mutex of SQLite's own; the lock of the object is
    # all that keeps two threads apart. Every increment must land.
    out = in_a_new_process(
        """
        from concurrent.futures import ThreadPoolExecutor

        import forklite

        base = forklite.Database().head.executescript(
            "CREATE TABLE c(n INTEGER); INSERT INTO c VALUES (0)"
        )
        tx = base.begin()
        fork = base.fork()

        def bump(target):
            for _ in range(500):
                target.execute("UPDATE c SET n = n + 1")
                target.query("SELECT n FROM c")

        with ThreadPoolExecutor(max_workers=8) as pool:
            list(pool.map(bump, [tx, fork] * 4))
        print(tx.query("SELECT n FROM c"), fork.query("SELECT n FROM c"), base.query("SELECT n FROM c"))
        """
    )
    assert out.strip() == "[(2000,)] [(2000,)] [(0,)]"


LONG = "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < {rows}) SELECT count(*) FROM c"


def test_other_threads_run_python_while_sqlite_works():
    # The interpreter lock is released around SQLite. If it were held, the
    # main thread could not take a single turn until the statement ended.
    out = in_a_new_process(
        """
        import threading
        import time

        import forklite

        LONG = "%s"
        base = forklite.Database().head.execute("CREATE TABLE t(v)")

        def turns_taken_during(call):
            started, done = threading.Event(), threading.Event()

            def work():
                started.set()
                call()
                done.set()

            thread = threading.Thread(target=work)
            thread.start()
            started.wait()
            turns = 0
            while not done.is_set():
                time.sleep(0.001)
                turns += 1
            thread.join()
            return turns

        # Long enough here that a thread which can run takes many turns.
        rows = 200_000
        while True:
            sql = LONG.format(rows=rows)
            began = time.perf_counter()
            base.query(sql)
            if time.perf_counter() - began > 0.5:
                break
            rows *= 2

        tx, fork = base.begin(), base.fork()
        insert = "INSERT INTO t " + sql
        calls = {
            "Snapshot.query": lambda: base.query(sql),
            "Snapshot.query_dicts": lambda: base.query_dicts(sql),
            "Snapshot.execute": lambda: base.execute(insert),
            "Snapshot.executemany": lambda: base.executemany(insert, [()]),
            "Snapshot.executescript": lambda: base.executescript(insert),
            "Transaction.query": lambda: tx.query(sql),
            "Transaction.execute": lambda: tx.execute(insert),
            "Fork.query": lambda: fork.query(sql),
            "Fork.execute": lambda: fork.execute(insert),
        }
        for name, call in calls.items():
            turns = turns_taken_during(call)
            assert turns >= 5, f"{name} held the interpreter: {turns} turns of the main thread"
        print("released")
        """
        % LONG
    )
    assert out.strip() == "released"
