import sqlite3
from contextlib import closing

import pytest


@pytest.fixture
def folder(tmp_path):
    """The folder a server is given."""
    folder = tmp_path / "data"
    folder.mkdir()
    return folder


@pytest.fixture
def make(folder):
    """Makes a database in the folder, by the `sqlite3` of Python."""

    def make(name, script):
        with closing(sqlite3.connect(folder / name)) as connection:
            connection.executescript(script)
            connection.commit()
        return folder / name

    return make
