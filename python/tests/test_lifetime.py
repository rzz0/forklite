"""Dropping everything must free everything, and threads must not corrupt.

Both tests read counters that belong to the whole process, so each runs in a
process of its own.
"""

import subprocess
import sys
import textwrap


def in_a_new_process(body):
    done = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(body)], capture_output=True, text=True, timeout=600
    )
    assert done.returncode == 0, done.stdout + done.stderr
    return done.stdout


def test_collecting_every_object_frees_every_page_and_node():
    in_a_new_process(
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
            tx.executemany("INSERT INTO t VALUES (?, ?, ?)", [(n, n, "z" * 250) for n in range(5000)])
        base = tx.snapshot
        db.promote(base)
        del tx
        loaded = db.stats()["live_pages"]
        assert loaded > 300, loaded

        # A tree of snapshots, open transactions, forks left mid-transaction.
        frontier = []
        for n in range(20):
            child = base.execute("UPDATE t SET v = v + 1 WHERE id = ?", (n,))
            frontier += [child.execute("UPDATE t SET v = v + 1 WHERE id = ?", (1000 + m,)) for m in range(5)]
            frontier.append(child)
        assert db.stats()["live_pages"] < loaded + 120 * 8
        pending = [base.begin() for _ in range(10)]
        for tx in pending:
            tx.execute("UPDATE t SET pad = pad || 'more'")
        forks = [base.fork() for _ in range(10)]
        for fork in forks:
            fork.executescript("BEGIN; UPDATE t SET pad = pad || 'more';")
        assert db.stats()["live_forks"] == 10

        # A cycle through a transaction, which only the collector can free.
        loop = base.begin()
        loop.execute("DELETE FROM t")
        holder = {"tx": loop}
        holder["self"] = holder
        del loop, holder, tx, fork, child

        del frontier, pending, forks
        gc.collect()
        stats = db.stats()
        assert stats["live_pages"] == loaded, (stats, loaded)
        assert stats["live_forks"] == 0

        del db, base, stats
        assert counters() == empty, counters()
        print("freed")
        """
    )


def test_threads_share_snapshots_without_corrupting_them():
    in_a_new_process(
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
            assert snapshot.query("SELECT sum(v), count(*) FROM t") == [(total, rows)], "a snapshot changed"
            if full:
                assert snapshot.query("PRAGMA integrity_check") == [("ok",)]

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


def test_one_transaction_used_from_many_threads_stays_consistent():
    # A connection has no mutex of SQLite's own; the object's lock is all
    # that keeps two threads apart. Every increment must land.
    out = in_a_new_process(
        """
        from concurrent.futures import ThreadPoolExecutor

        import forklite

        base = forklite.Database().head.executescript("CREATE TABLE c(n INTEGER); INSERT INTO c VALUES (0)")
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
