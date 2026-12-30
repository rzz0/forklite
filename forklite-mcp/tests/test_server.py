"""The tools as a client of the protocol sees them, in this process and in one
of their own."""

import asyncio
import json
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

import pytest
from mcp import Client, StdioServerParameters

import forklite_mcp
from forklite_mcp import server
from forklite_mcp.workspaces import Settings, Workspaces

SHOP = """
CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT);
INSERT INTO customers VALUES (1, 'Augusta'), (2, 'Grace'), (3, 'Grace');
"""
TOOLS = {
    "open_database",
    "run_sql",
    "show_changes",
    "go_back",
    "export_database",
    "close_database",
}


async def answer(client, tool, **arguments):
    result = await client.call_tool(tool, arguments)
    assert not result.is_error, result.content
    # A client that does not know of structured content reads the text.
    assert json.loads(result.content[0].text) == result.structured_content
    return result.structured_content


async def refusal(client, tool, **arguments):
    result = await client.call_tool(tool, arguments)
    assert result.is_error
    return result.content[0].text


async def work_through(client, folder):
    """Every tool once, and a refusal of each kind."""
    assert {tool.name for tool in (await client.list_tools()).tools} == TOOLS
    shop = (await answer(client, "open_database", path="shop.db"))["workspace"]
    ran = await answer(
        client,
        "run_sql",
        workspace=shop,
        statement="DELETE FROM customers WHERE id = ? RETURNING name",
        params=[3],
    )
    assert (ran["rows"], ran["state"]) == ([["Grace"]], 1)
    changes = await answer(client, "show_changes", workspace=shop)
    assert changes["tables"][0]["first_deleted_keys"] == [[3]]
    assert await answer(client, "go_back", workspace=shop) == {"state": 0}
    assert await answer(client, "go_back", workspace=shop, state=1) == {"state": 1}
    await answer(client, "export_database", workspace=shop, path="clean.db")
    with closing(sqlite3.connect(folder / "clean.db")) as connection:
        assert connection.execute("SELECT count(*) FROM customers").fetchone() == (2,)
    assert "never replaced" in await refusal(
        client, "export_database", workspace=shop, path="shop.db"
    )
    assert "outside" in await refusal(client, "open_database", path="../x.db")
    drop = await refusal(client, "run_sql", workspace=shop, statement="DROP TABLE customers")
    assert "the person who started the server sets this" in drop
    assert await answer(client, "close_database", workspace=shop) == {"closed": shop}
    assert "no workspace" in await refusal(client, "show_changes", workspace=shop)


@pytest.mark.parametrize("mode", ["auto", "legacy"])
def test_in_this_process(folder, make, mode):
    """With the protocol of today, and with the handshake of the ones before."""
    make("shop.db", SHOP)

    async def run():
        async with Client(server.build(Workspaces([folder])), mode=mode) as client:
            await work_through(client, folder)

    asyncio.run(run())


@pytest.mark.parametrize("mode", ["auto", "legacy"])
def test_as_a_process(folder, make, mode):
    make("shop.db", SHOP)
    source = str(Path(forklite_mcp.__file__).parent.parent)
    command = StdioServerParameters(
        command=sys.executable,
        args=["-m", "forklite_mcp", str(folder)],
        env={"PYTHONPATH": source},
    )

    async def run():
        async with Client(command, mode=mode) as client:
            await work_through(client, folder)

    asyncio.run(run())


def test_values_go_through_the_protocol_unchanged(folder, make):
    make("shop.db", "CREATE TABLE t(a)")
    given = [None, 5, "5", 1.5, 2**53, {"integer": "9007199254740993"}, {"blob": "00ff"}]
    given.append({"real": "Infinity"})

    async def run():
        async with Client(server.build(Workspaces([folder]))) as client:
            shop = (await answer(client, "open_database", path="shop.db"))["workspace"]
            marks = ", ".join("?" * len(given))
            ran = await answer(
                client, "run_sql", workspace=shop, statement=f"SELECT {marks}", params=given
            )
            named = await answer(
                client, "run_sql", workspace=shop, statement="SELECT :a", params={"a": "5"}
            )
            return ran["rows"], named["rows"]

    (row,), named = asyncio.run(run())
    assert row == [*given[:6], {"blob": "00ff", "bytes": 2}, {"real": "Infinity"}]
    assert named == [["5"]]


def test_calls_at_once_are_all_kept(folder, make):
    make("shop.db", "CREATE TABLE t(a)")

    async def run():
        async with Client(server.build(Workspaces([folder]))) as client:
            shop = (await answer(client, "open_database", path="shop.db"))["workspace"]
            await asyncio.gather(
                *(
                    answer(
                        client,
                        "run_sql",
                        workspace=shop,
                        statement="INSERT INTO t VALUES (?)",
                        params=[number],
                    )
                    for number in range(100)
                )
            )
            ran = await answer(
                client, "run_sql", workspace=shop, statement="SELECT count(*) FROM t"
            )
            return ran["rows"]

    assert asyncio.run(run()) == [[100]]


def test_only_what_is_safe_says_it_only_reads(folder):
    async def run():
        async with Client(server.build(Workspaces([folder]))) as client:
            return (await client.list_tools()).tools

    tools = {tool.name: tool for tool in asyncio.run(run())}
    assert [name for name in tools if tools[name].annotations.read_only_hint] == ["show_changes"]
    assert all(tool.annotations.open_world_hint is False for tool in tools.values())
    assert all(tool.description for tool in tools.values())


def test_the_command_line_is_the_settings(folder):
    assert server.parse([str(folder)]).settings == Settings()
    made = server.parse(
        [
            str(folder),
            "--policy=read_only",
            "--seconds=1.5",
            "--statement-mib=1",
            "--workspace-mib=2",
            "--max-file-mb=3",
            "--workspaces=4",
            "--states=5",
        ]
    )
    assert made.settings == Settings(
        policy="read_only",
        seconds=1.5,
        statement_pages=256,
        workspace_pages=512,
        max_file_bytes=3_000_000,
        max_workspaces=4,
        kept_states=5,
    )


@pytest.mark.parametrize(
    "arguments",
    [[], ["missing"], [".", "--policy=trusted"], [".", "--seconds=0"], [".", "--states=x"]],
)
def test_a_command_line_that_makes_no_sense_is_refused(arguments, capsys, folder, monkeypatch):
    monkeypatch.chdir(folder)
    with pytest.raises(SystemExit) as ended:
        server.parse(arguments)
    assert ended.value.code == 2
    assert "usage: forklite-mcp" in capsys.readouterr().err
