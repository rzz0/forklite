"""Values crossing between Python and SQLite, against the standard module.

Whatever `sqlite3` of the standard library stores and returns for a Python
value, this package must store and return too: same type, same bits.
"""

import math
import sqlite3
import struct

import pytest
from hypothesis import given, settings
from hypothesis import strategies as st

import forklite

INT64 = st.integers(min_value=-(2**63), max_value=2**63 - 1)
VALUES = st.one_of(
    st.none(),
    st.booleans(),
    INT64,
    st.floats(allow_nan=True, allow_infinity=True),
    st.text(),  # includes NUL and characters outside the BMP; no lone surrogates
    st.binary(),
)

SNAPSHOT = forklite.Database().head
STOCK = sqlite3.connect(":memory:", isolation_level=None)


def exact(value):
    """A value with its type, and with floats as bits so that -0.0 != 0.0."""
    if isinstance(value, float):
        return ("float", struct.pack("<d", value))
    return (type(value).__name__, value)


def exactly(rows):
    return [tuple(map(exact, row)) for row in rows]


@settings(max_examples=400, deadline=None)
@given(VALUES)
def test_a_bound_value_reads_back_as_the_standard_module_reads_it(value):
    sql = "SELECT ?, typeof(?)"
    ours = SNAPSHOT.query(sql, (value, value))
    theirs = STOCK.execute(sql, (value, value)).fetchall()
    assert exactly(ours) == exactly(theirs)
    if isinstance(value, float) and math.isnan(value):
        assert ours == [(None, "null")]  # SQLite has no NaN


@settings(max_examples=100, deadline=None)
@given(st.lists(VALUES, min_size=1, max_size=8))
def test_values_the_standard_module_stored_read_back_as_it_reads_them(values):
    stock = sqlite3.connect(":memory:", isolation_level=None)
    stock.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, v)")
    stock.executemany("INSERT INTO t VALUES (?, ?)", list(enumerate(values)))
    # length() of a number is the length of its text form, which differs
    # between SQLite versions for floats.
    read = (
        "SELECT id, v, typeof(v), CASE WHEN typeof(v) IN ('text', 'blob') THEN length(v) END "
        "FROM t ORDER BY id"
    )
    theirs = stock.execute(read).fetchall()
    ours = forklite.loads(stock.serialize()).head.query(read)
    stock.close()
    assert exactly(ours) == exactly(theirs)


@settings(max_examples=200, deadline=None)
@given(st.lists(VALUES, min_size=1, max_size=8))
def test_values_this_package_stored_read_back_as_the_standard_module_stores_them(values):
    rows = list(enumerate(values))
    table = "CREATE TABLE t(id INTEGER PRIMARY KEY, v)"
    insert = "INSERT INTO t VALUES (?, ?)"
    read = (
        "SELECT id, v, typeof(v), CASE WHEN typeof(v) IN ('text', 'blob') THEN length(v) END "
        "FROM t ORDER BY id"
    )
    stock = sqlite3.connect(":memory:", isolation_level=None)
    stock.execute(table)
    stock.executemany(insert, rows)
    theirs = stock.execute(read).fetchall()
    stock.close()

    child = SNAPSHOT.execute(table).executemany(insert, rows)
    assert exactly(child.query(read)) == exactly(theirs)
    # And what was written is what a stock SQLite reads from the image.
    stock = sqlite3.connect(":memory:")
    stock.deserialize(child.to_bytes())
    assert exactly(stock.execute(read).fetchall()) == exactly(theirs)
    stock.close()
    # The parent is untouched.
    assert SNAPSHOT.query("SELECT count(*) FROM sqlite_schema") == [(0,)]


@settings(max_examples=100, deadline=None)
@given(st.dictionaries(st.sampled_from(["a", "b", "c"]), VALUES, min_size=3, max_size=3))
def test_named_parameters_bind_as_in_the_standard_module(named):
    sql = "SELECT :a, @b, $c, :a"
    ours = SNAPSHOT.query(sql, named)
    theirs = STOCK.execute(sql, named).fetchall()
    assert exactly(ours) == exactly(theirs)


@pytest.mark.parametrize("value", [2**63, -(2**63) - 1, 2**200])
def test_an_integer_past_64_bits_is_refused_by_both(value):
    with pytest.raises(OverflowError):
        STOCK.execute("SELECT ?", (value,))
    with pytest.raises(OverflowError):
        SNAPSHOT.query("SELECT ?", (value,))


def test_a_lone_surrogate_is_refused_by_both():
    with pytest.raises(UnicodeEncodeError):
        STOCK.execute("SELECT ?", ("\ud800",))
    with pytest.raises(UnicodeEncodeError):
        SNAPSHOT.query("SELECT ?", ("\ud800",))


def test_bytearray_and_memoryview_bind_as_blobs():
    for value in (bytearray(b"\x00ab"), memoryview(b"\x00ab")):
        assert SNAPSHOT.query("SELECT ?, typeof(?)", (value, value)) == [(b"\x00ab", "blob")]


def test_values_of_other_types_are_refused():
    for value in (object(), [1], {"a": 1}, 1 + 2j):
        with pytest.raises(TypeError):
            SNAPSHOT.query("SELECT ?", (value,))


def test_text_that_is_not_utf8_is_an_error_and_not_a_guess():
    with pytest.raises(ValueError, match="not valid UTF-8"):
        SNAPSHOT.query("SELECT CAST(x'ff' AS TEXT) AS broken")
    assert SNAPSHOT.query("SELECT CAST(CAST(x'ff' AS TEXT) AS BLOB)") == [(b"\xff",)]
