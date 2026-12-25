"""What the installed package says of itself: its licence and where it is from.

Read from what was installed and not from `pyproject.toml`: maturin builds a
wheel without a word when a file that `license-files` names is not there.
"""

import tomllib
from importlib import metadata
from pathlib import Path

PROJECT = Path(__file__).resolve().parent.parent


def test_the_licence_texts_are_installed_and_are_those_of_the_repository():
    installed = metadata.distribution("forklite")
    assert installed.metadata["License-Expression"] == "MIT OR Apache-2.0"
    # The wheel can hold only files of `python/`, so the two there are copies.
    originals = {path.name: path.read_text("utf-8") for path in PROJECT.parent.glob("LICENSE-*")}
    assert sorted(originals) == ["LICENSE-APACHE", "LICENSE-MIT"]
    assert sorted(installed.metadata.get_all("License-File", [])) == sorted(originals)
    for name, text in originals.items():
        assert installed.read_text(f"licenses/{name}") == text, name


def test_the_address_of_the_repository_is_that_of_the_crate():
    crate = tomllib.loads((PROJECT / "Cargo.toml").read_text("utf-8"))["package"]
    urls = metadata.metadata("forklite").get_all("Project-URL", [])
    assert urls == [f"Repository, {crate['repository']}"]
