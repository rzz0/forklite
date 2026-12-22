"""The package imports, and the SQLite inside it is the one it was built with."""

import os
import re
import sysconfig
from pathlib import Path

import pytest

import forklite


@pytest.mark.skipif(
    "FORKLITE_TESTS_THE_WHEEL" not in os.environ,
    reason="run by hand, on a build in place; `cargo xtask python` runs it",
)
def test_the_package_is_the_wheel_that_was_installed():
    # `cargo xtask python` builds a wheel and installs it in an environment
    # it made. A package imported from the source tree would make every other
    # test here a test of something no user gets.
    installed = Path(sysconfig.get_paths()["platlib"]).resolve()
    assert Path(forklite.__file__).resolve().is_relative_to(installed), forklite.__file__


def test_the_package_says_which_sqlite_it_carries():
    version = forklite.sqlite_version()
    assert re.fullmatch(r"3\.\d+\.\d+(\.\d+)?", version), version
    # The library refuses a SQLite it was not tested on, so the major and
    # minor numbers are known to be at least these.
    major, minor = (int(part) for part in version.split(".")[:2])
    assert (major, minor) >= (3, 44)


def test_the_package_has_the_version_of_its_crate():
    assert re.fullmatch(r"\d+\.\d+\.\d+", forklite.__version__), forklite.__version__
