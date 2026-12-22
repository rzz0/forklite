"""Values crossing between Python and SQLite, against the standard module.

Whatever `sqlite3` of the standard library stores and returns for a Python
value, this package must store and return too: same type, same bits.
"""

import math
import sqlite3
import struct
import types
from collections import ChainMap, OrderedDict, UserDict, defaultdict
from collections.abc import Mapping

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


class Frozen(Mapping):
    """A mapping with the three methods `Mapping` asks for and no other."""

    def __init__(self, named):
        self._named = dict(named)

    def __getitem__(self, name):
        return self._named[name]

    def __iter__(self):
        return iter(self._named)

    def __len__(self):
        return len(self._named)


def chained(named):
    """`named` in two layers, the front one hiding a value of the back one."""
    front = dict(list(named.items())[:1])
    return ChainMap(front, {**named, **dict.fromkeys(front, "hidden")})


# The mappings that are not a `dict`. The standard module takes none of them.
MAPPINGS = [types.MappingProxyType, Frozen, chained, UserDict]


def named_by(wrap):
    return getattr(wrap, "__name__", repr(wrap))


@pytest.mark.parametrize("wrap", MAPPINGS, ids=named_by)
@settings(max_examples=50, deadline=None)
@given(named=st.dictionaries(st.sampled_from(["a", "b", "c"]), VALUES, min_size=3, max_size=3))
def test_a_mapping_that_is_no_dict_binds_as_the_dict_binds_in_the_standard_module(wrap, named):
    sql = "SELECT :a, @b, $c, :a"
    ours = SNAPSHOT.query(sql, wrap(named))
    theirs = STOCK.execute(sql, named).fetchall()
    assert exactly(ours) == exactly(theirs)


SELECT = "SELECT :b AS b, :a AS a"
INSERT = "INSERT INTO t VALUES (:a, :b)"
READ = "SELECT a, b FROM t ORDER BY rowid"


def through_every_method(wrap):
    """What each method that takes parameters does with the mappings `wrap`
    makes, on each of the three objects that have it. The keys are in
    another order than the names of the statements, and no value is a key."""
    base = forklite.Database().head.execute("CREATE TABLE t(a, b)")
    one = wrap({"b": 2, "a": 1})
    many = [wrap({"b": 4, "a": 3}), wrap({"a": 5, "b": 6})]
    seen = {
        "Snapshot.query": base.query(SELECT, one),
        "Snapshot.query_dicts": base.query_dicts(SELECT, one),
        "Snapshot.execute": base.execute(INSERT, one).query(READ),
        "Snapshot.executemany": base.executemany(INSERT, many).query(READ),
    }
    with base.begin() as tx:
        seen["Transaction.query"] = tx.query(SELECT, one)
        seen["Transaction.query_dicts"] = tx.query_dicts(SELECT, one)
        seen["Transaction.execute"] = (tx.execute(INSERT, one), tx.query(READ))
        seen["Transaction.executemany"] = (tx.executemany(INSERT, many), tx.query(READ))
    seen["Transaction.snapshot"] = tx.snapshot.query(READ)
    with base.fork() as fork:
        seen["Fork.query"] = fork.query(SELECT, one)
        seen["Fork.query_dicts"] = fork.query_dicts(SELECT, one)
        seen["Fork.execute"] = (fork.execute(INSERT, one), fork.query(READ))
        seen["Fork.executemany"] = (fork.executemany(INSERT, many), fork.query(READ))
        seen["Fork.snapshot"] = fork.snapshot().query(READ)
    assert base.query(READ) == []
    return seen


@pytest.mark.parametrize("wrap", [dict, *MAPPINGS], ids=named_by)
def test_a_mapping_binds_by_name_in_every_method_of_every_object(wrap):
    one, three = [(1, 2)], [(1, 2), (3, 4), (5, 6)]
    assert through_every_method(wrap) == {
        "Snapshot.query": [(2, 1)],
        "Snapshot.query_dicts": [{"b": 2, "a": 1}],
        "Snapshot.execute": one,
        "Snapshot.executemany": three[1:],
        "Transaction.query": [(2, 1)],
        "Transaction.query_dicts": [{"b": 2, "a": 1}],
        "Transaction.execute": (1, one),
        "Transaction.executemany": (2, three),
        "Transaction.snapshot": three,
        "Fork.query": [(2, 1)],
        "Fork.query_dicts": [{"b": 2, "a": 1}],
        "Fork.execute": (1, one),
        "Fork.executemany": (2, three),
        "Fork.snapshot": three,
    }


def every_method(base, tx, fork):
    """Each method that takes parameters, on each object, as `call(sql, params)`."""
    calls = {}
    for name, thing in (("Snapshot", base), ("Transaction", tx), ("Fork", fork)):
        calls[f"{name}.query"] = thing.query
        calls[f"{name}.query_dicts"] = thing.query_dicts
        calls[f"{name}.execute"] = thing.execute
        calls[f"{name}.executemany"] = lambda sql, params, thing=thing: thing.executemany(
            sql, [params]
        )
    return calls


@pytest.mark.parametrize("wrap", [dict, *MAPPINGS], ids=named_by)
def test_a_mapping_that_does_not_fit_the_statement_is_refused_as_a_dict_is(wrap):
    base = forklite.Database().head.execute("CREATE TABLE t(a, b)")
    with base.begin() as tx, base.fork() as fork:
        for name, call in every_method(base, tx, fork).items():
            # A name the statement has and the mapping does not.
            with pytest.raises(ValueError, match="no value was given for parameter :b"):
                call(INSERT, wrap({"a": 1}))
            with pytest.raises(ValueError, match="no value was given for parameter :a"):
                call(INSERT, wrap({}))
            # A parameter without a name is not looked up by its place.
            with pytest.raises(ValueError, match="has no name"):
                call("SELECT ?", wrap({"a": 1}))
            # A key that is not a name, and a value that cannot be bound.
            with pytest.raises(TypeError):
                call("SELECT :a", wrap({"a": 1, 2: 3}))
            with pytest.raises(TypeError, match="cannot bind a value of type object"):
                call("SELECT :a", wrap({"a": object()}))
            # Nothing was written, and the transaction and the fork go on.
            assert tx.query(READ) == fork.query(READ) == [], name
        assert tx.is_open and not fork.closed
    assert base.query(READ) == tx.snapshot.query(READ) == []


@pytest.mark.parametrize("wrap", [dict, *MAPPINGS], ids=named_by)
def test_a_key_the_statement_does_not_name_is_not_an_error(wrap):
    base = forklite.Database().head
    more = {"c": 3, "b": 2, "a": 1}
    with base.begin() as tx, base.fork() as fork:
        for name, call in every_method(base, tx, fork).items():
            result = call(SELECT, wrap(more))
            if name.endswith(".query"):
                assert result == [(2, 1)], name
            if name.endswith(".query_dicts"):
                assert result == [{"b": 2, "a": 1}], name
            # A statement without parameters takes a mapping of any size.
            call("SELECT 1", wrap(more))
            call("SELECT 1", wrap({}))


def test_a_subclass_of_dict_is_read_as_the_dict_it_is():
    class Loud(dict):
        def __getitem__(self, name):
            return "from __getitem__"

        def __iter__(self):
            return iter(["a", "b", "never stored"])

        def __missing__(self, name):
            return "from __missing__"

    sql = "SELECT :a, :b"
    for named in (OrderedDict(b=2, a=1), defaultdict(int, b=2, a=1), Loud(b=2, a=1)):
        assert SNAPSHOT.query(sql, named) == [(1, 2)]
    # What the subclass would answer for a key it does not hold is not asked.
    for named in (defaultdict(int, a=1), Loud(a=1)):
        with pytest.raises(ValueError, match="no value was given for parameter :b"):
            SNAPSHOT.query(sql, named)


def test_an_iterable_of_strings_that_is_no_mapping_binds_by_position():
    sql = "SELECT :a, :b"
    named = {"b": 2, "a": 1}
    in_order = [("b", "a")]
    assert SNAPSHOT.query(sql, ["b", "a"]) == in_order
    assert SNAPSHOT.query(sql, ("b", "a")) == in_order
    assert SNAPSHOT.query(sql, iter("ba")) == in_order
    # The keys of a dict are a set of strings and not a mapping.
    assert SNAPSHOT.query(sql, named.keys()) == in_order
    # A string or bytes alone is refused: it would bind its characters.
    for alone in ("ba", b"ba"):
        with pytest.raises(TypeError, match="not a string"):
            SNAPSHOT.query(sql, alone)


def test_a_nul_in_a_value_is_bound_whole_though_one_in_the_sql_is_refused():
    values = ["a\0b", "\0", "ends with one\0", "\0\0é\0", b"\0", b"a\0b"]
    rows = list(enumerate(values))
    named = [{"id": id + 100, "v": value} for id, value in rows]
    table = "CREATE TABLE t(id INTEGER PRIMARY KEY, v)"
    by_place = "INSERT INTO t VALUES (?, ?)"
    by_name = "INSERT INTO t VALUES (:id, :v)"
    read = "SELECT id, v, typeof(v), length(CAST(v AS BLOB)) FROM t ORDER BY id"
    echo = "SELECT ?, typeof(?)"
    stock = sqlite3.connect(":memory:", isolation_level=None)
    stock.execute(table)
    stock.executemany(by_place, rows)
    stock.executemany(by_name, named)
    theirs = exactly(stock.execute(read).fetchall())
    echoed = [exactly(stock.execute(echo, (value, value)).fetchall()) for value in values]
    stock.close()
    # The standard module keeps every character and every byte.
    assert [row[1] for row in theirs] == [exact(value) for value in values * 2]

    def echoes(thing):
        return [exactly(thing.query(echo, (value, value))) for value in values]

    base = SNAPSHOT.execute(table)
    child = base.executemany(by_place, rows)
    for one in named:
        child = child.execute(by_name, one)
    assert exactly(child.query(read)) == theirs
    assert echoes(child) == echoed
    assert child.query_dicts("SELECT v FROM t WHERE id = :id", {"id": 0}) == [{"v": "a\0b"}]
    with base.begin() as tx:
        assert tx.executemany(by_place, rows) == len(rows)
        assert [tx.execute(by_name, one) for one in named] == [1] * len(named)
        assert exactly(tx.query(read)) == theirs
        assert echoes(tx) == echoed
    assert exactly(tx.snapshot.query(read)) == theirs
    with base.fork() as fork:
        assert fork.executemany(by_name, named) == len(named)
        assert [fork.execute(by_place, row) for row in rows] == [1] * len(rows)
        assert exactly(fork.query(read)) == theirs
        assert echoes(fork) == echoed
    # The same text as part of the SQL is refused.
    with pytest.raises(ValueError, match="NUL character"):
        base.execute("INSERT INTO t VALUES (1, 'a\0b')")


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
