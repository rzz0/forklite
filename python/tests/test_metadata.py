"""What the installed package says of itself: its licences and where it is from.

Read from what was installed and not from `pyproject.toml`: maturin builds a
wheel without a word when a file that `license-files` names is not there.
"""

import json
import os
import re
import subprocess
import tomllib
from importlib import metadata
from pathlib import Path

import pytest

PROJECT = Path(__file__).resolve().parent.parent


def cargo(*arguments):
    try:
        done = subprocess.run(
            ["cargo", *arguments], cwd=PROJECT, capture_output=True, encoding="utf-8", timeout=60
        )
        if done.returncode == 0:
            return done.stdout
        said = done.stderr
    except (FileNotFoundError, subprocess.TimeoutExpired) as error:
        said = str(error)
    # `cargo xtask python` has just built the wheel with it.
    if "FORKLITE_TESTS_THE_WHEEL" in os.environ:
        pytest.fail(f"cargo, which built the wheel, failed: {said}")
    pytest.skip(f"cargo does not say which crates are linked: {said}")


@pytest.fixture(scope="module")
def linked():
    """The crates of others that are linked into the extension on this
    platform, from the lock file: what only builds it is left out."""
    (host,) = re.findall(r"^host: (.+)$", cargo("-vV"), re.MULTILINE)
    options = ["--format-version=1", "--locked", "--offline", f"--filter-platform={host}"]
    return linked_in(json.loads(cargo("metadata", *options)))


def linked_in(tree):
    """The same of what `cargo metadata` says. A list, since two versions of
    one crate can be linked, each with a text of its own."""
    packages = {package["id"]: package for package in tree["packages"]}
    nodes = {node["id"]: node for node in tree["resolve"]["nodes"]}
    found, left = {}, [tree["resolve"]["root"]]
    while left:
        package = packages[left.pop()]
        macro = any("proc-macro" in target["kind"] for target in package["targets"])
        if macro or package["id"] in found:
            continue
        found[package["id"]] = package
        for dep in nodes[package["id"]]["deps"]:
            if any(kind["kind"] is None for kind in dep["dep_kinds"]):
                left.append(dep["pkg"])
    return [package for package in found.values() if package["source"]]


def has_what_it_asks(licence, directory, texts):
    """Whether `texts` are enough for a crate under `licence` whose files are
    in `directory`, when it is passed on as a binary."""
    files = [
        path
        for path in directory.iterdir()
        if re.match("LICEN[CS]E|COPYING|NOTICE", path.name, re.IGNORECASE)
    ]
    # Only a plain choice, with no AND, WITH or parenthesis, lets one licence
    # be enough. Zlib asks for nothing with a binary, and Apache-2.0 for its
    # text, which is here, and for the NOTICE of the crate, if there is one.
    if re.fullmatch(r"[\w.+-]+(( OR |/)[\w.+-]+)*", licence):
        choices = re.split(" OR |/", licence)
        notice = any(path.name.upper().startswith("NOTICE") for path in files)
        if "Zlib" in choices or ("Apache-2.0" in choices and not notice):
            return True
    # For any other, every file it has, word for word.
    return bool(files) and all(
        path.is_file() and path.read_text("utf-8") in texts for path in files
    )


def test_the_licence_texts_are_installed_and_are_those_of_the_repository():
    installed = metadata.distribution("forklite")
    assert installed.metadata["License-Expression"] == "MIT OR Apache-2.0"
    # The wheel can hold only files of `python/`, so the two there are copies.
    originals = {path.name: path.read_text("utf-8") for path in PROJECT.parent.glob("LICENSE-*")}
    assert sorted(originals) == ["LICENSE-APACHE", "LICENSE-MIT"]
    named = installed.metadata.get_all("License-File", [])
    assert sorted(named) == [*sorted(originals), "LICENSE-rusqlite"]
    for name, text in originals.items():
        assert installed.read_text(f"licenses/{name}") == text, name


def test_the_notice_of_rusqlite_is_that_of_the_crate_that_is_locked(linked):
    (rusqlite,) = [package for package in linked if package["name"] == "rusqlite"]
    theirs = Path(rusqlite["manifest_path"]).with_name("LICENSE").read_text("utf-8")
    assert metadata.distribution("forklite").read_text("licenses/LICENSE-rusqlite") == theirs


def test_no_crate_that_is_linked_asks_for_a_text_the_package_does_not_have(linked):
    """Of the crates in the lock file. Rust's own library is linked in too, and
    is in no lock file: this does not see it."""
    installed = metadata.distribution("forklite")
    names = installed.metadata.get_all("License-File", [])
    texts = [installed.read_text(f"licenses/{name}") for name in names]
    missing = [
        (package["id"], package["license"])
        for package in linked
        if not has_what_it_asks(
            package["license"] or "", Path(package["manifest_path"]).parent, texts
        )
    ]
    assert missing == []


def test_two_versions_of_a_crate_are_two_crates():
    def package(name, version, source="registry", kind="lib"):
        targets = [{"kind": [kind]}]
        return {"id": name + version, "name": name, "source": source, "targets": targets}

    def needs(*ids, kind=None):
        return [{"pkg": other, "dep_kinds": [{"kind": kind}]} for other in ids]

    tree = {
        "packages": [
            package("ours", "1", source=None),
            package("twice", "1"),
            package("twice", "2"),
            package("builds", "1"),
            package("macro", "1", kind="proc-macro"),
        ],
        "resolve": {
            "root": "ours1",
            "nodes": [
                {"id": "ours1", "deps": needs("twice1", "macro1") + needs("builds1", kind="build")},
                {"id": "twice1", "deps": needs("twice2")},
                {"id": "twice2", "deps": []},
            ],
        },
    }
    assert [package["id"] for package in linked_in(tree)] == ["twice1", "twice2"]


@pytest.mark.parametrize(
    "licence, files, enough",
    [
        ("MIT OR Apache-2.0", {"LICENSE-APACHE": "apache", "LICENSE-MIT": "other"}, True),
        ("MIT/Apache-2.0", {}, True),
        ("Apache-2.0", {"LICENSE": "apache"}, True),
        ("Zlib", {"LICENSE": "other"}, True),
        ("MIT", {"LICENSE": "mit"}, True),
        ("MIT AND Apache-2.0", {"LICENSE-APACHE": "apache", "LICENSE-MIT": "mit"}, True),
        # One text is here and another is not.
        ("MIT AND Apache-2.0", {"LICENSE-APACHE": "apache", "LICENSE-MIT": "other"}, False),
        ("MIT", {"LICENSE": "mit", "copying": "other"}, False),
        (
            "(MIT OR Apache-2.0) AND Unicode-3.0",
            {"LICENSE-APACHE": "apache", "license-unicode": "other"},
            False,
        ),
        (
            "(MIT OR Apache-2.0 OR Zlib) AND Unicode-3.0",
            {"LICENSE-APACHE": "apache", "LICENSE-UNICODE": "other"},
            False,
        ),
        ("Apache-2.0 WITH LLVM-exception", {"LICENSE": "other"}, False),
        ("Apache-2.0", {"LICENSE": "apache", "NOTICE": "other"}, False),
        ("MIT OR Apache-2.0", {"LICENSE-APACHE": "apache", "Notice.txt": "other"}, False),
        # No text to compare, and no licence named.
        ("MIT", {}, False),
        ("", {"LICENSE": "other"}, False),
    ],
)
def test_what_a_crate_asks_for(licence, files, enough, tmp_path):
    for name, text in files.items():
        (tmp_path / name).write_text(text, "utf-8")
    assert has_what_it_asks(licence, tmp_path, ["apache", "mit"]) is enough


def test_the_addresses_of_the_site_and_the_repository_are_those_of_the_crate():
    crate = tomllib.loads((PROJECT / "Cargo.toml").read_text("utf-8"))["package"]
    urls = metadata.metadata("forklite").get_all("Project-URL", [])
    assert sorted(urls) == [
        f"Homepage, {crate['homepage']}",
        f"Repository, {crate['repository']}",
    ]
