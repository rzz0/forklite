"""The package imports, and the SQLite inside it is the one it was built with."""

import re

import forklite


def test_the_package_says_which_sqlite_it_carries():
    version = forklite.sqlite_version()
    assert re.fullmatch(r"3\.\d+\.\d+(\.\d+)?", version), version
    # The library refuses a SQLite it was not tested on, so the major and
    # minor numbers are known to be at least these.
    major, minor = (int(part) for part in version.split(".")[:2])
    assert (major, minor) >= (3, 44)


def test_the_package_has_the_version_of_its_crate():
    assert re.fullmatch(r"\d+\.\d+\.\d+", forklite.__version__), forklite.__version__
