"""What the episodes of a record did, as `Episode.record` keeps it.

`forklite.env` gives out what is here. It is a module of its own because it
holds nothing of an episode: it is told what happened, in marks and values.
"""

import operator

from . import Error, LimitError, SqliteError, _drawing
from ._forklite import _Tally

# How many characters of a text a `repr` shows.
_SHOWN = 60
# The result codes of SQLite, which the module `sqlite3` has too. Not every
# Python has that module.
_SQLITE_INTERRUPT = 9
_SQLITE_FULL = 13
# What the package raises for a statement.
_OURS = (
    SqliteError,
    LimitError,
    Error,
    ValueError,
    TypeError,
    OverflowError,
    UnicodeEncodeError,
)


def _value(name, doc):
    return property(operator.attrgetter(f"_{name}"), doc=doc)


def _shown(value):
    if isinstance(value, str) and len(value) > _SHOWN:
        value = value[: _SHOWN - 3] + "..."
    return repr(value)


class _Entry:
    """Values under names, which cannot be set."""

    __slots__ = ()

    def __init__(self, *values):
        for name, value in zip(self.__slots__, values, strict=True):
            setattr(self, name, value)

    def __repr__(self):
        values = ((name[1:], getattr(self, name)) for name in self.__slots__)
        shown = (f"{name}={_shown(value)}" for name, value in values if value is not None)
        return f"{type(self).__name__}({', '.join(shown)})"


def _fields(entry):
    return {name[1:]: getattr(entry, name) for name in entry.__slots__}


def _length(max_text):
    max_text = operator.index(max_text)
    if max_text < 0:
        raise ValueError("max_text is the number of characters to show, not less than 0")
    return max_text


class RecordedEpisode(_Entry):
    """An episode of a `Record`: the one it was turned on for, or a branch of
    one that is in it."""

    __slots__ = ("_number", "_parent", "_state")

    number = _value("number", "Its number. The first is 1.")
    parent = _value("parent", "The number of the episode it is a branch of, or `None`.")
    state = _value("state", "The number of the state it began at in the record.")


class RecordedState(_Entry):
    """A state that an episode of a `Record` was at: one version of the
    database.

    It is a number, and no reference to the snapshot, which is gone unless
    the program keeps it.
    """

    __slots__ = ("_number", "_parent", "_origin")

    number = _value("number", "Its number. The first is 1.")
    parent = _value(
        "parent",
        """The number of the state that the statement which made it ran on.
        `None` for a state that no statement of the record made: what it came
        from is not known.""",
    )
    origin = _value(
        "origin",
        """How it came to be in the record. `start`: the first episode was at
        it when the record was turned on. `statement`: a statement of the
        record made it. `elsewhere`: an episode was put at it and nothing in
        the record made it. It is the base, a checkpoint from before the
        record, or a snapshot of the program or of another episode.""",
    )


class RecordedEvent(_Entry):
    """A call of `sql`, `rewind`, `reset` or `branch` of an episode of a
    `Record`. One of `sql_preview` is one of `sql` here, and `finished` is what
    tells of the rows it gave."""

    __slots__ = (
        "_kind",
        "_episode",
        "_left",
        "_reached",
        "_branch",
        "_statement",
        "_has_params",
        "_ended",
        "_finished",
        "_error",
        "_code",
        "_message",
        "_seconds",
        "_counted",
    )

    kind = _value("kind", "The method: `sql`, `rewind`, `reset` or `branch`.")
    episode = _value("episode", "The number of the episode it was called on.")
    left = _value("left", "The number of the state the episode was at.")
    reached = _value(
        "reached",
        """The number of the state the call came to. It is `left` again for a
        branch, and for a statement that wrote nothing or failed.

        The event is recorded before the episode moves, which is the last
        thing a call does. An interrupt, or an exception that another thread
        sends, can come between the two. The call then raises it and the
        episode is still at `left`, as its next event says.""",
    )
    branch = _value("branch", "The number of the episode a `branch` made, `None` for others.")
    statement = _value(
        "statement",
        """The text of the statement, whole. `None` for another event, and for
        a call of `sql` with something that is not a `str`.""",
    )
    has_params = _value(
        "has_params",
        """Whether the statement was given parameters, of which nothing else is
        kept. An empty `tuple`, `list` or `dict` is none. `None` for another
        event.""",
    )
    ended = _value(
        "ended",
        """How the statement ended. `done`: the call had its rows. `refused`:
        by the policy. `deadline`: it was out of time. `quota`: it needed more
        pages than the quota has. `limit`: it returned more rows or bytes than
        the database hands over. `error`: it failed in another way. `None` for
        another event.""",
    )
    finished = _value(
        "finished",
        """Whether the call had all the rows of the statement, with all their
        values. It is false only of a `sql_preview` that left out a row or cut a
        value. `None` for a statement that did not end `done`, and for another
        event.""",
    )
    error = _value("error", "The name of the class of the exception `sql` raised, or `None`.")
    code = _value("code", "The `code` of the `SqliteError` that `sql` raised, or `None`.")
    message = _value(
        "message",
        """The message of the exception `sql` raised, if it is one the package
        raises. It is `None` for every statement that was given parameters,
        because such a message can hold the value of one: `error` and `code`
        are what there is then. A message can hold a value of the
        database.""",
    )
    seconds = _value(
        "seconds",
        """What the call added to the `sql_seconds` of the `stats` of the
        episode. `None` for another event.""",
    )
    counted = _value(
        "counted",
        """Whether SQLite was handed the statement, so that the call is one of
        the `statements` of the `stats` of the episode. `None` for another
        event.""",
    )


# A record is told of objects of the program: a statement, parameters, an
# exception. It runs none of their code, which could fail or do anything, where
# a call with no record runs none. So it goes by `type` and `is`: `isinstance`
# asks an object for its `__class__`, `==` and `in` ask a class for its
# `__eq__`, and `bool` and `str` ask as well.
class Record:
    """What an episode and its branches did, from `Episode.record`.

    It can be read at any time, also while they go on and after they are
    gone. It holds no episode, no snapshot and no page. What it gives is made
    of numbers, texts, booleans and `None`.

    It holds the text of each statement whole, with the values that are
    written in it, and messages of SQLite. Treat it as you treat the data.
    """

    # The log is a `dict` from the place, counted from 0, to an entry. One
    # `setdefault` puts an entry in it, whole, at the place after the last.
    # There is no lock: an exception that is sent to a thread can come as any
    # call returns, and could leave one taken, which stops every other episode
    # of the record. Here such a call has put its entry in the log or has not.
    # When two threads want one place one of them has it, and the other looks
    # again. No entry is changed or taken out.
    #
    # An entry has the event, or `None` in the first; the episode it brought,
    # or `None`; the states it brought, each with its mark; and how many
    # episodes and states there are with it.
    #
    # A call for which `_add` fails for want of memory, or of depth, counts its
    # event as left out by itself. Once one is left out none is added, so the
    # record ends at the first that is missing.
    __slots__ = (
        "_bounded",
        "_index",
        "_indexed",
        "_left_out",
        "_log",
        "_max_events",
        "_timed",
    )

    def __init__(self, mark, max_events, timed, bounded):
        self._max_events = max_events
        # Whether the database has a deadline, and a quota.
        self._timed = timed
        self._bounded = bounded
        self._left_out = _Tally()
        # From the mark of a version to the number of its state, for the first
        # `_indexed` entries of the log. A mark tells a version from every
        # other, those that are gone included, and does not keep it.
        self._index = {}
        self._indexed = 0
        start = RecordedState(1, None, "start")
        self._log = {0: (None, RecordedEpisode(1, None, 1), ((start, mark),), 1, 1)}

    def __repr__(self):
        entries = self._entries()
        return (
            f"Record(episodes={entries[-1][3]}, states={entries[-1][4]}, "
            f"events={len(entries) - 1}, left_out={self.left_out})"
        )

    @property
    def episodes(self):
        """A `RecordedEpisode` for each episode, in the order of their
        numbers."""
        return tuple(entry[1] for entry in self._entries() if entry[1] is not None)

    @property
    def states(self):
        """A `RecordedState` for each state, in the order of their numbers."""
        return tuple(state for entry in self._entries() for state, _mark in entry[2])

    @property
    def events(self):
        """A `RecordedEvent` for each event, in the order in which the calls
        came to their ends. Those of one episode are in the order they were
        made in."""
        return tuple(entry[0] for entry in self._entries()[1:])

    @property
    def left_out(self):
        """How many events are not in the record: because it had `max_events`
        of them, or because there was no memory for one more, or no depth of
        recursion left to add it. After the first of these nothing is added to
        the record, and no episode or state that came later is in it."""
        return self._left_out.read()

    def to_dict(self):
        """The record as a new `dict`, for `json.dumps` or for code of your
        own. `format` is 1, the number of this layout. `episodes`, `states`,
        `events` and `left_out` are what the properties of these names say,
        each entry a `dict` with the names of its properties.

        All of it is of one moment, also while other threads add to the
        record. It has each statement whole. Treat it as you treat the data.

        `json.loads` gives back an equal one, but for one kind of text: JSON
        cannot tell the two halves of a surrogate pair from the character
        they stand for. SQLite takes no statement that has them.
        """
        # An event can be added while another is counted as left out. So the
        # length of the log is read between two counts that are the same.
        while True:
            left_out = self._left_out.read()
            size = len(self._log)
            if self._left_out.read() == left_out:
                break
        entries = [self._log[place] for place in range(size)]
        return {
            "format": 1,
            "episodes": [_fields(entry[1]) for entry in entries if entry[1] is not None],
            "states": [_fields(state) for entry in entries for state, _mark in entry[2]],
            "events": [_fields(entry[0]) for entry in entries[1:]],
            "left_out": left_out,
        }

    def to_mermaid(self, *, max_text=60):
        """The record as the text of a flowchart of Mermaid, made from what
        `to_dict` gives.

        Each state is a node. An event that went to another state is an arrow
        to it, dotted for a `rewind` or a `reset`. Any other event is a box
        beside the state it was at, with a red border if the statement failed.
        It is said of each which event it is, of which episode, what it did
        and how it ended, also when its rows were cut. If events were left out
        of the record, a box says how many.

        A label shows a statement on one line and no more than `max_text`
        characters of it, and as many of the name of an error and of its
        message. No text gets out of its label. The drawing has what the
        labels show, so treat it as you treat the data.

        Mermaid itself draws no more than 50,000 characters, which some 300
        ordinary statements can fill, and no more than 500 lines between
        nodes, unless the page that has it allows more.
        """
        most = _length(max_text)
        return _drawing.mermaid(self.to_dict(), most)

    def to_dot(self, *, max_text=60):
        """The record as the text of a graph of Graphviz, in the language
        DOT. It says what `to_mermaid` says, in as many nodes and arrows. Of
        a character above U+FFFF, such as an emoji, it shows the escape
        Python has for it, for Graphviz cannot read its number."""
        most = _length(max_text)
        return _drawing.dot(self.to_dict(), most)

    def _entries(self):
        return [self._log[place] for place in range(len(self._log))]

    def _add(self, kind, episode, left, reached, call=None):
        """Puts an event in the log, or counts it as left out. `left` and
        `reached` are marks, and `reached` is `None` for a `sql` that failed.
        `call` is what `_told` takes. Returns the number of the episode a
        `branch` made."""
        told = None
        # The place is what is asked: another thread can fill the log after any
        # other question.
        while not self._left_out.read() and (place := self._catch_up()) <= self._max_events:
            if told is None:
                told = self._told(*call) if call else (None,) * 9
            entry = self._entry(place, kind, episode, left, reached, told)
            # Before the event is in the log: nothing after it is to fail.
            made = entry[0].branch
            if self._log.setdefault(place, entry) is entry:
                return made
        self._left_out.add()
        return None

    def _catch_up(self):
        """Puts the states of every entry in the index, and returns the place
        after the last."""
        place = self._indexed
        while (entry := self._log.get(place)) is not None:
            for state, mark in entry[2]:
                self._index[mark] = state.number
            place += 1
        # This can take back what another thread that got further has set.
        # Then some entries are put in the index once more, as they were.
        self._indexed = place
        return place

    def _entry(self, place, kind, episode, left, reached, told):
        _event, _brought, _states, episodes, states = self._log[place - 1]
        brought = []
        number = self._index.get(left)
        if number is None:
            states += 1
            number = states
            brought.append((RecordedState(number, None, "elsewhere"), left))
        left_number = number
        if reached is not None and reached != left:
            number = self._index.get(reached)
            if number is None:
                states += 1
                number = states
                came = (left_number, "statement") if kind == "sql" else (None, "elsewhere")
                brought.append((RecordedState(number, *came), reached))
        branch = None
        if kind == "branch":
            episodes += 1
            branch = RecordedEpisode(episodes, episode, number)
        made = None if branch is None else episodes
        event = RecordedEvent(kind, episode, left_number, number, made, *told)
        return event, branch, tuple(brought), episodes, states

    def _told(self, statement, params, counts, error, finished):
        """What an event says of a call of `sql`, in its order. `counts` is
        what `_Counts.add` returned, and `error` is what the call raises, or
        `None`. If it raises nothing, `finished` says whether its rows are
        whole."""
        given, refused, seconds = counts
        # One that is empty, and of these classes themselves, is no parameters.
        empty = any(type(params) is one for one in (tuple, list, dict)) and not params
        has_params = params is not None and not empty
        ended, name, code, message = "done", None, None, None
        if error is not None:
            finished = None
            kind = type(error)
            # Not by its metaclass, which may have something else in its place.
            name = str.__str__(type.__dict__["__name__"].__get__(kind))
            if kind is SqliteError and type(error.code) is int:
                code = error.code
            if refused:
                ended = "refused"
            elif kind is LimitError:
                ended = "limit"
            elif code == _SQLITE_INTERRUPT and self._timed:
                ended = "deadline"
            elif code == _SQLITE_FULL and self._bounded:
                ended = "quota"
            else:
                ended = "error"
            if not has_params and any(kind is one for one in _OURS):
                message = _message(kind, error.args)
        # A string of Python: one of a class of its own is let by, and brings
        # what it has with it.
        text = str.__str__(statement) if issubclass(type(statement), str) else None
        return text, has_params, ended, finished, name, code, message, seconds, given


def _message(kind, args):
    # A program can send an exception of these classes too, made of anything:
    # of an object of its own, which `str` would ask, or of a number that has
    # no text. So the message is of texts alone, but for the one class that is
    # made of more, and there only as Python makes it.
    if kind is UnicodeEncodeError:
        made_of = (str, str, int, int, str)
        if len(args) != 5 or not all(map(operator.is_, map(type, args), made_of)):
            return None
        _encoding, text, start, end, _reason = args
        if not 0 <= start < end <= len(text):
            return None
    elif not all(type(arg) is str for arg in args):
        return None
    return str(kind(*args))
