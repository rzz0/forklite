"""What the package says of itself, and what it needs."""

import ast
from pathlib import Path

import pytest

import forklite_mcp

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
