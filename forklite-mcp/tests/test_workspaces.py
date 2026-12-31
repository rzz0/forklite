"""What the tools do, with no protocol in between."""

import gc
import json
import sqlite3
import threading
from contextlib import closing

import forklite
import pytest

from forklite_mcp import workspaces
from forklite_mcp.errors import Refused
from forklite_mcp.workspaces import Settings, Workspaces

SHOP = """
CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE orders(id INTEGER PRIMARY KEY, customer INTEGER);
CREATE TRIGGER gone AFTER DELETE ON customers
BEGIN DELETE FROM orders WHERE customer = OLD.id; END;
INSERT INTO customers VALUES (1, 'Augusta'), (2, 'Grace'), (3, 'Grace');
INSERT INTO orders VALUES (10, 1), (11, 3), (12, 3);
"""

# 1000 rows of 4000 bytes: about four million bytes.
MANY = """
INSERT INTO t WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r LIMIT {})
SELECT randomblob(4000) FROM r
"""


@pytest.fixture
def start(folder, make):
    """Makes `shop.db` and opens it on a server with the settings given."""

    def start(script=SHOP, **settings):
        make("shop.db", script)
        server = Workspaces([folder], Settings(**settings))
        return server, server.open("shop.db")["workspace"]

    return start


def test_the_example_of_the_proposal(folder, make):
    """Remove the duplicates, see what a trigger removed too, go back, do it
    another way, export."""
    before = make("shop.db", SHOP).read_bytes()
    server = Workspaces([folder])
    opened = server.open("shop.db")
    shop = opened["workspace"]
    assert [(table["name"], table["rows"]) for table in opened["tables"]] == [
        ("customers", 3),
        ("orders", 3),
    ]
    assert opened["tables"][0]["columns"] == [
        {"name": "id", "type": "INTEGER", "primary_key": True},
        {"name": "name", "type": "TEXT"},
    ]

    assert server.run(shop, "DELETE FROM customers WHERE id = ?", [3])["state"] == 1
    changes = server.changes(shop)
    assert [(table["name"], table["deleted"]) for table in changes["tables"]] == [
        ("customers", 1),
        ("orders", 2),
    ]
    assert changes["tables"][1]["first_deleted_keys"] == [[11], [12]]

    assert server.go_back(shop) == {"state": 0}
    assert server.changes(shop)["tables"] == []
    server.run(shop, "UPDATE orders SET customer = 2 WHERE customer = 3")
    assert server.run(shop, "DELETE FROM customers WHERE id = 3")["state"] == 3

    exported = server.export(shop, "shop-clean.db")
    path = folder / "shop-clean.db"
    assert exported == {"path": str(path.resolve()), "bytes": path.stat().st_size}
    with closing(sqlite3.connect(path)) as connection:
        assert connection.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
        assert connection.execute("SELECT customer FROM orders ORDER BY id").fetchall() == [
            (1,),
            (2,),
            (2,),
        ]
    assert (folder / "shop.db").read_bytes() == before


def test_an_answer_has_the_first_rows_and_says_whether_they_are_all(start):
    server, shop = start()
    answer = server.run(shop, "SELECT id, name FROM customers ORDER BY id")
    assert answer == {
        "columns": ["id", "name"],
        "rows": [[1, "Augusta"], [2, "Grace"], [3, "Grace"]],
        "all_rows": True,
        "state": 0,
    }
    endless = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT n FROM r"
    answer = server.run(shop, endless)
    assert len(answer["rows"]) == workspaces.ROWS_SHOWN
    assert not answer["all_rows"]


def test_every_answer_is_json(start):
    server, shop = start("CREATE TABLE t(a)")
    server.run(shop, "INSERT INTO t VALUES (1e999), (x'00ff'), (9007199254740993), (NULL)")
    answer = server.run(shop, "SELECT a FROM t UNION ALL SELECT zeroblob(100000)")
    assert json.loads(json.dumps(answer, allow_nan=False)) == answer
    changes = server.changes(shop)
    assert json.loads(json.dumps(changes, allow_nan=False)) == changes


@pytest.mark.parametrize(
    "statement",
    [
        "DROP TABLE customers",
        "ATTACH 'other.db' AS other",
        "PRAGMA journal_mode = DELETE",
        "VACUUM INTO 'copy.db'",
        "VACUUM",
        "BEGIN",
        "SAVEPOINT a",
        "SELECT load_extension('x')",
        "SELECT 1; DELETE FROM customers",
    ],
)
def test_what_the_policy_refuses_changes_nothing(folder, start, statement):
    server, shop = start()
    with pytest.raises(Refused) as refused:
        server.run(shop, statement)
    # Nothing of the library's own names: the model cannot act on them.
    assert "policy=" not in str(refused.value)
    assert "Snapshot" not in str(refused.value)
    assert "transaction" not in str(refused.value)
    assert server.run(shop, "SELECT count(*) FROM customers")["rows"] == [[3]]
    assert server.changes(shop)["tables"] == []
    assert [path.name for path in folder.iterdir()] == ["shop.db"]


def test_a_wider_policy_makes_tables_and_a_narrower_one_only_reads(start):
    server, shop = start(policy="dml_ddl")
    server.run(shop, "CREATE TABLE notes(a)")
    server.run(shop, "DROP TABLE orders")
    schema = server.changes(shop)["schema"]
    assert [row["name"] for row in schema["added"]["first"]] == ["notes"]
    assert [row["name"] for row in schema["removed"]["first"]] == ["orders"]
    server = Workspaces(server.folders.roots, Settings(policy="read_only"))
    shop = server.open("shop.db")["workspace"]
    with pytest.raises(Refused, match="may only read rows"):
        server.run(shop, "DELETE FROM customers")


def test_a_query_with_no_end_is_stopped_and_says_which_limit(start):
    server, shop = start(seconds=0.2)
    endless = (
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT count(*) FROM r"
    )
    with pytest.raises(Refused, match="longer than 0.2 s"):
        server.run(shop, endless)


def test_a_statement_that_writes_too_much_is_stopped_and_says_which_limit(start):
    server, shop = start("CREATE TABLE t(a)", statement_pages=100)
    with pytest.raises(Refused, match="wrote more than 409600 bytes"):
        server.run(shop, MANY.format(1000))
    assert server.run(shop, "SELECT count(*) FROM t")["rows"] == [[0]]


def test_the_sum_of_the_statements_is_bounded_too(start):
    server, shop = start("CREATE TABLE t(a)", workspace_pages=500)
    done = 0
    with pytest.raises(Refused, match="the statement was undone"):
        for done in range(100):
            server.run(shop, MANY.format(100))
    assert 3 <= done <= 5
    # What was there before it still is, and the workspace goes on.
    assert server.run(shop, "SELECT count(*) FROM t")["rows"] == [[done * 100]]
    server.go_back(shop)
    assert server.run(shop, MANY.format(100))["state"] == done + 1


def test_old_states_give_way_when_they_hold_too_many_pages(start):
    # Of the whole process: other tests may have left some.
    gc.collect()
    before = forklite.Database().stats()["live_pages"]
    server, shop = start("CREATE TABLE t(a)", workspace_pages=1000)
    server.run(shop, MANY.format(300))
    for _ in range(9):
        server.run(shop, "UPDATE t SET a = randomblob(4000)")
    held = server._find(shop)
    assert 600 < held._pages_held() <= 1000
    live = held._database.stats()["live_pages"] - before
    assert live - held._base.page_count <= held._pages_held()
    with pytest.raises(Refused, match="state 1 is not kept"):
        server.go_back(shop, 1)
    assert server.go_back(shop, 9) == {"state": 9}


def test_what_another_workspace_holds_is_not_counted(folder, make, start):
    make("big.db", "CREATE TABLE t(a);" + MANY.format(3000))
    server, shop = start("CREATE TABLE t(a)", workspace_pages=1000, max_workspaces=3)
    for value in range(3):
        server.run(shop, "INSERT INTO t VALUES (?)", [value])
    big = server.open("big.db")["workspace"]
    server.run(shop, "INSERT INTO t VALUES (3)")
    assert server.go_back(shop, 1) == {"state": 1}
    # Nor does the end of one make room in another.
    second = server.open("shop.db")["workspace"]
    server.close(big)
    server.run(second, MANY.format(300))
    for _ in range(5):
        server.run(second, "UPDATE t SET a = randomblob(4000)")
    with pytest.raises(Refused, match="state 1 is not kept"):
        server.go_back(second, 1)


def test_states_on_two_lines_are_counted_by_what_they_share(start):
    server, shop = start("CREATE TABLE t(a)", workspace_pages=1000)
    server.run(shop, MANY.format(300))
    server.go_back(shop)
    server.run(shop, "INSERT INTO t VALUES (1)")
    server.go_back(shop, 1)
    server.run(shop, "INSERT INTO t VALUES (1)")
    assert 300 < server._find(shop)._pages_held() < 400


def test_an_answer_stays_small_when_names_and_tables_are_many(start):
    columns = ", ".join(f'"{number}{"x" * 2000}"' for number in range(1000))
    tables = "".join(f"CREATE TABLE t{number}(a);" for number in range(150))
    server, shop = start(f"CREATE TABLE wide({columns}); {tables}", policy="dml_ddl")
    assert len(json.dumps(server.run(shop, "SELECT * FROM wide"))) < 200_000
    inserts = "".join(f"INSERT INTO t{number} VALUES (1);" for number in range(1, 150))
    server.run(shop, f"CREATE TRIGGER every AFTER INSERT ON t0 BEGIN {inserts} END")
    server.run(shop, "INSERT INTO t0 VALUES (1)")
    changes = server.changes(shop)
    assert (len(changes["tables"]), changes["tables_left_out"]) == (100, 50)
    assert changes["tables"][0]["all_rows"]
    assert not changes["tables"][-1]["all_rows"]


def test_a_database_with_long_names_is_described_in_part(folder, make):
    def table(name):
        columns = ", ".join(f'"{number}{"x" * 2000}"' for number in range(50))
        return f'CREATE TABLE "{name}"({columns});'

    make("wide.db", "".join(table(f"{number:02}{'y' * 5000}") for number in range(50)))
    opened = Workspaces([folder]).open("wide.db")
    assert len(json.dumps(opened)) < 150_000
    assert len(opened["tables"]) + opened["tables_left_out"] == 50
    assert opened["tables"][0]["columns"][49]["name"] == "49" + "x" * 2000
    last = opened["tables"][-1]
    assert len(last["columns"]) + last["columns_left_out"] == 50


def test_changes_stay_small_when_what_names_a_row_is_long(start):
    columns = ", ".join(f'"{number}{"x" * 5000}"' for number in range(100))
    words = "".join(f"CREATE VIRTUAL TABLE w{number} USING fts5(a);" for number in range(120))
    table = f"CREATE TABLE t({columns}, PRIMARY KEY({columns})) WITHOUT ROWID;"
    server, shop = start(table + words)
    server.run(shop, f"INSERT INTO t VALUES ({', '.join('1' * 100)})")
    changes = server.changes(shop)
    assert len(json.dumps(changes)) < 50_000
    assert (len(changes["not_compared"]), changes["not_compared_left_out"]) == (100, 20)


def test_an_error_does_not_give_a_long_statement_back(start):
    server, shop = start()
    with pytest.raises(Refused, match="no such table") as refused:
        server.run(shop, f'SELECT * FROM "{"x" * 100_000}"')
    assert len(str(refused.value)) < 1100


def test_go_back_reaches_the_last_states_and_forward_again(start):
    server, shop = start("CREATE TABLE t(a)", kept_states=3)
    for value in range(1, 6):
        assert server.run(shop, "INSERT INTO t VALUES (?)", [value])["state"] == value
    for state in (3, 5, 0, 4):
        assert server.go_back(shop, state) == {"state": state}
        assert server.run(shop, "SELECT count(*) FROM t")["rows"] == [[state]]
    with pytest.raises(Refused, match="0, .*, and so are 3, 4, 5"):
        server.go_back(shop, 2)
    # A new line from an old state has a number of its own.
    assert server.run(shop, "DELETE FROM t")["state"] == 6


def test_what_changes_nothing_makes_no_state(start):
    server, shop = start()
    for statement in ("SELECT 1", "DELETE FROM customers WHERE id = 99"):
        assert server.run(shop, statement)["state"] == 0


def test_statements_at_once_are_all_kept(start):
    server, shop = start("CREATE TABLE t(a)")
    ready = threading.Barrier(4)

    def insert(thread):
        ready.wait()
        for number in range(50):
            server.run(shop, "INSERT INTO t VALUES (?)", [thread * 100 + number])

    threads = [threading.Thread(target=insert, args=(number,)) for number in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert server.run(shop, "SELECT count(DISTINCT a) FROM t")["rows"] == [[200]]


def test_workspaces_are_counted_and_a_place_comes_back(start):
    server, shop = start(max_workspaces=2)
    second = server.open("shop.db")["workspace"]
    with pytest.raises(Refused, match=f"close one first: {shop}, {second}"):
        server.open("shop.db")
    server.close(shop)
    # One that fails to open takes no place.
    with pytest.raises(Refused):
        server.open("missing.db")
    server.open("shop.db")
    with pytest.raises(Refused, match="no workspace"):
        server.run(shop, "SELECT 1")
    with pytest.raises(Refused, match="no workspace"):
        server.close(shop)


def test_two_workspaces_of_one_file_are_apart(start):
    server, first = start()
    second = server.open("shop.db")["workspace"]
    server.run(first, "DELETE FROM orders")
    assert server.run(second, "SELECT count(*) FROM orders")["rows"] == [[3]]


def test_what_was_not_compared_is_said(start):
    server, shop = start("CREATE VIRTUAL TABLE words USING fts5(word); CREATE TABLE t(a)")
    server.run(shop, "INSERT INTO words VALUES ('hello')")
    changes = server.changes(shop)
    assert changes["tables"] == []
    assert [table["name"] for table in changes["not_compared"]] == ["words"]


def test_names_with_quotes_and_odd_columns_are_described(start):
    server, _ = start('CREATE TABLE "a""b"("c""d", e AS (1)); CREATE VIEW v AS SELECT 1 AS one')
    table, view = server.open("shop.db")["tables"]
    assert (table["name"], table["rows"]) == ('a"b', 0)
    assert [column["name"] for column in table["columns"]] == ['c"d', "e"]
    assert view["type"] == "view"
    assert "rows" not in view


@pytest.mark.parametrize(
    ("statement", "params", "said"),
    [
        ("SELEC 1", None, "syntax error"),
        ("SELECT * FROM missing", None, "no such table"),
        ("INSERT INTO customers(id) VALUES (1)", None, "UNIQUE"),
        ("SELECT ?", None, "parameter"),
        ("SELECT ?", [{"integer": str(2**70)}], "too large: SQLite keeps 64 bits"),
        ("SELECT CAST(x'ff' AS TEXT)", None, "not valid UTF-8"),
        ("", None, "empty"),
    ],
)
def test_a_statement_that_fails_says_why(start, statement, params, said):
    server, shop = start()
    with pytest.raises(Refused, match=said):
        server.run(shop, statement, params)


def test_settings_that_make_no_sense_are_refused(folder):
    for wrong in ({"policy": "trusted"}, {"seconds": 0}, {"max_workspaces": -1}):
        with pytest.raises(ValueError):
            Settings(**wrong)
    with pytest.raises(ValueError):
        Workspaces([])
