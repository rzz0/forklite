"""Values of SQLite in JSON, and back."""

import json
import math

import pytest

from forklite_mcp import values
from forklite_mcp.errors import Refused

EVERY = [
    (None, None),
    ("5", "5"),
    (5, 5),
    (1.5, 1.5),
    (2**53, 2**53),
    (2**53 + 1, {"integer": "9007199254740993"}),
    (-(2**63), {"integer": "-9223372036854775808"}),
    (2**63 - 1, {"integer": "9223372036854775807"}),
    (math.inf, {"real": "Infinity"}),
    (-math.inf, {"real": "-Infinity"}),
    (b"\x00\xff", {"blob": "00ff", "bytes": 2}),
    (b"", {"blob": "", "bytes": 0}),
]


@pytest.mark.parametrize(("value", "written"), EVERY)
def test_a_value_goes_as_json_and_comes_back_the_same(value, written):
    assert values.to_json(value) == written
    back = values.from_json(json.loads(json.dumps(written, allow_nan=False)))
    assert back == value
    assert type(back) is type(value)


def test_a_long_blob_is_shown_in_part_and_not_taken_back_as_whole():
    written = values.to_json(b"x" * 1000)
    assert written == {"blob": "78" * 32, "bytes": 1000}
    with pytest.raises(Refused, match="only the first bytes"):
        values.from_json(written)


def test_a_value_that_was_cut_says_so():
    assert "too long" in values.to_json(...)["cut"]


@pytest.mark.parametrize(
    "given",
    [
        [1],
        {},
        {"integer": "x"},
        {"integer": 1.7},
        {"integer": True},
        {"real": "1"},
        {"blob": "0"},
        {"blob": 3},
        {"cut": "x"},
    ],
)
def test_what_is_no_value_is_refused(given):
    with pytest.raises(Refused, match="a parameter is"):
        values.from_json(given)


@pytest.mark.parametrize("number", [2**63, -(2**63) - 1, 2**70])
def test_a_whole_number_past_64_bits_is_refused_in_the_same_words_everywhere(number):
    with pytest.raises(Refused, match="too large: SQLite keeps 64 bits"):
        values.from_json(number)


def test_a_whole_number_past_64_bits_is_refused_as_an_object_too():
    for number in (2**63, -(2**63) - 1):
        with pytest.raises(Refused, match="too large: SQLite keeps 64 bits"):
            values.from_json({"integer": str(number)})


def test_parameters_are_by_place_or_by_name():
    assert values.parameters(None) is None
    assert values.parameters([1, {"blob": "00"}]) == [1, b"\x00"]
    assert values.parameters({"a": {"integer": "7"}}) == {"a": 7}
