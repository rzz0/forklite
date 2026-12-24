"""The catalog: names, what a reader finds, and what is left when a call is
interrupted, killed, refused by the system or met by another."""

import enum
import errno
import hashlib
import itertools
import json
import os
import pickle
import re
import shutil
import subprocess
import sys
import threading
from pathlib import Path

import pytest

import forklite
import forklite.catalog
from forklite.catalog import Catalog

NT = os.name == "nt"
if NT:
    import _winapi
MODULE = forklite.catalog.__file__


@pytest.fixture
def impatient(monkeypatch):
    """A call that does not have its turn at once is told so."""
    monkeypatch.setattr(forklite.catalog, "_PATIENCE", 0)


def state(value):
    """A snapshot that says which one it is."""
    return forklite.Database().head.executescript(
        f"CREATE TABLE t(v); INSERT INTO t VALUES ('{value}');"
    )


OLD, NEW, OTHER = state("old"), state("new"), state("other")
WHICH = {hashlib.sha256(s.to_bytes()).hexdigest(): s for s in (OLD, NEW, OTHER)}


class Broken:
    """A snapshot for which there is no space: its file gets no further than
    its first bytes."""

    size_bytes = OLD.size_bytes
    to_bytes = OLD.to_bytes

    def save(self, path):
        Path(path).with_name("fork0001.tmp").write_bytes(OLD.to_bytes()[:100])
        no_space()


def no_space():
    raise OSError(errno.ENOSPC, "no space, says the test")


@pytest.fixture(autouse=True)
def broken(monkeypatch):
    monkeypatch.setattr(forklite.catalog, "Snapshot", (forklite.Snapshot, Broken))


@pytest.fixture
def catalog(tmp_path):
    return Catalog(tmp_path / "images")


def held(catalog, name="base"):
    """The snapshot the name is at, after a look at every byte of its image,
    or `None`."""
    try:
        image = catalog.get(name)
    except FileNotFoundError:
        assert name not in catalog.names()
        return None
    assert name in catalog.names()
    data = Path(image.path).read_bytes()
    assert hashlib.sha256(data).hexdigest() == image.sha256
    assert (image.name, image.size_bytes) == (name, len(data))
    return WHICH[image.sha256]


def files(directory):
    """What is below the directory but for the file that is locked, with the
    tokens taken out of the names."""
    found = {one.relative_to(directory).as_posix() for one in Path(directory).rglob("*")}
    found.discard("catalog.lock")
    return sorted(re.sub(r"\.[0-9a-f]{16}(?=[/.]|$)", ".#", one) for one in found)


# All that is there of one name, when nothing is left over.
ONE = ["image-base.#", "image-base.#/image.db", "image-base.json"]


def test_an_image_is_found_by_its_name_and_opens_as_any_file(catalog, tmp_path):
    assert catalog.names() == [] and not (tmp_path / "images").exists()
    assert catalog.put("base", OLD) is None
    image = catalog.get("base")
    data = OLD.to_bytes()
    assert Path(image.path).read_bytes() == data
    assert Path(image.path).is_absolute()
    assert (image.name, image.size_bytes) == ("base", OLD.size_bytes) == ("base", len(data))
    assert image.sha256 == hashlib.sha256(data).hexdigest()
    assert catalog.names() == ["base"] and files(tmp_path / "images") == ONE

    # What is given at `load` is all there is: nothing of it is in the file.
    db = forklite.load(image.path, policy="read_only", max_rows=7, deadline=2.0)
    assert (db.policy, db.deadline, db.quota_pages) == ("read_only", 2.0, None)
    assert db.head.query("SELECT v FROM t") == [("old",)]
    (manifest,) = (tmp_path / "images").glob("*.json")
    assert set(json.loads(manifest.read_text())) == {
        "forklite_image",
        "name",
        "put",
        "size_bytes",
        "sha256",
    }

    with pytest.raises(AttributeError):
        image.path = "another"
    assert pickle.loads(pickle.dumps(image)) == image == catalog.get("base")


def test_an_empty_database_and_a_page_size_of_512_are_images_too(catalog):
    small = OLD.fork()
    small.executescript("PRAGMA page_size = 512; VACUUM;")
    for name, snapshot in (("empty", forklite.Database().head), ("small", small.snapshot())):
        catalog.put(name, snapshot)
        image = catalog.get(name)
        assert image.size_bytes == snapshot.size_bytes == os.path.getsize(image.path)
        assert forklite.load(image.path).head.to_bytes() == snapshot.to_bytes()


def test_a_name_is_replaced_only_if_that_is_asked_for(catalog, tmp_path):
    catalog.put("base", OLD, replace=True)  # nothing has the name yet
    first = catalog.get("base")
    with pytest.raises(FileExistsError, match="'base'"):
        catalog.put("base", NEW)
    assert catalog.get("base") == first and held(catalog) is OLD
    assert files(tmp_path / "images") == ONE

    catalog.put("base", NEW, replace=True)
    assert held(catalog) is NEW and files(tmp_path / "images") == ONE
    # A path is of one put: it holds what that wrote or nothing.
    second = catalog.get("base")
    assert second.path != first.path and not os.path.exists(first.path)
    catalog.put("base", OLD, replace=True)
    assert catalog.get("base").path not in (first.path, second.path)


def test_a_name_that_is_removed_is_gone_and_can_be_put_again(catalog, tmp_path):
    catalog.put("base", OLD)
    catalog.put("other", OTHER)
    assert catalog.names() == ["base", "other"]
    assert catalog.remove("base") is None
    assert catalog.names() == ["other"] and held(catalog, "other") is OTHER
    for call in (catalog.get, catalog.remove):
        with pytest.raises(FileNotFoundError, match="'base'"):
            call("base")
    catalog.put("base", NEW)
    assert held(catalog) is NEW
    catalog.remove("base")
    catalog.remove("other")
    assert files(tmp_path / "images") == []


def test_a_catalog_is_its_directory(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    catalog = Catalog("images")
    catalog.put("base", OLD)
    monkeypatch.chdir(tmp_path.parent)
    assert held(catalog) is OLD
    # Moved as a whole, it is a catalog where it is then.
    os.rename(tmp_path / "images", tmp_path / "moved")
    assert held(Catalog(os.fsencode(tmp_path / "moved"))) is OLD
    assert catalog.names() == []


# Names that systems change, keep for themselves or take for another, in a
# form the catalog accepts: each is a name like any other.
ACCEPTED = [
    *("a", "0", "a.json", "a.json.json", "a.tmp", "a..b", "a-b", "a_b", "v1.2", "image"),
    "image.db",
    *("con", "con.db", "nul", "aux", "prn", "com1", "lpt9", "conin", "image-a", "fork0001.tmp"),
    *("a.0123456789abcdef", "a.0123456789abcdef.tmp", "a.0123456789abcdef.json", "x" * 64),
]
REFUSED = [
    *("", " ", "a ", " a", "a.", ".a", ".", "..", "../a", "a/b", "a\\b", "/a", "C:a", "C:\\a"),
    *("A", "Base", "CON", "\u00e9", "e\u0301", "\u00df", "\u017f", "\u212a", "\uff41", "\u0661"),
    *("a\n", "a:b", "a\0b", "a\tb", "a*", "a?", "a~1", "-a", "a-", "_a", "a_", "x" * 65, "a%2fb", "\ud800"),
]


def test_every_name_that_is_accepted_is_an_image_of_its_own(catalog, tmp_path):
    for name in ACCEPTED:
        catalog.put(name, state(name))
    assert catalog.names() == sorted(ACCEPTED)
    for turn in range(2):
        for name in ACCEPTED:
            db = forklite.load(catalog.get(name).path)
            assert db.head.query("SELECT v FROM t") == [(name if turn == 0 else name + "!",)]
        for name in ACCEPTED:
            catalog.put(name, state(name + "!"), replace=True)
    # Not more than the directory beside this test, and what goes takes
    # nothing with it.
    assert [one.name for one in tmp_path.iterdir()] == ["images"]
    for at, name in enumerate(ACCEPTED, 1):
        catalog.remove(name)
        assert catalog.names() == sorted(ACCEPTED[at:])
        for other in ACCEPTED[at:]:
            catalog.get(other)
    assert files(tmp_path / "images") == []


@pytest.mark.parametrize("name", REFUSED, ids=ascii)
def test_any_other_name_is_refused_by_every_call(name, catalog, tmp_path):
    for call in (catalog.get, catalog.remove, lambda n: catalog.put(n, OLD, replace=True)):
        with pytest.raises(ValueError, match="is not a name for an image"):
            call(name)
    assert files(tmp_path) == []


def test_a_wrong_argument_is_told_before_anything_is_written(catalog, tmp_path):
    for name in (None, 1, b"base", Path("base")):
        with pytest.raises(TypeError, match="is a str"):
            catalog.put(name, OLD)
    for snapshot in (None, OLD.to_bytes(), forklite.Database()):
        with pytest.raises(TypeError, match="is of a Snapshot"):
            catalog.put("base", snapshot)
    with pytest.raises(TypeError):
        Catalog(None)
    assert files(tmp_path) == []


def test_a_str_that_formats_as_something_else_is_the_text_it_is(catalog, tmp_path):
    class Name(str, enum.Enum):
        BASE = "base"

        def __format__(self, spec):
            return "../outside"

    catalog.put(Name.BASE, OLD)
    assert held(catalog) is OLD and catalog.get(Name.BASE).name == "base"
    assert files(tmp_path / "images") == ONE


def test_the_file_of_another_is_never_replaced_or_removed(catalog, tmp_path):
    there = tmp_path / "images"
    (there / "image-base").mkdir(parents=True)
    others = [
        *("base", "base.json", "base.db", "image.db", "image-base/image.db", "image-base.db"),
        *("image-base.tmp", "image-base.0123.tmp", "image-base.0123456789ABCDEFG.tmp"),
        *("image-base2.json", "image-other.0123456789abcdef.tmp", "fork0001.tmp"),
    ]
    for name in others:
        (there / name).write_text(name)
    for _ in range(2):
        catalog.put("base", OLD)
        catalog.put("base", NEW, replace=True)
        catalog.remove("base")
    # One in the directory of an image is no more the catalog's.
    catalog.put("base", OLD)
    notes = Path(catalog.get("base").path).with_name("notes.txt")
    notes.write_text("notes.txt")
    with pytest.raises(OSError):
        catalog.remove("base")
    assert catalog.names() == ["base2"]
    assert [one.name for one in notes.parent.iterdir()] == ["notes.txt"]
    for name in others:
        assert (there / name).read_text() == name


def link(path, target):
    """A link to a directory: on Windows a junction, which anyone may make."""
    if NT:
        _winapi.CreateJunction(str(target), str(path))
    else:
        path.symlink_to(target)


@pytest.mark.parametrize("what", ["link", "file"])
def test_what_no_put_made_at_the_place_of_an_image_is_left(what, catalog, tmp_path):
    outside = tmp_path / "outside"
    outside.mkdir()
    for name in ("image.db", "fork0001.tmp"):
        (outside / name).write_text(name)
    for replace in (True, False):
        catalog.put("base", OLD, replace=True)
        place = Path(catalog.get("base").path).parent
        shutil.rmtree(place)
        if what == "link":
            link(place, outside)
        else:
            place.write_text("another's")
        # Nor does what a put did leave there say that it is the catalog's.
        draft = place.with_name(place.name + ".tmp")
        draft.touch()
        if replace:
            catalog.put("base", NEW, replace=True)
            assert held(catalog) is NEW
        else:
            catalog.remove("base")
            with pytest.raises(FileNotFoundError):
                catalog.remove("base")
        assert os.path.lexists(place) and not draft.exists()
        assert what == "link" or place.read_text() == "another's"
        for name in ("image.db", "fork0001.tmp"):
            assert (outside / name).read_text() == name


def test_a_file_in_the_place_of_the_directory_is_not_a_name_that_is_taken(catalog, tmp_path):
    (tmp_path / "images").write_text("another's")
    with pytest.raises(NotADirectoryError, match="images"):
        catalog.put("base", OLD)
    assert (tmp_path / "images").read_text() == "another's"


def test_a_file_that_cannot_be_removed_keeps_no_other(catalog, tmp_path, monkeypatch):
    left = [tmp_path / "images" / f"image-base.{digit * 16}" for digit in "abc"]
    for one in left:
        one.mkdir(parents=True)
    rmdir, asked = os.rmdir, []

    def first_refused(path):
        asked.append(path)
        if len(asked) == 1:
            no_space()
        rmdir(path)

    monkeypatch.setattr(os, "rmdir", first_refused)
    with pytest.raises(OSError, match="no space"):
        catalog.remove("base")
    assert len(asked) == 3 and [one for one in left if one.exists()] == [Path(asked[0])]


@pytest.mark.parametrize(
    "change",
    [
        lambda manifest: b"",
        lambda manifest: manifest[:-5],
        lambda manifest: b"[" * 4000,
        lambda manifest: b"\xff\xfe",
        lambda manifest: b'{"name": "base"}',
        lambda manifest: manifest.replace(b'"base"', b'"other"'),
        lambda manifest: re.sub(rb'"put": "\w+"', b'"put": "../../outside"', manifest),
        lambda manifest: re.sub(rb'"put": "(\w+)"', rb'"put": "\1/../.."', manifest),
        lambda manifest: re.sub(rb'"size_bytes": (\d+)', rb'"size_bytes": "\1"', manifest),
        lambda manifest: re.sub(rb'"sha256": "\w+"', b'"sha256": "none"', manifest),
        None,  # a directory
    ],
)
def test_what_is_no_manifest_of_the_name_is_told_and_left(change, catalog, tmp_path):
    catalog.put("base", OLD)
    manifest = tmp_path / "images" / "image-base.json"
    if change:
        changed = change(manifest.read_bytes())
        assert changed != manifest.read_bytes()
        manifest.write_bytes(changed)
    else:
        manifest.unlink()
        manifest.mkdir()
    calls = (
        lambda: catalog.get("base"),
        lambda: catalog.put("base", NEW),
        lambda: catalog.put("base", NEW, replace=True),
        lambda: catalog.remove("base"),
    )
    for call in calls:
        with pytest.raises(forklite.InvalidImageError, match="image-base.json is not a manifest"):
            call()
    assert manifest.read_bytes() == changed if change else manifest.is_dir()
    assert files(tmp_path / "images") == ONE
    assert catalog.names() == ["base"]


def test_a_file_that_comes_while_the_image_is_written_is_not_replaced(
    catalog, tmp_path, monkeypatch
):
    manifest = tmp_path / "images" / "image-base.json"
    mkdir = os.mkdir

    def comes(path, *rest):
        mkdir(path, *rest)
        if "image-base" in str(path):
            manifest.write_text("another's")

    monkeypatch.setattr(os, "mkdir", comes)
    for replace in (False, True):
        with pytest.raises(forklite.InvalidImageError):
            catalog.put("base", OLD, replace=replace)
        assert manifest.read_text() == "another's"
        assert files(tmp_path / "images") == ["image-base.json"]
        manifest.unlink()


def test_an_image_that_does_not_agree_with_its_manifest_is_not_given(catalog, tmp_path):
    def lengthen(path):
        with open(path, "ab") as file:
            file.write(b"more")

    for spoil in (os.unlink, lengthen, lambda path: os.truncate(path, 100)):
        for put_right in (
            lambda: catalog.put("base", NEW, replace=True),
            lambda: (catalog.remove("base"), catalog.put("base", NEW)),
        ):
            catalog.put("base", OLD, replace=True)
            spoil(catalog.get("base").path)
            with pytest.raises(forklite.InvalidImageError, match="is not there with the"):
                catalog.get("base")
            # The name is taken all the same, until it is told to go.
            assert catalog.names() == ["base"]
            with pytest.raises(FileExistsError):
                catalog.put("base", NEW)
            put_right()
            assert held(catalog) is NEW and files(tmp_path / "images") == ONE


def test_a_change_that_keeps_the_size_is_seen_by_the_digest_and_not_by_get(catalog):
    catalog.put("base", OLD)
    image = catalog.get("base")
    with open(image.path, "r+b") as file:
        file.seek(5000)
        file.write(b"damage")
    assert catalog.get("base") == image
    assert hashlib.sha256(Path(image.path).read_bytes()).hexdigest() != image.sha256


@pytest.mark.parametrize("how", ["replace", "remove"])
def test_a_reader_with_the_file_open_reads_what_it_opened(how, catalog, tmp_path):
    catalog.put("base", OLD)
    path = catalog.get("base").path
    with open(path, "rb") as file:
        assert file.read(100) == OLD.to_bytes()[:100]
        if how == "replace":
            catalog.put("base", NEW, replace=True)
        elif NT:
            with pytest.raises(PermissionError):
                catalog.remove("base")
        else:
            catalog.remove("base")
        # The name has moved on, whatever holds the old file.
        assert held(catalog) is (NEW if how == "replace" else None)
        assert os.path.exists(path) == NT
        assert file.read() == OLD.to_bytes()[100:]
    # What Windows kept goes with the next call for the name.
    if how == "replace":
        catalog.put("base", OTHER, replace=True)
    elif NT:
        catalog.remove("base")
    assert not os.path.exists(path)
    assert files(tmp_path / "images") == (ONE if how == "replace" else [])


# The calls that write, on a catalog where `base` is OLD or nothing, and a put
# that fails when it has written a part of its image.
CALLS = {
    "put": lambda catalog, snapshot: catalog.put("base", snapshot),
    "replace": lambda catalog, snapshot: catalog.put("base", snapshot, replace=True),
    "remove": lambda catalog, snapshot: catalog.remove("base"),
    "broken": lambda catalog, snapshot: catalog.put("base", Broken(), replace=True),
}
# The name before the call and what it may be at after a call that was cut
# short.
CUT = {
    "put": (None, {None, NEW}),
    "replace": (OLD, {OLD, NEW}),
    "remove": (OLD, {OLD, None}),
    "broken": (OLD, {OLD}),
}
# What the name is at when nothing cut it short.
WHOLE = {"put": NEW, "replace": NEW, "remove": None, "broken": OLD}


def fresh(directory, before):
    """A catalog with `base` at `before`."""
    shutil.rmtree(directory, ignore_errors=True)
    template = directory.with_name("template")
    if before and not template.exists():
        Catalog(template).put("base", before)
    if before:
        shutil.copytree(template, directory)
    return Catalog(directory)


def interrupted_at(number, call):
    """Calls `call` and interrupts it before the line of the catalog with the
    number, in the order they run. The interrupt, or `None` if there are not as
    many."""
    left = itertools.count(number, -1)
    reached = []

    def trace(frame, event, arg):
        if frame.f_code.co_filename != MODULE:
            return None
        if event == "line" and next(left) == 0:
            reached.append(KeyboardInterrupt())
            raise reached[0]
        return trace

    def traced():
        sys.settrace(trace)
        try:
            call()
        except KeyboardInterrupt:
            assert reached
        finally:
            sys.settrace(None)

    # On a thread of its own: one that is interrupted in this way can keep an
    # exception that was put away as the one it handles.
    on_threads(traced)
    return reached[0] if reached else None


def on_threads(*calls):
    """Runs the calls at once. Fails, and does not hang, if one does not end
    or raises."""
    errors = []
    start = threading.Barrier(len(calls))

    def run(call):
        try:
            start.wait(60)
            call()
        except BaseException as error:
            errors.append(error)

    threads = [threading.Thread(target=run, args=(call,), daemon=True) for call in calls]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(120)
    assert not any(thread.is_alive() for thread in threads), "a call did not end"
    if errors:
        raise errors[0]


def put_right(catalog, directory, cut, seen):
    """What the four calls find and do after a call that was cut short. The
    calls that write do it once for each kind of directory it leaves, as there
    is nothing else for them to find."""
    found = held(catalog)
    assert found in CUT[cut][1]
    kind = (found, *files(directory))
    if kind in seen:
        return
    seen.add(kind)
    kept = directory.with_name("kept")
    if directory.exists():
        shutil.copytree(directory, kept)
    try:
        # The same call again, or that on what is there now.
        catalog.put("base", OTHER, replace=found is not None)
        assert held(catalog) is OTHER and files(directory) == ONE
        # Or a remove, which has something to do if anything is there.
        again = Catalog(kept)
        if files(kept):
            again.remove("base")
        assert files(kept) == []
    finally:
        shutil.rmtree(kept, ignore_errors=True)


@pytest.mark.parametrize("name", CALLS)
def test_an_interrupt_at_any_step_leaves_a_whole_image_or_the_old_one(name, tmp_path, impatient):
    directory, seen = tmp_path / "images", set()
    for number in itertools.count():
        catalog = fresh(directory, CUT[name][0])
        interrupt = interrupted_at(number, lambda: result(CALLS[name], catalog, NEW))
        if not interrupt:
            break
        # Nobody waits for its turn while the exception is kept, with every
        # file its traceback has.
        assert not forklite.catalog._is_locked(directory / "catalog.lock"), number
        interrupt.with_traceback(None)
        put_right(catalog, directory, name, seen)
    assert number > 30
    assert held(catalog) is WHOLE[name] and files(directory) == (ONE if WHOLE[name] else [])


KILLED = """
import os, sys
import forklite
from forklite.catalog import Catalog

directory, call, number, source = sys.argv[1:]
catalog, left = Catalog(directory), int(number)
new = forklite.load(source).head
armed = False

def hook(event, args):
    # Each is told before the system is asked.
    global left
    if armed and event.startswith(("open", "os.", "msvcrt.locking", "fcntl.flock")):
        if left == 0:
            os._exit(9)
        left -= 1

sys.addaudithook(hook)
armed = True
if call == "remove":
    catalog.remove("base")
else:
    catalog.put("base", new, replace=call == "replace")
armed = False
"""


def child(program, *arguments):
    return subprocess.run(
        [sys.executable, "-c", program, *map(str, arguments)],
        capture_output=True,
        text=True,
        timeout=120,
    )


@pytest.mark.parametrize("name", ["put", "replace", "remove"])
def test_a_process_killed_at_any_step_leaves_a_whole_image_or_the_old_one(name, tmp_path):
    directory, source = tmp_path / "images", tmp_path / "new.db"
    NEW.save(source)
    seen = set()
    for number in itertools.count():
        catalog = fresh(directory, CUT[name][0])
        done = child(KILLED, directory, name, number, source)
        assert done.returncode in (0, 9), done.stdout + done.stderr
        if done.returncode == 0:
            break
        put_right(catalog, directory, name, seen)
    # It was killed at several places, and some of them left something.
    assert number > 5 and len({kind[1:] for kind in seen}) >= 3
    assert held(catalog) is WHOLE[name]


KILLED_IN_SAVE = """
import os, sys, threading
import forklite
from forklite.catalog import Catalog

directory = sys.argv[1]
large = forklite.Database().head.executescript(
    "CREATE TABLE t(v); INSERT INTO t VALUES (zeroblob(30000000));"
)

def put():
    while True:
        Catalog(directory).put("base", large, replace=True)

threading.Thread(target=put, daemon=True).start()
while True:
    for at, _, names in os.walk(directory):
        if any(name.startswith("fork") for name in names):
            os._exit(9)
"""


def test_what_a_save_that_was_killed_leaves_is_cleared_away(tmp_path):
    # The process ends itself when it sees the file `save` writes to. That
    # can have its last name by then, so it may take more than one.
    directory = tmp_path / "images"
    for _ in range(50):
        shutil.rmtree(directory, ignore_errors=True)
        done = child(KILLED_IN_SAVE, directory)
        assert done.returncode == 9, done.stdout + done.stderr
        if any(re.search(r"/fork\d+\.tmp$", one) for one in files(directory)):
            break
    else:
        pytest.fail("no process was seen to end within a save")
    Catalog(directory).put("base", NEW, replace=True)
    assert held(Catalog(directory)) is NEW and files(directory) == ONE


def at_call(number, act, call):
    """Calls `call`, and `act` before the call to the system with the number,
    of those the catalog makes. Whether there was one."""
    left = itertools.count(number, -1)
    reached = False

    def before(original):
        def asked(*args, **kwargs):
            nonlocal reached
            if not reached and next(left) == 0:
                reached = True
                act()
            return original(*args, **kwargs)

        return asked

    with pytest.MonkeyPatch.context() as patch:
        for name in ("mkdir", "link", "replace", "unlink", "rmdir", "listdir", "fsync"):
            patch.setattr(os, name, before(getattr(os, name)))
        patch.setattr(os.path, "getsize", before(os.path.getsize))
        patch.setattr(forklite.catalog, "open", before(open), raising=False)
        patch.setattr(json, "dump", before(json.dump))
        call()
    return reached


@pytest.mark.parametrize("name", CALLS)
def test_an_error_of_the_system_means_that_the_name_is_as_it_was(name, tmp_path):
    directory = tmp_path / "images"
    refused, seen = 0, set()
    for number in itertools.count():
        catalog, said = fresh(directory, CUT[name][0]), []
        if not at_call(number, no_space, lambda: said.append(result(CALLS[name], catalog, NEW))):
            break
        if said == ["no space"]:
            refused += 1
            if name != "remove":
                assert held(catalog) is CUT[name][0], number
        else:
            # And if it says nothing it is done, whatever a put could not
            # clear away.
            assert said == ["done"] and held(catalog) is WHOLE[name], number
            assert name != "remove" or files(directory) == [], number
        put_right(catalog, directory, name, seen)
    assert refused >= 3


def result(call, *args):
    try:
        call(*args)
        return "done"
    except FileExistsError:
        return "taken"
    except FileNotFoundError:
        return "absent"
    except TimeoutError:
        return "no turn"
    except OSError as error:
        if error.errno != errno.ENOSPC:
            raise
        return "no space"


def one_after_the_other(before, calls):
    """What the calls say and leave when one follows the other."""
    now, said = before, {}
    for who, name, snapshot in calls:
        if name == "remove":
            said[who], now = ("done" if now else "absent"), None
        elif name == "put" and now:
            said[who] = "taken"
        elif name == "broken":
            said[who] = "no space"
        else:
            said[who], now = "done", snapshot
    return said["outer"], said.get("inner"), now


@pytest.mark.parametrize("before", [None, OLD], ids=["absent", "there"])
@pytest.mark.parametrize("inner", CALLS)
@pytest.mark.parametrize("outer", CALLS)
def test_a_call_within_another_is_as_one_after_the_other(outer, inner, before, tmp_path, impatient):
    # The inner one is made before each call to the system of the outer one,
    # as another process can. It runs whole while the image is written, and
    # when the outer one has failed and is to clear up, and has no turn while
    # the outer one has it.
    directory = tmp_path / "images"
    mine, its = ("outer", outer, NEW), ("inner", inner, OTHER)
    allowed = {one_after_the_other(before, order) for order in ((mine, its), (its, mine))}
    alone = one_after_the_other(before, (mine,))
    allowed.add((alone[0], "no turn", alone[2]))
    if (outer, inner) == ("broken", "remove"):
        # It removes what the other left, which is enough to be done.
        allowed.add(("no space", "done", None))
    seen = set()

    def at_every_call():
        for number in itertools.count():
            catalog = fresh(directory, before)
            said = []

            def act():
                said.append(result(CALLS[inner], Catalog(directory), OTHER))

            def call():
                said.append(result(CALLS[outer], catalog, NEW))

            if not at_call(number, act, call):
                break
            its_result, my_result = said
            found = held(catalog)
            assert (my_result, its_result, found) in allowed, number
            assert files(directory) == (ONE if found else []), number
            seen.add((my_result, its_result, found))

    on_threads(at_every_call)
    if (outer, before) != ("remove", None):  # which is over once it has looked
        assert "no turn" in {its_result for _, its_result, _ in seen} and len(seen) > 1


def test_a_put_that_clears_up_takes_nothing_from_under_a_remove(tmp_path, impatient):
    # The put has failed and has let go of its draft. It goes on before each
    # call to the system of the remove, which has its turn or is to have it.
    directory = tmp_path / "images"
    lexists = os.path.lexists

    def one(number):
        catalog = fresh(directory, OLD)
        stopped, goes_on, said = threading.Event(), threading.Event(), []

        def wait(path):
            stopped.set()
            assert goes_on.wait(60)
            return lexists(path)

        def put():
            said.append(result(CALLS["broken"], Catalog(directory), None))

        def act():
            goes_on.set()
            thread.join(60)
            assert said == ["no space"]

        thread = threading.Thread(target=put, daemon=True)
        with pytest.MonkeyPatch.context() as patch:
            patch.setattr(os.path, "lexists", wait)
            thread.start()
            assert stopped.wait(60)
        reached = at_call(number, act, lambda: catalog.remove("base"))
        assert held(catalog) is None
        if not reached:
            act()
        assert files(directory) == [], number
        return reached

    assert next(number for number in itertools.count() if not one(number)) > 8


def test_a_call_that_has_no_turn_says_so_and_changes_nothing(catalog, tmp_path, impatient):
    catalog.put("base", OLD)
    calls = [lambda: call(catalog, NEW) for call in CALLS.values()]
    calls += [catalog.names, lambda: catalog.get("base")]

    def told():
        for call in calls:
            with pytest.raises(TimeoutError, match="catalog.lock"):
                call()

    catalog._in_turn("rb", on_threads, told)
    assert held(catalog) is OLD and files(tmp_path / "images") == ONE


def test_of_many_threads_that_put_one_name_one_does(catalog, tmp_path):
    for turn in range(20):
        said = []
        on_threads(*[lambda: said.append(result(catalog.put, f"turn-{turn}", OLD))] * 8)
        assert sorted(said) == ["done"] + ["taken"] * 7
        assert held(catalog, f"turn-{turn}") is OLD
    assert len(files(tmp_path / "images")) == 20 * 3


# What each of several processes does to one catalog.
CROWD = """
import hashlib, sys
import forklite
from forklite.catalog import Catalog

directory, me, sources = sys.argv[1], int(sys.argv[2]), sys.argv[3:]
catalog = Catalog(directory)
snapshots = [forklite.load(source).head for source in sources]
known = {hashlib.sha256(s.to_bytes()).hexdigest() for s in snapshots}
looked = 0
for turn in range(20):
    snapshot = snapshots[(me + turn) % len(snapshots)]
    catalog.put(f"own-{me}-{turn}", snapshot)
    catalog.put("shared", snapshot, replace=True)
    # A name that is only ever replaced is there whenever it is asked for.
    catalog.put("steady", snapshot, replace=True)
    for _ in range(20):
        assert catalog.get("steady").sha256 in known
    if turn % 5 == me % 5:
        try:
            catalog.remove("shared")
        except FileNotFoundError:
            pass
        except PermissionError:
            assert sys.platform == "win32"  # another reads the file
    try:
        image = catalog.get("shared")
        assert image.sha256 in known
        with open(image.path, "rb") as file:
            data = file.read()
    except FileNotFoundError:
        continue
    except PermissionError:
        assert sys.platform == "win32"  # it is being removed
        continue
    assert hashlib.sha256(data).hexdigest() == image.sha256
    looked += 1
print(looked)
"""


def test_processes_that_write_and_read_at_once(catalog, tmp_path):
    directory = tmp_path / "images"
    sources = [tmp_path / f"{at}.db" for at in range(3)]
    for source, snapshot in zip(sources, (OLD, NEW, OTHER)):
        snapshot.save(source)
    done = [None] * 4

    def run(me):
        done[me] = child(CROWD, directory, me, *sources)

    on_threads(*[lambda me=me: run(me) for me in range(4)])
    for one in done:
        assert one.returncode == 0, one.stdout + one.stderr
    assert sum(int(one.stdout) for one in done) > 0
    # No put was lost to another, and one more call leaves nothing over.
    own = [f"own-{me}-{turn}" for me in range(4) for turn in range(20)]
    assert set(catalog.names()) - {"shared"} == {"steady", *own}
    for name in own:
        assert held(catalog, name) is not None
    catalog.put("shared", NEW, replace=True)
    catalog.put("steady", NEW, replace=True)
    for name in ["steady", *own]:
        catalog.remove(name)
    assert files(directory) == [one.replace("base", "shared") for one in ONE]
