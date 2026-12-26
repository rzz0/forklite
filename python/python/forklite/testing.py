"""Expectations of a test: which rows changed between two snapshots, and that
no other did.

    from forklite.testing import Changes

    changes = Changes(before, after)
    changes.updated("users", {"id": 1}, was={"name": "Augusta"}, now={"name": "Ada"})
    changes.deleted("users", {"id": 2})
    changes.no_other()

A call that holds returns and accounts for the row it named. One that does not
hold raises `AssertionError`. One that could not be evaluated raises
:class:`NotEvaluatedError`, or the error of the diff as it is, and neither is
an `AssertionError`: that nobody could look is not that something is wrong.
"""

from collections.abc import Mapping
from unicodedata import normalize

from . import Error, Snapshot, SqliteError

__all__ = ["Changes", "NotEvaluatedError"]

# What a message shows at the most: characters of a text or a name, columns of
# a row, rows of one table and kind, and characters of the whole.
_TEXT = 60
_COLUMNS = 8
_ROWS = 10
_MESSAGE = 6_000

_SCHEMA_KINDS = ("table", "index", "view", "trigger")

# Why a diff has no answer for the rows of a table, by the word of
# `TableCoverage.not_compared`. A word that is not here is shown as it is.
_REASONS = {
    "virtual": "it is a virtual table",
    "shadow": "it is a shadow table",
    "unknown": "what it is cannot be told",
    "replaced": "its CREATE statement changed, so a diff gives every row of it as inserted",
    "removed": "only the first snapshot has it, and a diff does not give its rows",
    "no_key": "it has a column for each name of its rowid",
    "refused": "SQLite does not compare it",
}


class NotEvaluatedError(Error):
    """An expectation that could not be evaluated: neither met nor failed."""


def _storage(value):
    """The storage class SQLite has for `value`: what two values have to share
    to be one. A value no column can hold is an error of the caller."""
    if value is None:
        return "null"
    if isinstance(value, bool):
        raise TypeError(f"SQLite has no booleans: write {int(value)} and not {value}")
    if isinstance(value, int):
        if not -(2**63) <= value < 2**63:
            raise ValueError("SQLite stores no integer of more than 64 bits")
        return "integer"
    if isinstance(value, float):
        if value != value:
            raise ValueError("SQLite stores NaN as NULL: write None")
        return "real"
    if isinstance(value, str):
        return "text"
    if isinstance(value, bytes):
        return "blob"
    raise TypeError(
        f"no column holds a value of type {type(value).__name__}; "
        "use None, int, float, str or bytes"
    )


def _is(found, wanted):
    """Whether two values are one, as a diff has it: one type, one content."""
    return _storage(found) == _storage(wanted) and found == wanted


# The types whose equal values have one hash. One made from them can have an
# equality of its own.
_EXACT = (type(None), int, float, str, bytes)


def _content(row, names):
    """The values of a row under `names`. Two are equal where `_is` says so of
    each value."""
    return tuple((_storage(row[name]), row[name]) for name in names)


def _column(name):
    if not isinstance(name, str):
        raise TypeError(f"the name of a column is a str, not a {type(name).__name__}")


def _asked(name, values):
    """The columns and values a caller gave as `name`, looked over."""
    if not isinstance(values, Mapping):
        raise TypeError(f"`{name}` maps columns to values, and is not a {type(values).__name__}")
    values = dict(values)
    for column, value in values.items():
        _column(column)
        _storage(value)
    return values


def _quoted(name):
    return '"' + name.replace('"', '""') + '"'


def _pragma(snapshot, asked, name):
    """The rows a pragma answers for a table or an index. Asked by its
    statement, and not as the table `pragma_..` SQLite has for it: an object
    of the database can have that name, and is then what a query reads."""
    return snapshot.query(f"PRAGMA {asked}({_quoted(name)})")


def _cut(text):
    return text if len(text) <= _TEXT else text[:_TEXT] + "..."


def _plain(text):
    """A name or a sentence as a part of one line, whatever is in it."""
    return text if text.isprintable() else repr(text)[1:-1]


def _differ(found, wanted):
    """What to add to two values, as they are shown, that look the same: they
    were cut, are blobs, or write one character in two ways."""
    same = normalize("NFC", found) == normalize("NFC", wanted)
    return " of another content" if same else ""


def _shown(value):
    if isinstance(value, bytes):
        return f"a blob of {len(value)} bytes"
    if isinstance(value, str) and len(value) > _TEXT:
        return f"{value[:_TEXT]!r}... ({len(value)} characters)"
    return repr(value)


def _named(values):
    """Columns with their values, the first few."""
    first = list(values.items())[:_COLUMNS]
    parts = [f"{_plain(_cut(name))}={_shown(value)}" for name, value in first]
    if len(values) > _COLUMNS:
        parts.append(f"and {len(values) - _COLUMNS} columns more")
    return ", ".join(parts)


def _first(lines, count):
    """`lines`, which are the first of `count`, and how many are not shown."""
    more = count - len(lines)
    return [*lines, f"... and {more} more"] if more else lines


def _message(lines, last=()):
    """The lines as one text of a bounded length, which ends with `last`."""
    text = "\n  ".join(lines)
    if len(text) > _MESSAGE:
        text = text[:_MESSAGE] + "\n  ... and more, which is not shown"
    return "\n".join([text, *last])


def _schema_row(row):
    on = "" if row.name == row.table else f" on {_cut(row.table)!r}"
    return f"{_plain(_cut(row.kind))} {_cut(row.name)!r}{on}"


class Changes:
    """What differs between `before` and `after`, and which of it a test
    accounted for.

    Each of `inserted`, `updated`, `deleted`, `schema_added` and
    `schema_removed` names one change; `no_other` fails if there is another.
    `was` is a value in `before` and `now` one in `after`, in every call. A
    column of an updated row that changed and that the call did not name makes
    `no_other` fail too. One of an inserted row is not checked.

    `accept` names tables whose rows `no_other` leaves out, such as one a diff
    does not compare. With `count_sqlite` the tables SQLite keeps for itself
    are held to what those of the application are.

    A `Changes` is for one thread at a time.
    """

    def __init__(self, before, after, *, accept=(), count_sqlite=False):
        for snapshot in (before, after):
            if not isinstance(snapshot, Snapshot):
                raise TypeError(f"expected two snapshots, not a {type(snapshot).__name__}")
        if isinstance(accept, str):
            raise TypeError("`accept` is a collection of names: write (name,) for one table")
        self._before = before
        self._after = after
        self._count_sqlite = count_sqlite
        self._diff = before.diff(after)
        self._coverage = before.diff_coverage(after)
        self._covered = {table.name: table for table in self._coverage.tables}
        self._differing = {table.name: table for table in self._diff.tables}
        self._accept = frozenset(accept)
        for name in self._accept:
            self._check_table(name)
        # The changes that were named: (table, kind, place in the list of the
        # diff), and (list of the diff, place in it) for a row of the schema.
        self._accounted = set()
        # The columns a call named of a row that was updated, by the same three,
        # and whether it named them in `where` alone.
        self._columns = {}
        # Values of `before` that were read, by the same three, and how a row
        # of a table is found there.
        self._read = {}
        self._found_by = {}
        # Where the rows with the same values are in a list of the diff, by the
        # table, the kind and the columns that calls named rows by.
        self._places = {}

    @property
    def diff(self):
        """The whole difference, as `before.diff(after)` gives it."""
        return self._diff

    def inserted(self, table, where, *, now=None):
        """Expects that one row was inserted into `table`: the one `where`
        names, with the values `now`."""
        self._expect(table, "inserted", where, None, now)

    def updated(self, table, where, *, was=None, now=None, also=()):
        """Expects that one row of `table` was updated: the one `where` names
        as it is in `after`, from the values `was` to the values `now`.

        `also` names columns that may have changed too, to whatever value.
        Any other column that changed is for `no_other` to find.
        """
        self._expect(table, "updated", where, was, now, also)

    def deleted(self, table, where, *, was=None):
        """Expects that one row of `table` was deleted: the one `where` names,
        with the values `was`."""
        self._expect(table, "deleted", where, was, None)

    def schema_added(self, kind, name):
        """Expects that the schema has a `kind` called `name` that it did not
        have, or had with another statement."""
        self._expect_schema("schema_added", kind, name)

    def schema_removed(self, kind, name):
        """Expects that the schema had a `kind` called `name` that it does not
        have, or has with another statement."""
        self._expect_schema("schema_removed", kind, name)

    def no_other(self):
        """Expects that no other row and no other row of the schema differs,
        and no other column of a row that `updated` named.

        Returns the names of the tables SQLite keeps for itself that differ.
        They are left out of the check unless `count_sqlite` was given.
        """
        own = {name for name, table in self._covered.items() if table.table_class == "sqlite"}
        differ = tuple(name for name in self._covered if name in own and self._differs(name))
        left_out = set() if self._count_sqlite else own
        # A shadow table is part of its virtual table, and goes with it.
        shadows = {
            name
            for name, table in self._covered.items()
            if table.table_class == "shadow" and table.virtual_table in self._accept
        }
        accepted = self._accept | shadows | left_out

        unseen = [
            f"{_cut(name)!r}: {self._reason(table.not_compared)}"
            for name, table in self._covered.items()
            if table.not_compared is not None and name not in accepted
        ]
        if unseen:
            raise NotEvaluatedError(
                _message(
                    [
                        "whether another row differs could not be evaluated, for these tables:",
                        *_first(unseen[:_ROWS], len(unseen)),
                    ],
                    ["The rows of a table named in `accept` are left out of the check."],
                )
            )

        total, lines = self._schema_left(shadows | left_out)
        for table in self._diff.tables:
            if table.name in accepted:
                continue
            for kind in ("deleted", "inserted", "updated"):
                left = [
                    at
                    for at in range(len(getattr(table, kind)))
                    if (table.name, kind, at) not in self._accounted
                ]
                if left:
                    total += len(left)
                    lines.append(f"{_cut(table.name)!r}, {len(left)} {kind}:")
                    shown = [f"  {self._row(table, kind, at)}" for at in left[:_ROWS]]
                    lines += _first(shown, len(left))
            other = self._other_columns(table)
            if other:
                total += len(other)
                lines.append(f"{_cut(table.name)!r}, {len(other)} updated in another column too:")
                lines += _first([f"  {row}" for row in other[:_ROWS]], len(other))
        if total:
            last = []
            if differ and not self._count_sqlite:
                names = ", ".join(_plain(_cut(name)) for name in differ)
                last = [f"Not counted, and different too: {names}"]
            raise AssertionError(
                _message([f"changes that were not accounted for: {total}", *lines], last)
            )
        return differ

    # ------------------------------------------------------------------

    def _other_columns(self, table):
        """The rows of `table` that `updated` named and that changed in a
        column it did not name, each as a line with those columns."""
        lines = []
        for (name, kind, at), (named, only_where) in self._columns.items():
            if name != table.name:
                continue
            # Of a row nobody said a value of, every column: one has to differ.
            names = [column for column in table.columns if only_where or column not in named]
            if not names:
                continue
            row = table.updated[at]
            key = _named(dict(zip(table.key, row.key)))
            now = self._now(table, kind, at, names)
            read = self._row_before(table, row.key, names).items()
            differ = [column for column, was in read if not _is(was, now[column])]
            if only_where and not differ:
                raise NotEvaluatedError(
                    f"a diff has the row {key} of {_cut(name)!r} as updated, "
                    "and every column of it reads as it did"
                )
            changed = [
                (_plain(_cut(column)), _shown(was), _shown(now[column]))
                for column, was in read
                if column in differ and column not in named
            ]
            if changed:
                shown = [
                    f"{column} from {was} to {to}{_differ(was, to)}"
                    for column, was, to in changed[:_COLUMNS]
                ]
                lines.append(f"{key}: {', '.join(_first(shown, len(changed)))}")
        return lines

    def _differs(self, name):
        """Whether a table is known to differ, or was not compared."""
        rows = (*self._diff.schema_removed, *self._diff.schema_added)
        return (
            name in self._differing
            or self._covered[name].not_compared is not None
            or any(row.kind == "table" and row.name == name for row in rows)
        )

    def _schema_left(self, without):
        """How many rows of the schema are not accounted for, and the lines
        that name them. The tables `without` are not looked at."""
        total, lines = 0, []
        for which in ("schema_removed", "schema_added"):
            rows = getattr(self._diff, which)
            tables = {row.name for row in rows if row.kind == "table"}
            left = []
            for at, row in enumerate(rows):
                # An index with no statement is one SQLite made for a table,
                # and is there because that table is.
                automatic = row.kind == "index" and row.sql is None
                goes_with = automatic and row.table in tables and not self._count_sqlite
                hidden = row.table in without and (row.kind == "table" or automatic)
                if not (goes_with or hidden or (which, at) in self._accounted):
                    left.append(row)
            if left:
                total += len(left)
                lines.append(f"{which}, {len(left)}:")
                lines += _first([f"  {_schema_row(row)}" for row in left[:_ROWS]], len(left))
        return total, lines

    def _reason(self, word):
        return _REASONS.get(word, f"it was not compared, for the reason {word!r}")

    def _check_table(self, name):
        """Raises `ValueError` for a table that neither snapshot has."""
        if not isinstance(name, str):
            raise TypeError(f"the name of a table is a str, not a {type(name).__name__}")
        there = name in self._covered
        # The coverage of one image lists no table.
        if self._coverage.same_image:
            sql = "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name = ?"
            there = self._after.query(sql, (name,)) != [(0,)]
        if not there:
            raise ValueError(f"neither snapshot has a table called {_cut(name)!r}")

    def _check_columns(self, table, names):
        """Raises `ValueError` for a name that is no column a diff compares.
        `table` is one with no row that differs, of which a diff says no
        columns."""
        try:
            # Each is cid, name, type, notnull, dflt_value, pk, hidden.
            hidden = {row[1]: row[6] for row in _pragma(self._after, "table_xinfo", table)}
        except Error as error:
            # A limit of rows holds this list too.
            error.args = (f"the columns of {_cut(table)!r} could not be read: {error}",)
            raise
        # What a diff calls the rowid: its first name that no column has.
        taken = {each.lower() for each in hidden}
        rowid = next((each for each in ("rowid", "_rowid_", "oid") if each not in taken), None)
        for name in names:
            if hidden.get(name) == 0:
                continue
            if name == rowid:
                # Unless the table has none.
                of = _quoted(table)
                try:
                    self._after.query(f"SELECT {of}.{rowid} FROM {of} LIMIT 0")
                    continue
                except SqliteError as error:
                    if error.code != 1:
                        raise
            self._no_column(table, name, [each for each, how in hidden.items() if how == 0])

    def _no_column(self, table, name, columns):
        there = ", ".join(_plain(_cut(each)) for each in columns)
        raise ValueError(
            _message(
                [
                    f"a diff of the table {_cut(table)!r} has no column {_cut(name)!r}, "
                    f"but {there}; generated columns are not compared"
                ]
            )
        )

    def _expect(self, name, kind, where, was, now, also=()):
        self._check_table(name)
        where = _asked("where", where)
        if not where:
            raise ValueError("`where` has to name a row by one column at the least")
        was = {} if was is None else _asked("was", was)
        now = {} if now is None else _asked("now", now)
        if isinstance(also, str):
            raise TypeError("`also` is a collection of names: write (name,) for one column")
        also = tuple(also)
        for column in also:
            _column(column)
        named = [*where, *was, *now, *also]
        covered = self._covered.get(name)
        if covered is not None and covered.not_compared is not None:
            raise NotEvaluatedError(
                f"whether a row of {_cut(name)!r} was {kind} could not be evaluated: "
                f"{self._reason(covered.not_compared)}. "
                "Ask the two snapshots for its rows with a query"
            )
        table = self._differing.get(name)
        what = f"{_cut(name)!r}: expected one row {kind} where {_named(where)}"
        if table is None:
            self._check_columns(name, named)
            raise AssertionError(_message([f"{what}, and no row of the table differs"]))
        for column in named:
            if column not in table.columns and column not in table.key:
                self._no_column(name, column, [*table.key, *table.columns])

        found = self._matching(table, kind, where)
        if not found:
            count = len(getattr(table, kind))
            rows = [self._row(table, kind, at) for at in range(min(count, _ROWS))]
            lengths = ", ".join(
                f"{len(getattr(table, each))} {each}" for each in ("inserted", "updated", "deleted")
            )
            raise AssertionError(
                _message([f"{what}, and none is. Of the table: {lengths}", *_first(rows, count)])
            )
        if len(found) > 1:
            rows = [self._row(table, kind, at) for at in found[:_ROWS]]
            raise NotEvaluatedError(
                _message([f"{what}, and {len(found)} rows are", *_first(rows, len(found))])
            )
        (at,) = found
        change = (name, kind, at)
        if change in self._accounted:
            raise AssertionError(
                _message([f"{what}, and the only one was named by a call before this one"])
            )
        wrong = []
        for word, wanted, values in (
            ("was", was, self._was(table, kind, at, was)),
            ("now", now, self._now(table, kind, at, now)),
        ):
            for column, value in wanted.items():
                if not _is(values[column], value):
                    expected, there = _shown(value), _shown(values[column])
                    wrong.append(
                        f"{_plain(_cut(column))} {word} {there}{_differ(there, expected)}, "
                        f"expected {expected}"
                    )
        if wrong:
            row = f"{what}, and the row {self._row(table, kind, at)} is not as expected:"
            raise AssertionError(_message([row, *_first(wrong[:_ROWS], len(wrong))]))
        self._accounted.add(change)
        if kind == "updated":
            self._columns[change] = (frozenset(named), not (was or now or also))

    def _expect_schema(self, which, kind, name):
        if kind not in _SCHEMA_KINDS:
            raise ValueError(f"a row of the schema is one of {', '.join(_SCHEMA_KINDS)}")
        rows = getattr(self._diff, which)
        found = [at for at, row in enumerate(rows) if (row.kind, row.name) == (kind, name)]
        what = f"expected {kind} {_cut(str(name))!r} in {which}"
        if not found:
            shown = [_schema_row(row) for row in rows[:_ROWS]]
            raise AssertionError(
                _message([f"{what}, which has {len(rows)} rows", *_first(shown, len(rows))])
            )
        if len(found) > 1:
            raise NotEvaluatedError(f"{what}, and {len(found)} rows are it")
        change = (which, found[0])
        if change in self._accounted:
            raise AssertionError(f"{what}, and the only one was named by a call before this one")
        self._accounted.add(change)

    def _matching(self, table, kind, where):
        """The places in the list of `kind` of the rows `where` names. A row
        that is gone is read only where its key does not tell it apart."""
        # The key first: it is known of every row.
        of_key = {name: value for name, value in where.items() if name in table.key}
        rest = {name: value for name, value in where.items() if name not in table.key}
        if not of_key:
            return self._places_of(table, kind, rest)
        found = self._places_of(table, kind, of_key)
        return self._those_with(table, kind, rest, found) if rest else found

    def _places_of(self, table, kind, values):
        """The places of the rows with `values`. The first call for these
        columns looks at every row, and no other call for them does."""
        every = range(len(getattr(table, kind)))
        if any(type(value) not in _EXACT for value in values.values()):
            # What such a value is equal to is its own to say, of each row.
            return self._those_with(table, kind, values, every)
        names = tuple(sorted(values))
        places = self._places.get((table.name, kind, names))
        if places is None:
            places = {}
            for at in every:
                # Read in the order of the caller, whom an error is told of.
                row = self._side(kind)(table, kind, at, values)
                places.setdefault(_content(row, names), []).append(at)
            self._places[table.name, kind, names] = places
        return places.get(_content(values, names), [])

    def _those_with(self, table, kind, values, places):
        """Those of `places` whose row has `values`."""
        side = self._side(kind)
        return [
            at
            for at in places
            if all(
                _is(value, values[name]) for name, value in side(table, kind, at, values).items()
            )
        ]

    def _side(self, kind):
        """What reads the values `where` goes by: of a row that is gone, those
        it had."""
        return self._was if kind == "deleted" else self._now

    def _now(self, table, kind, at, names):
        """The values of the columns `names` of a row, as `after` has it."""
        if not names:
            return {}
        row = getattr(table, kind)[at]
        return {
            name: row.values[table.columns.index(name)]
            if name in table.columns
            else row.key[table.key.index(name)]
            for name in names
        }

    def _was(self, table, kind, at, names):
        """The same as `before` has it. What the diff does not say is read
        there, by the key of the row."""
        if not names:
            return {}
        row = getattr(table, kind)[at]
        key = row if kind == "deleted" else row.key
        known = self._read.setdefault((table.name, kind, at), {})
        for name, value in zip(table.key, key):
            # The key of an updated row is as `after` has it: two keys the
            # collation of the table takes for one can differ.
            if kind == "deleted" or name not in table.columns:
                known[name] = value
        missing = [name for name in names if name not in known]
        if missing:
            known.update(self._row_before(table, key, missing))
        return {name: known[name] for name in names}

    def _row_before(self, table, key, names):
        """The columns `names` of the row of `before` with this key, read."""
        columns = ", ".join(map(_quoted, names))
        what = f"a row of {_cut(table.name)!r} in the first snapshot could not be read"
        try:
            if table.name not in self._found_by:
                self._found_by[table.name] = " AND ".join(self._conditions(table))
            found_by = self._found_by[table.name]
            sql = f"SELECT {columns} FROM {_quoted(table.name)} WHERE {found_by}"
            rows = self._before.query(sql, key)
        except ValueError as error:
            # Text that is not UTF-8.
            raise NotEvaluatedError(f"{what}: {_plain(str(error))}") from error
        except Error as error:
            # As it is, a limit or a deadline, and with the table.
            error.args = (f"{what}: {error}",)
            raise
        if len(rows) != 1:
            raise NotEvaluatedError(
                f"the first snapshot has {len(rows)} rows of {_cut(table.name)!r} "
                f"with the key {_named(dict(zip(table.key, key)))}, and not one"
            )
        return dict(zip(names, rows[0]))

    def _conditions(self, table):
        """How the first snapshot finds a row by its key. The key of a table
        `WITHOUT ROWID` can compare by another collation than its column."""
        if table.key[0] not in table.columns:
            return [f"{_quoted(table.key[0])} = ?"]
        # Of an index: seq, name, unique, origin, partial. Of a column in one,
        # in their order there: seqno, cid, name, desc, coll, key.
        indexes = _pragma(self._before, "index_list", table.name)
        return [
            f"{_quoted(column[2])} COLLATE {_quoted(column[4])} = ?"
            for index in indexes
            if index[3] == "pk"
            for column in _pragma(self._before, "index_xinfo", index[1])
            if column[5]
        ]

    def _row(self, table, kind, at):
        """A row for a message, by its key and by what the diff has of it."""
        row = getattr(table, kind)[at]
        if kind == "deleted":
            return _named(dict(zip(table.key, row)))
        return _named({**dict(zip(table.key, row.key)), **dict(zip(table.columns, row.values))})
