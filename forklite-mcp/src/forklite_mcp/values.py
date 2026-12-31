"""The values of SQLite in JSON, and back.

JSON has no form for a blob or for an infinite number, and many of its
readers round a whole number past 2^53. Each of these goes as an object with
one key that says what it is, so that the text "5" and the number 5 stay
apart and nothing is changed without a word.
"""

import math
import re

from .errors import Refused

# The whole numbers that a reader with 64-bit floats has exactly.
EXACT = 2**53
# How many bytes of a blob are shown.
BLOB_SHOWN = 32


def to_json(value):
    """A value of a row, as JSON can carry it."""
    if value is ...:
        return {"cut": "too long for this answer; ask for a part of it with substr()"}
    if isinstance(value, bytes):
        return {"blob": value[:BLOB_SHOWN].hex(), "bytes": len(value)}
    if isinstance(value, int) and not -EXACT <= value <= EXACT:
        return {"integer": str(value)}
    if isinstance(value, float) and not math.isfinite(value):
        return {"real": "Infinity" if value > 0 else "-Infinity"}
    return value


def row_to_json(row):
    return [to_json(value) for value in row]


def from_json(value):
    """A parameter of a statement. The forms that `to_json` gives are taken
    back, but for a blob that was shown in part."""
    if isinstance(value, int):
        return _stored(value)
    if not isinstance(value, (dict, list)):
        return value
    if isinstance(value, dict):
        try:
            if value.keys() == {"integer"}:
                if re.fullmatch("-?[0-9]{1,40}", value["integer"]):
                    return _stored(int(value["integer"]))
            elif value.keys() == {"real"} and value["real"] in ("Infinity", "-Infinity"):
                return float(value["real"])
            elif value.keys() in ({"blob"}, {"blob", "bytes"}):
                blob = bytes.fromhex(value["blob"])
                if value.get("bytes", len(blob)) != len(blob):
                    raise Refused(
                        "this blob is only the first bytes of a longer one; copy the value inside "
                        "SQL instead, with INSERT ... SELECT or a subquery"
                    )
                return blob
        except (TypeError, ValueError):
            pass
    raise Refused(
        "a parameter is null, true, false, a number, a text, or one of "
        '{"integer": "9007199254740993"}, {"real": "Infinity"}, {"blob": "00ff"}'
    )


def _stored(number):
    """A whole number that SQLite can hold. Past that Python refuses it too,
    in words that differ from one system to the next."""
    if not -(2**63) <= number < 2**63:
        raise Refused(
            "this whole number is too large: SQLite keeps 64 bits, up to 9223372036854775807; "
            "give it as a text or as a number with a decimal point"
        )
    return number


def parameters(given):
    """The parameters of a statement: a list for `?`, an object for `:name`."""
    if given is None:
        return None
    if isinstance(given, dict):
        return {name: from_json(value) for name, value in given.items()}
    return [from_json(value) for value in given]
