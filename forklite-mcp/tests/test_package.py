"""What the package says of itself, and what it needs."""

import ast
import asyncio
import re
from pathlib import Path

import pytest

import forklite_mcp
from forklite_mcp import server

PROJECT = Path(__file__).resolve().parent.parent


@pytest.mark.parametrize("name", ["LICENSE-APACHE", "LICENSE-MIT"])
def test_the_licences_are_those_of_the_repository(name):
    assert (PROJECT / name).read_text() == (PROJECT.parent / name).read_text()


def test_only_the_server_knows_of_the_protocol():
    """So that the SDK can be changed for something else."""
    needs = set()
    for path in Path(forklite_mcp.__file__).parent.glob("*.py"):
        for node in ast.walk(ast.parse(path.read_text(encoding="utf-8"))):
            names = []
            if isinstance(node, ast.Import):
                names = [name.name for name in node.names]
            elif isinstance(node, ast.ImportFrom) and node.level == 0:
                names = [node.module]
            if any(name.split(".")[0] in ("mcp", "pydantic") for name in names):
                needs.add(path.name)
    assert needs == {"server.py"}


def test_the_readme_has_every_option_and_tool_with_what_it_is(capsys):
    readme = (PROJECT / "README.md").read_text(encoding="utf-8")
    rows = dict(re.findall(r"^\| `(--[a-z-]+)` \| `?([\w.]+)`? \|", readme, re.MULTILINE))
    with pytest.raises(SystemExit):
        server.parse(["--help"])
    said = " ".join(capsys.readouterr().out.split())
    options = dict(re.findall(r"(--[a-z-]+) (?:N|\{[^}]*\}) [^()]*\(default: ([\w.]+)\)", said))
    assert len(options) == 7
    assert rows == options

    tools = asyncio.run(server.build(server.parse([str(PROJECT)])).list_tools())
    described = re.findall(r"^\| `(\w+)` \|", readme, re.MULTILINE)
    assert described == [tool.name for tool in tools]
