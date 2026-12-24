"""The two states a failure is between, kept in files.

The files are looked at with the standard `sqlite3`, against a database of its
own that ran the same statements. An error of a write is that of the system, or
is raised in the place of the call it would come from.
"""

import dis
import itertools
import json
import os
import re
import sqlite3
import subprocess
import sys
import textwrap
import threading
from datetime import datetime
from pathlib import Path

import pytest

import forklite
from forklite import _writer
from forklite._writer import Writer

SCHEMA = "CREATE TABLE t(id INTEGER PRIMARY KEY, pad); CREATE INDEX i ON t(pad);"
FILL = "INSERT INTO t(pad) VALUES ('one'), (2.5), (NULL), (x'00ff'), ('é')"
CHANGE = "DELETE FROM t WHERE id = 2"
GROW = "INSERT INTO t(pad) VALUES (zeroblob(100000))"
BEFORE = forklite.Database().head.executescript(SCHEMA).execute(FILL)
AFTER = BEFORE.execute(CHANGE).execute(GROW)
SIZE = BEFORE.size_bytes + AFTER.size_bytes
ALL = ["after.db", "before.db", "failure.json"]
WAIT = 60


def files(directory):
    """The path of every file below the directory."""
    return sorted(str(path) for path in Path(directory).rglob("*") if path.is_file())


def dump(connection):
    try:
        assert connection.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
        return list(connection.iterdump())
    finally:
        connection.close()


def stock(*scripts):
    """The dump of a database of the standard module that ran the scripts."""
    connection = sqlite3.connect(":memory:")
    for script in scripts:
        connection.executescript(script)
    return dump(connection)


def kept(writer, name="test", before=BEFORE, after=AFTER, note=None):
    """The directory the failure is in, or `None`."""
    told = []
    writer.write_failure(name, before, after, told, note)
    if not told:
        return None
    (path,) = told
    assert writer.written[-1] == (path, before.size_bytes + after.size_bytes)
    assert os.path.basename(path) == "failure.json"
    return Path(path).parent


def says(directory):
    return json.loads((directory / "failure.json").read_bytes())


class Stand:
    """In the place of a snapshot, with a `save` of its own."""

    def __init__(self, snapshot, save):
        self.size_bytes, self.save = snapshot.size_bytes, save


# ---------------------------------------------------------------------------
# What is written.


def test_both_states_open_in_a_stock_sqlite(tmp_path):
    directory = kept(Writer(tmp_path / "not" / "there", 1, SIZE))
    assert directory == tmp_path / "not" / "there" / "test"
    assert sorted(os.listdir(directory)) == ALL
    assert (directory / "before.db").read_bytes() == BEFORE.to_bytes()
    assert (directory / "after.db").read_bytes() == AFTER.to_bytes()
    assert dump(sqlite3.connect(directory / "before.db")) == stock(SCHEMA, FILL)
    assert dump(sqlite3.connect(directory / "after.db")) == stock(SCHEMA, FILL, CHANGE, GROW)


def test_a_database_with_nothing_in_it_is_kept_too(tmp_path):
    empty = forklite.Database().head
    directory = kept(Writer(tmp_path, 1, 0), before=empty, after=empty)
    assert dump(sqlite3.connect(directory / "before.db")) == stock()
    assert says(directory)["bytes"] == {"before.db": 0, "after.db": 0}


class Clock:
    @staticmethod
    def now(zone):
        return datetime(2026, 1, 2, 3, 4, 5, 678_901, zone)


def test_the_metadata_says_what_it_is_to_say_and_no_more(tmp_path, monkeypatch):
    monkeypatch.setattr(_writer, "datetime", Clock)
    name = "tests/test_x.py::test_é[\udcff\n\0" + "x" * 5000 + "]"
    writer = Writer(tmp_path, 1, SIZE)
    assert kept(writer, after=AFTER.execute(GROW)) is None
    directory = kept(writer, name, note="a note")
    assert says(directory) == {
        "layout": 1,
        "forklite": forklite.__version__,
        "sqlite": forklite.sqlite_version(),
        "time": "2026-01-02T03:04:05+00:00",
        "name": name,
        "bytes": {file: (directory / file).stat().st_size for file in ("before.db", "after.db")},
        "left_out": {"max_files": 0, "max_bytes": 1},
        "note": "a note",
    }


def test_the_metadata_is_written_last(tmp_path):
    seen = []

    def save(snapshot):
        def look(path):
            seen.append((os.path.basename(path), sorted(os.listdir(tmp_path / "test"))))
            snapshot.save(path)

        return Stand(snapshot, look)

    kept(Writer(tmp_path, 1, SIZE), before=save(BEFORE), after=save(AFTER))
    assert seen == [("before.db", []), ("after.db", ["before.db"])]


# ---------------------------------------------------------------------------
# The budget.


@pytest.mark.parametrize(
    ("max_files", "max_bytes", "fit", "over"),
    [
        (3, 100 * SIZE, 3, "max_files"),
        (0, 100 * SIZE, 0, "max_files"),
        (100, 3 * SIZE, 3, "max_bytes"),
        (100, 3 * SIZE - 1, 2, "max_bytes"),
        (100, SIZE - 1, 0, "max_bytes"),
    ],
)
def test_threads_write_no_more_than_the_budget_has(max_files, max_bytes, fit, over, tmp_path):
    writer, start = Writer(tmp_path / "kept", max_files, max_bytes), threading.Barrier(8)
    told, errors = [], []

    def work():
        try:
            start.wait(WAIT)
            for _ in range(3):
                writer.write_failure("test", BEFORE, AFTER, told)
        except BaseException as error:
            errors.append(error)

    threads = [threading.Thread(target=work) for _ in range(8)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    assert errors == [] and len(told) == fit
    assert sorted(writer.written) == sorted((path, SIZE) for path in told)
    assert writer.left_out_by == {"max_files": 0, "max_bytes": 0} | {over: 24 - fit}
    assert writer.left_out == 24 - fit
    # Both or neither, and where nothing was written no directory either.
    directories = list((tmp_path / "kept").iterdir()) if fit else list(tmp_path.iterdir())
    assert {str(directory / "failure.json") for directory in directories} == set(told)
    assert [sorted(os.listdir(directory)) for directory in directories] == [ALL] * fit


def test_a_failure_that_is_left_out_is_not_asked_for_its_bytes(tmp_path):
    def save(_path):
        pytest.fail("it was written")

    before, after = Stand(BEFORE, save), Stand(AFTER, save)
    assert kept(Writer(tmp_path, 0, SIZE), before=before, after=after) is None


def test_a_state_and_a_failure_share_the_budget_of_a_writer(tmp_path):
    writer, told = Writer(tmp_path, 2, 100 * SIZE), []
    writer.write("test", BEFORE, told)
    assert kept(writer) == tmp_path / "test-2" and kept(writer) is None
    assert told == [str(tmp_path / "test" / "state.db")] and writer.left_out == 1


# ---------------------------------------------------------------------------
# What is there stays.


def test_nothing_that_is_there_is_replaced_or_removed(tmp_path):
    (tmp_path / "test").mkdir()
    for file in ALL:
        (tmp_path / "test" / file).write_bytes(b"another run")
    (tmp_path / "test-2").mkdir()
    (tmp_path / "test-3").write_bytes(b"a file")
    assert kept(Writer(tmp_path, 1, SIZE)) == tmp_path / "test-4"
    assert [(tmp_path / "test" / file).read_bytes() for file in ALL] == [b"another run"] * 3
    assert os.listdir(tmp_path / "test-2") == []
    assert (tmp_path / "test-3").read_bytes() == b"a file"


def test_processes_that_write_below_one_directory_do_not_meet(tmp_path):
    body = """
    import sys
    import forklite
    from forklite._writer import Writer

    before = forklite.Database().head.execute("CREATE TABLE t(who)")
    after = before.execute("INSERT INTO t VALUES (?)", (sys.argv[1],))
    writer, told = Writer("kept", 100, 1 << 30), []
    print("ready", flush=True)
    sys.stdin.readline()
    for _ in range(20):
        writer.write_failure("test", before, after, told, sys.argv[1])
    print(*told, sep="\\n")
    """
    running = {
        name: subprocess.Popen(
            [sys.executable, "-c", textwrap.dedent(body), name],
            cwd=tmp_path,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        for name in ("one", "two")
    }
    said = {}
    try:
        for process in running.values():
            assert process.stdout.readline() == "ready\n", process.stderr.read()
        for process in running.values():
            process.stdin.write("\n")
            process.stdin.flush()
        for name, process in running.items():
            out, err = process.communicate(timeout=WAIT)
            assert process.returncode == 0, err
            said[name] = out.split("\n")[:-1]
    finally:
        for process in running.values():
            process.kill()
    assert [len(paths) for paths in said.values()] == [20, 20]
    directories = sorted(str(path) for path in (tmp_path / "kept").iterdir())
    assert directories == sorted(os.path.dirname(path) for path in sum(said.values(), []))
    for name, paths in said.items():
        for path in paths:
            directory = Path(path).parent
            assert sorted(os.listdir(directory)) == ALL and says(directory)["note"] == name
            database = forklite.load(directory / "after.db")
            assert database.head.query("SELECT who FROM t") == [(name,)]


# ---------------------------------------------------------------------------
# The names.


@pytest.mark.parametrize(
    ("name", "directory"),
    [
        ("tests/test_x.py::test_y[a/b:c*d]", "tests_test_x_py_test_y_a_b_c_d"),
        ("test_y[-1]", "test_y_-1"),
        ("Test_Upper", "test_upper"),
        ("../../up", "up"),
        ("C:\\up", "c_up"),
        ("ends. . ", "ends"),
        ("--option", "option"),
        ('<>:"/\\|?*\0\n', "unnamed"),
        ("", "unnamed"),
        ("ação", "a_o"),
        ("テスト", "unnamed"),
        ("CON", "_con"),
        ("nul.", "_nul"),
        ("aux", "_aux"),
        ("Prn ", "_prn"),
        ("com1", "_com1"),
        ("LPT9", "_lpt9"),
        ("con.txt", "con_txt"),
        ("console", "console"),
        ("a" * 99 + "/b", "a" * 99),
        ("a" * 500, "a" * 100),
    ],
)
def test_a_name_is_made_one_that_every_system_takes(name, directory, tmp_path):
    # Below a short path, for the cut goes by its length too.
    assert _writer._directory_name(name, 100) == directory
    made = kept(Writer(tmp_path, 1, SIZE), name)
    assert directory.startswith(made.name) and made.parent == tmp_path
    assert sorted(os.listdir(made)) == ALL and says(made)["name"] == name


def test_names_that_come_to_the_same_have_a_directory_each(tmp_path):
    writer = Writer(tmp_path, 10, 10 * SIZE)
    names = ["test[a/b]", "test[a:b]", "TEST[A/B]", "test[a/b]"]
    directories = [kept(writer, name) for name in names]
    # By a number, and so on a system that tells the two cases apart too.
    assert [path.name for path in directories] == [
        "test_a_b",
        "test_a_b-2",
        "test_a_b-3",
        "test_a_b-4",
    ]
    assert [says(path)["name"] for path in directories] == names


@pytest.mark.parametrize("letter", ["d", "é"])
def test_the_whole_path_is_one_that_windows_takes(letter, tmp_path):
    # `é` is two bytes and one character: the room is found by the bytes.
    base = tmp_path / letter
    while len(os.fsencode(base)) < 190:
        base /= letter * min(50, (190 - len(os.fsencode(base))) // len(letter.encode()) or 1)
    writer = Writer(base, 200, 200 * SIZE)
    # So that the number is as long as one can be.
    base.mkdir(parents=True)
    room = 259 - len(os.fsencode(base)) - len("/-281474976710655/before.db-journal")
    name = "a" * max(room, 8)
    for number in range(1, 101):
        (base / (name if number == 1 else f"{name}-{number}")).mkdir()
    made = kept(writer, "a" * 500)
    assert re.fullmatch(f"{name}-[0-9]+", made.name)
    assert room < 8 or len(str(made / "before.db-journal")) <= 259


def test_below_a_path_that_is_too_long_a_name_is_still_there(tmp_path):
    # Whether the system takes it is for the system to say.
    made = []

    class Told(Writer):
        def _write(self, name, *_args):
            made.append(name)

    kept(Told(tmp_path / ("d" * 300), 1, SIZE), "test_something")
    assert made == ["test_som"]


# ---------------------------------------------------------------------------
# What goes wrong.


class Full:
    """A file that takes half of what it is given."""

    def __init__(self, *args, **options):
        self.file = open(*args, **options)

    def __enter__(self):
        return self

    def __exit__(self, *_error):
        self.file.close()

    def write(self, text):
        self.file.write(text[: len(text) // 2])
        raise OSError("no room")


def fails(*_args, **_options):
    raise OSError("no room")


def leaves_some(path):
    Path(path).write_bytes(b"half")
    raise OSError("no room")


STEPS = ["makedirs", "mkdir", "before", "before, some", "after", "after, some", "open", "write"]
STEPS += ["rename"]


def failing(step, patch):
    """The two states, one of which or the system fails at the step."""
    before, after = BEFORE, AFTER
    if step.startswith("before"):
        before = Stand(BEFORE, leaves_some if "some" in step else fails)
    elif step.startswith("after"):
        after = Stand(AFTER, leaves_some if "some" in step else fails)
    elif step in ("open", "write"):
        patch.setattr(_writer, "open", fails if step == "open" else Full, raising=False)
    else:
        patch.setattr(os, step, fails)
    return before, after


@pytest.mark.parametrize("step", STEPS)
def test_a_write_that_fails_at_any_step_leaves_nothing(step, tmp_path, monkeypatch):
    writer, told = Writer(tmp_path / "kept", 1, SIZE), []
    with monkeypatch.context() as patch:
        before, after = failing(step, patch)
        with pytest.raises(OSError, match="no room"):
            writer.write_failure("test", before, after, told)
    assert (told, writer.written, writer.left_out) == ([], [], 0)
    assert list(tmp_path.glob("kept/*")) == []
    # And its budget is there for the next.
    assert kept(writer) == tmp_path / "kept" / "test"


@pytest.mark.parametrize("limits", [(1, 100 * SIZE), (100, SIZE)])
@pytest.mark.parametrize("states", [1, 2])
def test_a_write_that_fails_gives_back_what_it_took_and_no_more(states, limits, tmp_path):
    # Held by one of the two limits alone: the other would hide it.
    writer, told = Writer(tmp_path, *limits), []

    def write(save):
        if states == 1:
            state = Stand(AFTER, save)
            state.size_bytes = SIZE
            writer.write("test", state, told)
        else:
            writer.write_failure("test", BEFORE, Stand(AFTER, save), told)

    for _ in range(2):
        with pytest.raises(OSError, match="no room"):
            write(fails)
    for _ in range(3):
        write(AFTER.save)
    assert (len(told), writer.left_out) == (1, 2)


@pytest.mark.parametrize("step", ["before, some", "after", "open", "write", "rename"])
def test_what_cannot_be_removed_has_no_metadata_and_stays_in_the_budget(
    step, tmp_path, monkeypatch
):
    writer, told = Writer(tmp_path, 1, SIZE), []
    unlink = os.unlink

    def held(path, *args, **options):
        if os.path.basename(path) == "before.db":
            raise PermissionError("held")
        unlink(path, *args, **options)

    with monkeypatch.context() as patch:
        before, after = failing(step, patch)
        patch.setattr(os, "unlink", held)
        with pytest.raises(OSError, match="no room"):
            writer.write_failure("test", before, after, told)
    # What can be removed is, whatever comes before it.
    assert files(tmp_path) == [str(tmp_path / "test" / "before.db")]
    assert (told, writer.written) == ([], [])
    assert kept(writer) is None and writer.left_out == 1


def test_a_file_of_another_in_the_directory_is_not_removed(tmp_path):
    def save(path):
        Path(path).with_name("other").write_bytes(b"of another")
        raise OSError("no room")

    with pytest.raises(OSError, match="no room"):
        kept(Writer(tmp_path, 1, SIZE), after=Stand(AFTER, save))
    assert files(tmp_path) == [str(tmp_path / "test" / "other")]


def test_the_error_of_a_write_is_beside_that_of_the_test(tmp_path):
    (tmp_path / "file").write_bytes(b"no directory")
    writer = Writer(tmp_path / "file", 1, SIZE)
    try:
        raise AssertionError("of the test")
    except AssertionError as error:
        was = error.__cause__, error.__context__, error.__traceback__
        with pytest.raises(FileExistsError) as raised:
            kept(writer)
        assert raised.value.__context__ is error
        assert (error.__cause__, error.__context__, error.__traceback__) == was
    assert (tmp_path / "file").read_bytes() == b"no directory"


class Sent(BaseException):
    """What is sent to the thread."""


@pytest.mark.skipif(
    sys.version_info[:2] == (3, 12), reason="Python 3.12 can crash when it is traced again"
)
def test_an_exception_sent_at_any_place_leaves_no_failure_that_is_not_whole(tmp_path):
    # As `test_map.py` does it: Python raises one where a call returns, a
    # function begins or a loop goes round.
    def call(place, writer, told):
        count, takes = itertools.count(1), {}

        def trace(frame, event, _arg):
            if frame.f_code.co_filename != _writer.__file__:
                return None
            frame.f_trace_opcodes = True
            if event == "call":
                takes[frame] = True
            if event == "opcode":
                if takes.get(frame) and next(count) == place:
                    raise Sent
                step = dis.opname[frame.f_code.co_code[frame.f_lasti]]
                takes[frame] = step.startswith(("CALL", "RESUME", "JUMP_BACKWARD", "POP_JUMP_B"))
            return trace

        tracer = sys.gettrace()
        sys.settrace(trace)
        try:
            writer.write_failure("test", BEFORE, AFTER, told)
        except Sent:
            return True
        finally:
            sys.settrace(tracer)
        return False

    ways = set()
    for place in itertools.count(1):
        base, told = tmp_path / str(place), []
        writer = Writer(base, 1, SIZE)
        sent = call(place, writer, told)
        whole = [str(path) for path in base.rglob("failure.json")]
        assert told == whole == [path for path, _ in writer.written], place
        for path in whole:
            assert sorted(os.listdir(os.path.dirname(path))) == ALL, place
            assert says(Path(path).parent)["name"] == "test", place
        # The lock is free, and there is no second one within the budget.
        assert (kept(writer) is None) or not whole, place
        ways.add((sent, bool(whole)))
        if not sent:
            break
    assert place > 30 and ways == {(True, False), (True, True), (False, True)}
