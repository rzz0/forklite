"""What reaches the disk: the copy of a file, and the making of a new one."""

import os
import sqlite3
import subprocess
import sys
import textwrap
import time
from contextlib import closing

import pytest

from forklite_mcp import files
from forklite_mcp.errors import Refused
from forklite_mcp.workspaces import Settings, Workspaces


def test_a_file_a_program_holds_locked_is_refused_in_time(folder, make):
    path = make("shop.db", "CREATE TABLE t(a); INSERT INTO t VALUES (1)")
    with closing(sqlite3.connect(path, isolation_level=None)) as writer:
        writer.execute("BEGIN EXCLUSIVE")
        began = time.monotonic()
        with pytest.raises(Refused, match="in use"):
            files.copy_database(path, max_bytes=10**6, wait=0.3)
        assert 0.3 <= time.monotonic() - began < 5


def test_a_file_that_is_let_go_in_time_is_copied(folder, make):
    path = make("shop.db", "CREATE TABLE t(a)")
    holder = subprocess.Popen(
        [
            sys.executable,
            "-c",
            textwrap.dedent("""
                import sqlite3, sys, time
                c = sqlite3.connect(sys.argv[1], isolation_level=None)
                c.execute("BEGIN EXCLUSIVE")
                print("held", flush=True)
                time.sleep(0.5)
                c.execute("COMMIT")
            """),
            path,
        ],
        stdout=subprocess.PIPE,
        text=True,
    )
    with holder:
        assert holder.stdout.readline() == "held\n"
        assert files.copy_database(path, max_bytes=10**6, wait=20)


def test_wal_mode_is_copied_with_what_was_committed_and_no_more(folder, make):
    path = make("wal.db", "PRAGMA journal_mode = WAL; CREATE TABLE t(a)")
    with closing(sqlite3.connect(path, isolation_level=None)) as writer:
        writer.execute("INSERT INTO t VALUES (1)")
        writer.execute("BEGIN IMMEDIATE")
        writer.execute("INSERT INTO t VALUES (2)")
        assert os.path.getsize(f"{path}-wal") > 0
        server = Workspaces([folder])
        opened = server.open(str(path))
        rows = server.run(opened["workspace"], "SELECT a FROM t")["rows"]
        writer.execute("ROLLBACK")
    assert rows == [[1]]


def test_a_transaction_that_was_cut_is_refused_and_nothing_changes(folder, make):
    path = make("cut.db", "CREATE TABLE t(a); INSERT INTO t VALUES (zeroblob(100000))")
    subprocess.run(
        [
            sys.executable,
            "-c",
            textwrap.dedent("""
                import os, sqlite3, sys
                c = sqlite3.connect(sys.argv[1], isolation_level=None)
                c.execute("PRAGMA cache_size = 1")
                c.execute("BEGIN")
                c.execute("UPDATE t SET a = randomblob(100000)")
                c.execute("INSERT INTO t SELECT randomblob(100000) FROM t")
                os._exit(0)
            """),
            path,
        ],
        check=True,
    )
    journal = path.with_name("cut.db-journal")
    before = path.read_bytes(), journal.read_bytes()
    with pytest.raises(Refused, match="cut in the middle"):
        files.copy_database(path, max_bytes=10**6, wait=1)
    assert (path.read_bytes(), journal.read_bytes()) == before


def test_what_is_no_database_is_refused_in_words(folder):
    (folder / "notes.txt").write_text("not a database " * 100)
    with pytest.raises(Refused, match="not a SQLite database"):
        Workspaces([folder]).open("notes.txt")


def test_an_empty_file_is_an_empty_database(folder):
    (folder / "empty.db").touch()
    assert Workspaces([folder]).open("empty.db")["tables"] == []


def test_a_file_over_the_limit_is_refused(folder, make):
    make("big.db", "CREATE TABLE t(a); INSERT INTO t VALUES (zeroblob(100000))")
    server = Workspaces([folder], Settings(max_file_bytes=50_000))
    with pytest.raises(Refused, match="opens up to 50000"):
        server.open("big.db")


def test_the_size_that_counts_is_with_the_wal(folder, make):
    path = make("wal.db", "PRAGMA journal_mode = WAL; CREATE TABLE t(a)")
    with closing(sqlite3.connect(path)) as writer:
        writer.execute("PRAGMA wal_autocheckpoint = 0")
        writer.execute("INSERT INTO t VALUES (zeroblob(100000))")
        writer.commit()
        assert path.stat().st_size < 50_000
        with pytest.raises(Refused, match="opens up to 50000"):
            files.copy_database(path, max_bytes=50_000, wait=1)


@pytest.mark.parametrize("name", ["a b.db", "a%20b.db", "a?mode=rwc.db", "a#b.db", "ação.db"])
def test_a_name_is_not_read_as_an_address(folder, make, name):
    if os.name == "nt" and "?" in name:
        pytest.skip("Windows has no such name")
    make(name, "CREATE TABLE here(a)")
    assert [table["name"] for table in Workspaces([folder]).open(name)["tables"]] == ["here"]


OUTSIDE = ["../out.db", "sub/../../out.db", "//server/share/x.db", "/x.db", "."]


@pytest.mark.parametrize("path", OUTSIDE + (["C:/x.db"] if os.name == "nt" else []))
def test_a_path_outside_the_folder_is_refused(folder, path):
    allowed = files.Folders([folder])
    for ask in (allowed.existing, allowed.new):
        with pytest.raises(Refused):
            ask(path)


def test_a_path_outside_is_refused_before_it_is_followed(folder, monkeypatch):
    """On Windows to follow `//server/share/x.db` is to speak to that server."""
    allowed = files.Folders([folder])

    def followed(path, *_, **__):
        raise AssertionError(f"{path} was followed")

    monkeypatch.setattr(files.Path, "resolve", followed)
    for ask in (allowed.existing, allowed.new):
        with pytest.raises(Refused, match="outside"):
            ask("//server/share/x.db")


def test_a_folder_given_through_a_link_takes_both_spellings(folder, tmp_path, make):
    path = make("shop.db", "CREATE TABLE t(a)")
    try:
        (tmp_path / "link").symlink_to(folder, target_is_directory=True)
    except OSError as error:
        pytest.skip(f"no links here: {error}")
    allowed = files.Folders([tmp_path / "link"])
    for spelled in ("shop.db", str(tmp_path / "link" / "shop.db"), str(path.resolve())):
        assert allowed.existing(spelled) == path.resolve()


@pytest.mark.parametrize("name", ["x" * 300, "x/" * 5000 + "x"])
def test_a_path_the_system_does_not_take_is_refused_in_words(folder, name):
    allowed = files.Folders([folder])
    with pytest.raises(Refused):
        allowed.existing(name)
    if name != "x" * 300:
        with pytest.raises(Refused):
            allowed.new(name)


def test_half_of_a_surrogate_pair_is_refused_on_every_system(folder):
    allowed = files.Folders([folder])
    for ask in (allowed.existing, allowed.new):
        with pytest.raises(Refused, match="that no name has"):
            ask("\ud800.db")


def test_a_folder_whose_name_only_begins_the_same_is_outside(folder, tmp_path):
    (tmp_path / "data-other").mkdir()
    with pytest.raises(Refused, match="outside"):
        files.Folders([folder]).new(str(tmp_path / "data-other" / "x.db"))


def test_a_link_that_leads_outside_is_refused(folder, tmp_path, make):
    outside = tmp_path / "data-outside"
    outside.mkdir()
    (outside / "secret.db").write_bytes(make("a.db", "CREATE TABLE t(a)").read_bytes())
    try:
        (folder / "dir").symlink_to(outside, target_is_directory=True)
        (folder / "file.db").symlink_to(outside / "secret.db")
        (folder / "dangling.db").symlink_to(outside / "made.db")
    except OSError as error:
        pytest.skip(f"no links here: {error}")
    allowed = files.Folders([folder])
    for path in ("dir/secret.db", "file.db"):
        with pytest.raises(Refused, match="outside"):
            allowed.existing(path)
    for path in ("dir/new.db", "dangling.db"):
        with pytest.raises(Refused, match="outside"):
            allowed.new(path)


@pytest.mark.skipif(os.name == "nt", reason="a pipe is not a file there")
def test_a_pipe_is_not_opened(folder):
    os.mkfifo(folder / "pipe")
    with pytest.raises(Refused, match="not a file"):
        files.Folders([folder]).existing("pipe")


NAMES = ["shop.db:stream", "CON", "nul.db", "Com1.db", "x.db.", "x.db ", "x.db-wal", "x.db-Journal"]


@pytest.mark.parametrize("name", [*NAMES, "a\0b", "a\nb", ""])
def test_a_name_that_is_not_a_file_of_its_own_is_refused(folder, name):
    with pytest.raises(Refused):
        files.Folders([folder]).new(name)


def test_an_export_does_not_replace_a_file(folder, make):
    kept = make("shop.db", "CREATE TABLE t(a)").read_bytes()
    server = Workspaces([folder])
    name = server.open("shop.db")["workspace"]
    with pytest.raises(Refused, match="never replaced"):
        server.export(name, "shop.db")
    assert (folder / "shop.db").read_bytes() == kept


def test_a_file_made_after_the_name_was_looked_at_is_not_replaced(folder):
    path = folder / "x.db"
    path.write_text("of another program")
    with pytest.raises(Refused, match="never replaced"):
        files.write_new(path, b"new")
    assert path.read_text() == "of another program"


def test_an_export_does_not_take_on_a_journal_that_was_left(folder, make):
    make("shop.db", "CREATE TABLE t(a)")
    (folder / "new.db-journal").write_text("left behind")
    server = Workspaces([folder])
    name = server.open("shop.db")["workspace"]
    with pytest.raises(Refused, match="part of the new database"):
        server.export(name, "new.db")
    assert not (folder / "new.db").exists()


def test_a_write_that_fails_leaves_no_file(folder, monkeypatch):
    def full(_descriptor):
        raise OSError(28, "No space left on device")

    monkeypatch.setattr(files.os, "fsync", full)
    with pytest.raises(Refused, match="No space left"):
        files.write_new(folder / "x.db", b"data")
    assert not (folder / "x.db").exists()


def test_two_folders_ask_for_the_whole_path(folder, tmp_path, make):
    path = make("shop.db", "CREATE TABLE t(a)")
    (tmp_path / "second").mkdir()
    allowed = files.Folders([folder, tmp_path / "second"])
    with pytest.raises(Refused, match="whole path"):
        allowed.existing("shop.db")
    assert allowed.existing(str(path)) == path.resolve()
